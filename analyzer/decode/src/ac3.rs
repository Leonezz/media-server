//! Keep native speakers and the primary time-domain blocks. Monitoring and
//! optional dynamic range processing must not change the measured spectrum.
mod enhanced;

pub(super) use enhanced::inspect_unit as inspect_enhanced;
use std::{ops::Range, sync::Arc};

use analyzer_core::{AnalysisSession, FrameId, InspectView, SubUnit};
use analyzer_inputs::{
    codecs::{AC3_ID, EAC3_ID},
    effective_audio_config, units,
};
use analyzer_playback::{
    AudioDecoder, AudioProbe, AudioPurpose, AudioRegion, AudioSeries, ChannelLayout, DecodeError,
    DecodeResult, DecodedAudioChunk, FrameError, Speaker,
};
use codec_ac3::{
    Ac3Config, Channel,
    decode::{BlockInfo, Decoder, Eac3Decoder, Eac3Selection, SpectrumInfo},
};
use codec_common::audio::AudioConfig;
use wire_codec::{InspectFocus, WireDecode};

use crate::{
    audio::{self, Access, Position, check},
    errors::AudioIssue,
};

pub struct Ac3Decoder {
    stream: Stream,
    position: Option<Position>,
}

enum Stream {
    Standard(Decoder),
    Enhanced(Eac3Decoder),
}

impl Default for Ac3Decoder {
    fn default() -> Self {
        Self {
            stream: Stream::Standard(decoder()),
            position: None,
        }
    }
}

impl Ac3Decoder {
    pub(super) fn enhanced() -> Self {
        Self {
            stream: Stream::Enhanced(decoder().into_program(Eac3Selection::default())),
            position: None,
        }
    }
}

impl Stream {
    fn reset(&mut self) {
        match self {
            Self::Standard(d) => d.reset(),
            Self::Enhanced(d) => d.reset(),
        }
    }
    fn decode(
        &mut self,
        access: &Access<'_>,
        purpose: AudioPurpose,
    ) -> Result<DecodedAudioChunk, AudioIssue> {
        match self {
            Self::Enhanced(decoder) => enhanced::decode(decoder, access, purpose),
            Self::Standard(decoder) => {
                let bytes = access.bytes()?;
                let (frame, channels, samples, blocks) = match purpose {
                    AudioPurpose::Pcm | AudioPurpose::Verify => {
                        let pcm = decoder.decode_pcm(&bytes)?;
                        (pcm.header, pcm.channels, pcm.samples, None)
                    }
                    AudioPurpose::Analysis => {
                        let output = decoder.decode(&bytes)?;
                        (
                            output.frame,
                            output.channels,
                            output.samples,
                            Some(output.blocks),
                        )
                    }
                };
                let cfg = frame.config();
                let declared = declaration(access, cfg)?;
                let layout = speakers(&channels);
                let probe = blocks
                    .as_ref()
                    .map(|blocks| probe(access, &frame, blocks, declared, &layout).map(Arc::new))
                    .transpose()?;
                Ok(DecodedAudioChunk {
                    gaps: Vec::new(),
                    layout,
                    sample_rate: cfg.sample_rate(),
                    samples,
                    probe,
                })
            }
        }
    }
}

fn decoder() -> Decoder {
    Decoder::new().with_unclipped_output(true)
}

fn speakers(channels: &[Channel]) -> ChannelLayout {
    if channels == [Channel::FrontCenter] {
        return ChannelLayout::mono();
    }
    ChannelLayout::new(
        channels
            .iter()
            .map(|channel| match channel {
                Channel::FrontLeft => Speaker::FrontLeft,
                Channel::FrontRight => Speaker::FrontRight,
                Channel::FrontCenter => Speaker::FrontCenter,
                Channel::LowFrequency => Speaker::Lfe,
                Channel::SideLeft => Speaker::SideLeft,
                Channel::SideRight => Speaker::SideRight,
                Channel::BackCenter => Speaker::BackCenter,
                Channel::BackLeft => Speaker::BackLeft,
                Channel::BackRight => Speaker::BackRight,
                Channel::FrontLeftOfCenter => Speaker::FrontLeftOfCenter,
                Channel::FrontRightOfCenter => Speaker::FrontRightOfCenter,
                Channel::TopCenter => Speaker::TopCenter,
                Channel::TopFrontLeft => Speaker::TopFrontLeft,
                Channel::TopFrontCenter => Speaker::TopFrontCenter,
                Channel::TopFrontRight => Speaker::TopFrontRight,
                Channel::TopSideLeft => Speaker::TopSideLeft,
                Channel::TopSideRight => Speaker::TopSideRight,
                Channel::WideLeft => Speaker::WideLeft,
                Channel::WideRight => Speaker::WideRight,
                Channel::SurroundDirectLeft => Speaker::SurroundDirectLeft,
                Channel::SurroundDirectRight => Speaker::SurroundDirectRight,
                Channel::LowFrequency2 => Speaker::Lfe2,
                Channel::DualMono1 => Speaker::DualMonoLeft,
                Channel::DualMono2 => Speaker::DualMonoRight,
            })
            .collect::<Vec<_>>(),
    )
}

fn declaration(access: &Access<'_>, actual: Ac3Config) -> Result<Option<Ac3Config>, AudioIssue> {
    if let Some(config) = effective_audio_config(access.session, access.frame.id)
        && !matches!(config, AudioConfig::Ac3(cfg) if cfg.same_decoder_config(&actual))
    {
        return Err(AudioIssue::Configuration);
    }
    // The adapter may already have corrected a stale transport bit rate.
    // Keep dac3 inspectable and compare its original value with the syncframe.
    let Some(id) = access
        .session
        .audio_configuration(access.frame.id)
        .filter(|&id| id != access.frame.id)
    else {
        return Ok(None);
    };
    let record = access.session.frame(id).ok_or(AudioIssue::InvalidUnit)?;
    let signalled = Ac3Config::decode_exact(access.session.sample_bytes(record, 3)?)?;
    if !signalled.same_decoder_config(&actual) {
        return Err(AudioIssue::Configuration);
    }
    Ok(Some(signalled))
}

fn spectrum(label: String, samples: Range<usize>, spec: &SpectrumInfo) -> AudioRegion {
    let strategy = match spec.exponent_strategy {
        0 => "Reuse",
        1 => "D15",
        2 => "D25",
        3 => "D45",
        _ => "Unknown",
    };
    AudioRegion {
        label,
        samples,
        fields: vec![
            (
                "Transform bins",
                format!("{}..{}", spec.start_bin, spec.end_bin),
            ),
            ("Exponent strategy", strategy.into()),
            ("Mantissas", format!("{} bits", spec.mantissa_bits)),
            (
                "SNR offset",
                format!("{:.3} dB", f64::from(spec.snr_offset) * 3. / 64.),
            ),
            ("Fast gain code", spec.fast_gain_code.to_string()),
        ],
        sources: vec![],
        series: vec![
            AudioSeries {
                axis: "Bin",
                first_index: usize::from(spec.start_bin),
                label: "Exponents".into(),
                unit: "exp",
                values: spec.exponents.iter().map(|&v| f32::from(v)).collect(),
            },
            AudioSeries {
                axis: "Bin",
                first_index: usize::from(spec.start_bin),
                label: "Bit allocation".into(),
                unit: "BAP",
                values: spec.bit_allocation.iter().map(|&v| f32::from(v)).collect(),
            },
        ],
    }
}

fn flags(flags: &[bool]) -> String {
    flags.iter().map(|&v| if v { '1' } else { '0' }).collect()
}

fn probe(
    access: &Access<'_>,
    frame: &codec_ac3::Ac3Frame,
    blocks: &[BlockInfo],
    declared: Option<Ac3Config>,
    layout: &ChannelLayout,
) -> Result<AudioProbe, AudioIssue> {
    let cfg = frame.config();
    let mut fields = vec![
        (
            "Syncframe bit rate",
            format!("{} kb/s", cfg.bit_rate() / 1000),
        ),
        ("acmod", cfg.acmod().to_string()),
        ("lfeon", u8::from(cfg.lfeon()).to_string()),
        ("bsid", cfg.bsid().to_string()),
        ("bsmod", cfg.bsmod().to_string()),
        ("Block length", "256 samples".into()),
        ("CRC 1 / 2", "Valid".into()),
    ];
    if let Some(config) = declared {
        fields.push((
            "Declared bit rate",
            format!("{} kb/s", config.bit_rate() / 1000),
        ));
        if config.bit_rate_code() != cfg.bit_rate_code() {
            fields.push((
                "Bit rate discrepancy",
                format!(
                    "{} → {} kb/s",
                    config.bit_rate() / 1000,
                    cfg.bit_rate() / 1000
                ),
            ));
        }
    }
    Ok(AudioProbe {
        title: "AC-3",
        fields,
        sources: access.origins(0..frame.frame_size() * 8)?,
        regions: block_regions(access, blocks, 0, cfg.acmod(), layout)?,
    })
}

fn block_regions(
    access: &Access<'_>,
    blocks: &[BlockInfo],
    first_block: usize,
    acmod: u8,
    layout: &ChannelLayout,
) -> Result<Vec<AudioRegion>, AudioIssue> {
    let mut regions = Vec::new();
    for (local, block) in blocks.iter().enumerate() {
        let idx = first_block + local;
        let samples = idx * 256..(idx + 1) * 256;
        let mut block_fields = vec![
            (
                "Coded size",
                format!("{} bits", block.end_bit - block.start_bit),
            ),
            (
                "Coupling",
                if block.coupling.is_some() {
                    "On"
                } else {
                    "Off"
                }
                .into(),
            ),
        ];
        if acmod == 2 {
            block_fields.push(("Rematrix bands", flags(&block.rematrix)));
        }
        for (i, gain) in block.dynamic_range.iter().enumerate() {
            if let Some(gain) = gain {
                block_fields.push((
                    if i == 0 { "dynrng" } else { "dynrng2" },
                    format!("0x{gain:02X}"),
                ));
            }
        }
        regions.push(AudioRegion {
            label: format!("Block {idx}"),
            samples: samples.clone(),
            fields: block_fields,
            sources: access.origins(block.start_bit..block.end_bit)?,
            series: vec![],
        });
        if let Some(shared) = &block.coupling {
            let mut region = spectrum(
                format!("Block {idx} · Coupling"),
                samples.clone(),
                &shared.spectrum,
            );
            region.series.push(AudioSeries {
                axis: "Band",
                first_index: 0,
                label: "Coupling band ends".into(),
                unit: "bin",
                values: shared.band_ends.iter().map(|&end| f32::from(end)).collect(),
            });
            if !shared.phase_flags.is_empty() {
                region
                    .fields
                    .push(("Phase flags", flags(&shared.phase_flags)));
            }
            regions.push(region);
        }
        for (index, channel) in block.channels.iter().enumerate() {
            let mut region = spectrum(
                format!("Block {idx} · {}", layout.label(index)),
                samples.clone(),
                &channel.spectrum,
            );
            if channel.channel != Channel::LowFrequency {
                region.fields.extend([
                    (
                        "Transform",
                        if channel.block_switch {
                            "Short"
                        } else {
                            "Long"
                        }
                        .into(),
                    ),
                    ("Dither", u8::from(channel.dither).to_string()),
                    ("Coupled", u8::from(channel.coupled).to_string()),
                    ("Gain range", channel.gain_range.to_string()),
                ]);
            }
            regions.push(region);
        }
    }
    Ok(regions)
}

impl AudioDecoder for Ac3Decoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        id: FrameId,
        purpose: AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk> {
        let (codec, stage, preroll) = match self.stream {
            Stream::Standard(_) => (AC3_ID, "ac3.decode", "ac3.preroll"),
            Stream::Enhanced(_) => (EAC3_ID, "eac3.decode", "eac3.preroll"),
        };
        let previous = self.position.take();
        let record = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        let failed = |issue: AudioIssue| issue.at(record, stage);
        check(cancelled).map_err(failed)?;
        let access = Access::new(session, record, codec).map_err(failed)?;
        if !previous.is_some_and(|position| access.follows(position)) {
            self.stream.reset();
            // Only the previous overlap tail crosses a syncframe boundary.
            if let Some(prior) = access.prior(1).map_err(failed)? {
                self.stream
                    .decode(&prior, AudioPurpose::Pcm)
                    .map_err(|issue| issue.at(prior.frame, preroll))?;
            }
        }
        check(cancelled).map_err(failed)?;
        let output = self.stream.decode(&access, purpose).map_err(failed)?;
        check(cancelled).map_err(failed)?;
        self.position = Some(access.position);
        Ok(output)
    }
}

pub(super) fn inspect_unit(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<InspectView, FrameError> {
    audio::inspect(
        session,
        unit,
        AC3_ID,
        4096,
        focus,
        cancelled,
        |_, bytes, _| {
            if unit.kind != units::AC3_FRAME {
                return Err(AudioIssue::InvalidUnit);
            }
            // Block syntax has no cross-frame dependency. A missing overlap
            // cannot hide valid exponents, bit allocation or a partial diagnostic.
            let report = decoder().inspect(bytes);
            Ok((
                report.tree,
                report.parsed.err().map(|error| error.to_string()),
            ))
        },
    )
}
