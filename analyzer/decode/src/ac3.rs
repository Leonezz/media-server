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
    AudioChannels, AudioDecoder, AudioProbe, AudioPurpose, AudioRegion, AudioSeries, AudioSharing,
    AudioSynthesis, ChannelLayout, DecodeError, DecodeResult, DecodedAudioChunk, FrameError,
    Speaker,
};
use codec_ac3::{
    Ac3Config,
    decode::{BlockInfo, Channel, Decoder, SpectrumInfo},
};
use codec_common::audio::AudioConfig;
use wire_codec::{InspectFocus, WireDecode};

use crate::{
    audio::{self, Access, Position, check},
    errors::AudioIssue,
};

#[derive(Default)]
pub struct Ac3Decoder {
    kind: Format,
    active: Option<(Position, Decoder)>,
}

#[derive(Default, Clone, Copy)]
enum Format {
    #[default]
    Standard,
    Enhanced,
}

impl Ac3Decoder {
    pub(super) fn enhanced() -> Self {
        Self {
            kind: Format::Enhanced,
            active: None,
        }
    }
}

impl Format {
    fn decode(
        self,
        decoder: &mut Decoder,
        access: &Access<'_>,
        purpose: AudioPurpose,
    ) -> Result<DecodedAudioChunk, AudioIssue> {
        match self {
            Self::Enhanced => enhanced::decode(decoder, access, purpose),
            Self::Standard => {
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

fn spectrum(
    channels: AudioChannels,
    label: String,
    samples: Range<usize>,
    spec: &SpectrumInfo,
) -> AudioRegion {
    let strategy = match spec.exponent_strategy {
        0 => "Reuse",
        1 => "D15",
        2 => "D25",
        3 => "D45",
        _ => "Unknown",
    };
    AudioRegion {
        channels,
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
        truncated: false,
        synthesis: Some(AudioSynthesis {
            transform: "Inverse MDCT and overlap-add in 256-sample blocks",
            history: "The first block can use the preceding syncframe tail. Later blocks overlap the preceding block.",
        }),
        title: "AC-3",
        fields,
        sources: access.origins(0..frame.frame_size() * 8)?,
        regions: block_regions(access, blocks, cfg.acmod(), layout)?,
    })
}

fn block_regions(
    access: &Access<'_>,
    blocks: &[BlockInfo],
    acmod: u8,
    layout: &ChannelLayout,
) -> Result<Vec<AudioRegion>, AudioIssue> {
    let mut regions = Vec::new();
    for (idx, block) in blocks.iter().enumerate() {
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
        for (i, gain) in block.dynamic_range.iter().enumerate() {
            if let Some(gain) = gain {
                block_fields.push((
                    if i == 0 { "dynrng" } else { "dynrng2" },
                    format!("0x{gain:02X}"),
                ));
            }
        }
        regions.push(AudioRegion {
            channels: AudioChannels::Global,
            label: format!("Block {idx}"),
            samples: samples.clone(),
            fields: block_fields,
            sources: access.origins(block.start_bit..block.end_bit)?,
            series: vec![],
        });
        if acmod == 2 && block.rematrix.iter().any(|&enabled| enabled) {
            // The LFE (if present) is never part of the stereo pair.
            regions.push(AudioRegion {
                channels: AudioChannels::routed([0, 1], AudioSharing::Rematrix),
                label: format!("Block {idx} · Rematrix"),
                samples: samples.clone(),
                fields: vec![("Rematrix bands", flags(&block.rematrix))],
                sources: Vec::new(),
                series: Vec::new(),
            });
        }
        if let Some(shared) = &block.coupling {
            let mut region = spectrum(
                AudioChannels::routed(
                    block
                        .channels
                        .iter()
                        .enumerate()
                        .filter_map(|(i, ch)| ch.coupled.then_some(i)),
                    AudioSharing::Coupling,
                ),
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
                AudioChannels::Output(index),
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
        let (codec, stage, preroll) = match self.kind {
            Format::Standard => (AC3_ID, "ac3.decode", "ac3.preroll"),
            Format::Enhanced => (EAC3_ID, "eac3.decode", "eac3.preroll"),
        };
        let previous = self.active.take();
        let record = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        let failed = |issue: AudioIssue| issue.at(record, stage);
        check(cancelled).map_err(failed)?;
        let access = Access::new(session, record, codec).map_err(failed)?;
        let mut decoder = match previous {
            Some((position, decoder)) if access.follows(position) => decoder,
            _ => {
                let mut fresh = decoder();
                // Only the previous overlap tail crosses a syncframe boundary.
                if let Some(prior) = access.prior(1).map_err(failed)? {
                    self.kind
                        .decode(&mut fresh, &prior, AudioPurpose::Pcm)
                        .map_err(|issue| issue.at(prior.frame, preroll))?;
                }
                fresh
            }
        };
        check(cancelled).map_err(failed)?;
        let output = self
            .kind
            .decode(&mut decoder, &access, purpose)
            .map_err(failed)?;
        check(cancelled).map_err(failed)?;
        self.active = Some((access.position, decoder));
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
