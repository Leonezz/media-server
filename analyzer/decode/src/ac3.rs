//! Keep native speakers and the selected time-domain blocks. Monitoring and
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
    AudioBackend, AudioChannels, AudioDecoder, AudioOrigin, AudioProbe, AudioProgram, AudioPurpose,
    AudioRegion, AudioSeries, AudioSharing, AudioSynthesis, AudioTerm, AudioWindow,
    AudioWindowValues, ChannelLayout, DecodeError, DecodeResult, DecodedAudioChunk, FrameError,
    Speaker,
};
use codec_ac3::{
    Ac3Config, Channel,
    decode::{BlockInfo, Decoder, Eac3Decoder, Eac3FrameBlocks, Eac3Selection, SpectrumInfo},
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
    pub(super) fn enhanced(
        program: AudioProgram,
        frame: &analyzer_core::MediaFrame,
    ) -> DecodeResult<AudioBackend> {
        let id = codec_ac3::Eac3ProgramId::try_from(program.id())
            .map_err(|error| AudioIssue::from(error).at(frame, "eac3.select"))?;
        let selection = match program {
            AudioProgram::Independent(_) => Eac3Selection::Independent(id),
            AudioProgram::Complete(_) => Eac3Selection::Complete(id),
        };
        Ok(Box::new(Self {
            stream: Stream::Enhanced(decoder().into_program(selection)),
            position: None,
        }))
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
    blocks: [BlockInfo; 6],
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
    let mut evidence = BlockEvidence::default();
    append_blocks(
        &mut evidence,
        access,
        BlockSource::Standard,
        blocks,
        cfg.acmod(),
        layout,
    )?;
    Ok(AudioProbe {
        truncated: false,
        synthesis: Some(AudioSynthesis {
            transform: "Inverse MDCT and overlap-add in 256-sample blocks",
            history: "The first block can use the preceding syncframe tail. Later blocks overlap the preceding block.",
        }),
        title: "AC-3",
        fields,
        sources: access.origins(0..frame.frame_size() * 8)?,
        regions: evidence.regions,
        windows: evidence.windows,
    })
}

#[derive(Clone, Copy)]
enum BlockSource<'a> {
    Standard,
    Enhanced {
        frame: usize,
        first_block: usize,
        output_channels: &'a [Option<usize>],
    },
}

impl BlockSource<'_> {
    /// A coded ordinal belongs to its own syncframe. All evidence uses
    /// the same final speaker assignments as the PCM interleaver.
    fn output(self, index: usize) -> Option<usize> {
        match self {
            Self::Standard => Some(index),
            Self::Enhanced {
                output_channels, ..
            } => output_channels[index],
        }
    }

    fn header(self, layout: &ChannelLayout) -> AudioChannels {
        match self {
            Self::Enhanced {
                output_channels, ..
            } if output_channels.iter().flatten().count() != layout.len() => AudioChannels::routed(
                output_channels.iter().flatten().copied(),
                AudioSharing::BlockHeader,
            ),
            _ => AudioChannels::Global,
        }
    }
}

#[derive(Default)]
struct BlockEvidence {
    regions: Vec<AudioRegion>,
    windows: Vec<AudioWindow<AudioWindowValues>>,
}

// The decoder decides whether a tail survived reset or a remapping. Only
// the first temporal block may refer to a different physical access unit.
fn previous_sources(
    access: &Access<'_>,
    idx: usize,
    bits: Option<Range<usize>>,
) -> Result<Option<Arc<[AudioOrigin]>>, AudioIssue> {
    let Some(bits) = bits else { return Ok(None) };
    let origins = if idx == 0 {
        access
            .prior(1)?
            .ok_or(AudioIssue::InvalidUnit)?
            .origins(bits)?
    } else {
        access.origins(bits)?
    };
    Ok(Some(origins.into()))
}

fn append_blocks(
    evidence: &mut BlockEvidence,
    access: &Access<'_>,
    source: BlockSource<'_>,
    blocks: impl IntoIterator<Item = BlockInfo>,
    acmod: u8,
    layout: &ChannelLayout,
) -> Result<(), AudioIssue> {
    let regions = &mut evidence.regions;
    let first_block = match source {
        BlockSource::Standard => 0,
        BlockSource::Enhanced { first_block, .. } => first_block,
    };
    for (local, block) in blocks.into_iter().enumerate() {
        let start = regions.len();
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
        for (i, gain) in block.dynamic_range.iter().enumerate() {
            if let Some(gain) = gain {
                block_fields.push((
                    if i == 0 { "dynrng" } else { "dynrng2" },
                    format!("0x{gain:02X}"),
                ));
            }
        }
        regions.push(AudioRegion {
            channels: source.header(layout),
            label: format!("Block {idx}"),
            samples: samples.clone(),
            fields: block_fields,
            sources: access.origins(block.start_bit..block.end_bit)?,
            series: vec![],
        });
        if acmod == 2 && block.rematrix.iter().any(|&enabled| enabled) {
            // The LFE (if present) is never part of the stereo pair.
            regions.push(AudioRegion {
                channels: AudioChannels::routed(
                    (0..2).filter_map(|index| source.output(index)),
                    AudioSharing::Rematrix,
                ),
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
                        .filter(|(_, ch)| ch.coupled)
                        .filter_map(|(i, _)| source.output(i)),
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
        let current: Arc<[AudioOrigin]> = Arc::from(regions[start].sources.as_slice());
        let previous = previous_sources(access, idx, block.previous)?;
        for (index, channel) in block.channels.into_iter().enumerate() {
            let Some(output) = source.output(index) else {
                continue;
            };
            evidence.windows.push(AudioWindow {
                channel: output,
                first_sample: samples.start,
                current: AudioTerm {
                    value: AudioWindowValues::F32(channel.window.current),
                    sources: current.clone(),
                },
                previous: previous.as_ref().map(|sources| AudioTerm {
                    value: AudioWindowValues::F32(channel.window.previous),
                    sources: sources.clone(),
                }),
            });
            let mut region = spectrum(
                AudioChannels::Output(output),
                format!("Block {idx} · {}", layout.label(output)),
                samples.clone(),
                &channel.spectrum,
            );
            if !matches!(
                channel.channel,
                Channel::LowFrequency | Channel::LowFrequency2
            ) {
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
        if let BlockSource::Enhanced { frame, .. } = source {
            // The coded block is the evidence boundary, including any
            // rematrix and coupling shared by its output channels.
            let (head, spectra) = regions[start..].split_at_mut(1);
            head[0].fields.push(("Sync frame", frame.to_string()));
            for region in spectra {
                region.fields.push(("Sync frame", frame.to_string()));
                region.sources.clone_from(&head[0].sources);
            }
        }
    }
    Ok(())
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
                match &mut self.stream {
                    stream @ Stream::Standard(_) => {
                        stream.decode(&prior, AudioPurpose::Pcm).map(drop)
                    }
                    Stream::Enhanced(decoder) => enhanced::preroll(decoder, &prior),
                }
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
                report
                    .parsed
                    .err()
                    .map(|error| AudioIssue::from(error).inspection_message()),
            ))
        },
    )
}
