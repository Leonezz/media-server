//! Keep native speakers and the selected time-domain blocks. Monitoring and
//! optional dynamic range processing must not change the measured spectrum.
mod enhanced;
mod transient;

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
    AudioWindowKind, AudioWindowValues, ChannelLayout, DecodeError, DecodeResult,
    DecodedAudioChunk, FrameError, Speaker,
};
use codec_ac3::{
    Ac3Config, Channel,
    decode::{
        BlockInfo, ChannelCoding, ChannelCoupling, Decoder, Eac3Decoder, Eac3FrameBlocks,
        Eac3Selection, EnhancedCouplingInfo, GaqMode, SpectralExtensionInfo, SpectrumInfo,
    },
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
    access: &Access<'_>,
    channels: AudioChannels,
    label: String,
    samples: Range<usize>,
    spec: &SpectrumInfo,
) -> Result<AudioRegion, AudioIssue> {
    let strategy = match spec.exponent_strategy {
        0 => "Reuse",
        1 => "D15",
        2 => "D25",
        3 => "D45",
        _ => "Unknown",
    };
    let mut region = AudioRegion {
        sample_codes: None,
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
                unit: if spec.adaptive_hybrid.is_some() {
                    "HEBAP"
                } else {
                    "BAP"
                },
                values: spec.bit_allocation.iter().map(|&v| f32::from(v)).collect(),
            },
        ],
    };
    if let Some(aht) = &spec.adaptive_hybrid {
        let mode = match aht.mode {
            GaqMode::Off => "Off",
            GaqMode::OneOrTwo => "1 or 2",
            GaqMode::OneOrFour => "1 or 4",
            GaqMode::Grouped => "Grouped 1, 2 or 4",
        };
        region.fields.extend([
            ("Adaptive hybrid transform", "6 blocks".into()),
            (
                "AHT payload",
                format!("{} bits in block 0", aht.payload.len()),
            ),
            ("GAQ mode", mode.into()),
        ]);
        region
            .sources
            .extend(access.origins(aht.selection.clone())?);
        region.sources.extend(access.origins(aht.payload.clone())?);
        if aht.gains.iter().any(Option::is_some) {
            region.series.push(AudioSeries {
                axis: "Bin",
                first_index: usize::from(spec.start_bin),
                label: "GAQ gain (unity outside active bins)".into(),
                unit: "×",
                values: aht
                    .gains
                    .iter()
                    .map(|g| g.map_or(1., |v| f32::from(v.factor())))
                    .collect(),
            });
        }
    }
    Ok(region)
}

fn enhanced_coupling(
    access: &Access<'_>,
    output: usize,
    samples: Range<usize>,
    label: String,
    coordinates: EnhancedCouplingInfo,
) -> Result<AudioRegion, AudioIssue> {
    let mut sources = Vec::new();
    for bits in coordinates.sources {
        sources.extend(access.origins(bits)?);
    }
    let series = |label: &str, unit, values| AudioSeries {
        axis: "Band",
        first_index: 0,
        label: label.into(),
        unit,
        values,
    };
    Ok(AudioRegion {
        sample_codes: None,
        channels: AudioChannels::Output(output),
        label,
        samples,
        fields: vec![("Coupling", "Enhanced".into())],
        sources,
        series: vec![
            series(
                "Amplitude code",
                "ecplamp",
                coordinates
                    .amplitudes
                    .iter()
                    .map(|v| f32::from(v.code()))
                    .collect(),
            ),
            series(
                "Linear gain",
                "×",
                coordinates.amplitudes.iter().map(|v| v.gain()).collect(),
            ),
        ],
    })
}

fn spectral_extension(
    access: &Access<'_>,
    output: usize,
    samples: Range<usize>,
    label: String,
    extension: SpectralExtensionInfo,
) -> Result<AudioRegion, AudioIssue> {
    let mut sources = Vec::new();
    for bits in extension.sources {
        sources.extend(access.origins(bits)?);
    }
    let mut fields = vec![
        ("Copy start bin", extension.copy_start.to_string()),
        ("Blend code", extension.blend_code.to_string()),
        ("Master coordinate", extension.master_code.to_string()),
    ];
    if let Some(code) = extension.attenuation_code {
        fields.push(("Attenuation code", code.to_string()));
    }
    let series = |label: &str, unit, project: fn(&codec_ac3::decode::SpxBand) -> f32| AudioSeries {
        axis: "SPX band",
        first_index: 0,
        label: label.into(),
        unit,
        values: extension.bands.iter().map(project).collect(),
    };
    Ok(AudioRegion {
        sample_codes: None,
        channels: AudioChannels::Output(output),
        label,
        samples,
        fields,
        sources,
        series: vec![
            series("First bin", "bin", |b| f32::from(b.bins.start)),
            series("Exclusive end", "bin", |b| f32::from(b.bins.end)),
            series("Gain", "×", |b| b.gain),
            series("Noise energy fraction", "ratio", |b| b.noise_fraction),
        ],
    })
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
    append_blocks(&mut evidence, access, BlockSource::Standard, blocks, layout)?;
    Ok(AudioProbe {
        integer_pcm: None,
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

    /// Shared tools only describe coded channels which still have an
    /// output after programme selection and dependent replacements.
    fn participants(
        self,
        slots: impl Iterator<Item = usize>,
        sharing: AudioSharing,
    ) -> Option<AudioChannels> {
        let channels = AudioChannels::routed(slots.filter_map(|i| self.output(i)), sharing);
        (channels != AudioChannels::Unmapped).then_some(channels)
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

// The same block can feed multiple outputs. Keep the common origin
// shared unless the transform also depends on other physical intervals.
fn window_sources(
    access: &Access<'_>,
    block: &Arc<[AudioOrigin]>,
    dependencies: Vec<Range<usize>>,
) -> Result<Arc<[AudioOrigin]>, AudioIssue> {
    if dependencies.is_empty() {
        return Ok(block.clone());
    }
    let mut sources = Vec::new();
    for bits in dependencies {
        sources.extend(access.origins(bits)?);
    }
    sources.extend_from_slice(block);
    Ok(sources.into())
}

fn append_blocks(
    evidence: &mut BlockEvidence,
    access: &Access<'_>,
    source: BlockSource<'_>,
    blocks: impl IntoIterator<Item = BlockInfo>,
    layout: &ChannelLayout,
) -> Result<(), AudioIssue> {
    let first_block = match source {
        BlockSource::Standard => 0,
        BlockSource::Enhanced { first_block, .. } => first_block,
    };
    for (local, block) in blocks.into_iter().enumerate() {
        let regions = &mut evidence.regions;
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
            sample_codes: None,
            channels: source.header(layout),
            label: format!("Block {idx}"),
            samples: samples.clone(),
            fields: block_fields,
            sources: access.origins(block.start_bit..block.end_bit)?,
            series: vec![],
        });
        if block.rematrix.iter().any(|&enabled| enabled)
            && let Some(channels) = source.participants(
                block
                    .channels
                    .iter()
                    .enumerate()
                    .filter_map(|(i, ch)| (ch.coding == ChannelCoding::FullBand).then_some(i)),
                AudioSharing::Rematrix,
            )
        {
            regions.push(AudioRegion {
                sample_codes: None,
                channels,
                label: format!("Block {idx} · Rematrix"),
                samples: samples.clone(),
                fields: vec![("Rematrix bands", flags(&block.rematrix))],
                sources: Vec::new(),
                series: Vec::new(),
            });
        }
        if let Some(shared) = &block.coupling
            && let Some(channels) = source.participants(
                block
                    .channels
                    .iter()
                    .enumerate()
                    .filter_map(|(i, ch)| ch.coupling.is_some().then_some(i)),
                AudioSharing::Coupling,
            )
        {
            let mut region = spectrum(
                access,
                channels,
                format!("Block {idx} · Coupling"),
                samples.clone(),
                &shared.spectrum,
            )?;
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
        // Only the first temporal block can reference another packet.
        // Read the predecessor once, including all its channel dependencies.
        let prior = if idx == 0 && block.previous.is_some() {
            Some(access.prior(1)?.ok_or(AudioIssue::InvalidUnit)?)
        } else {
            None
        };
        let history = prior.as_ref().unwrap_or(access);
        let previous = block
            .previous
            .map(|bits| history.origins(bits).map(Arc::<[AudioOrigin]>::from))
            .transpose()?;
        for (index, channel) in block.channels.into_iter().enumerate() {
            let Some(output) = source.output(index) else {
                continue;
            };
            let window: AudioWindow<Box<[f32]>> = AudioWindow {
                kind: AudioWindowKind::OverlapAdd,
                channel: output,
                first_sample: samples.start,
                current: AudioTerm {
                    value: channel.window.current,
                    sources: window_sources(access, &current, channel.window.current_dependencies)?,
                },
                previous: if let Some(sources) = &previous {
                    Some(AudioTerm {
                        value: channel.window.previous as Box<[f32]>,
                        sources: window_sources(
                            history,
                            sources,
                            channel.window.previous_dependencies,
                        )?,
                    })
                } else {
                    None
                },
            };
            transient::append(evidence, access, layout, window, channel.transient)?;
            let mut region = spectrum(
                access,
                AudioChannels::Output(output),
                format!("Block {idx} · {}", layout.label(output)),
                samples.clone(),
                &channel.spectrum,
            )?;
            if channel.coding == ChannelCoding::FullBand {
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
                    ("Coupled", u8::from(channel.coupling.is_some()).to_string()),
                    ("Gain range", channel.gain_range.to_string()),
                ]);
            }
            evidence.regions.push(region);
            if let Some(ChannelCoupling::Enhanced(coordinates)) = channel.coupling {
                evidence.regions.push(enhanced_coupling(
                    access,
                    output,
                    samples.clone(),
                    format!("Block {idx} · {} · Enhanced coupling", layout.label(output)),
                    coordinates,
                )?);
            }
            if let Some(extension) = channel.spectral_extension {
                evidence.regions.push(spectral_extension(
                    access,
                    output,
                    samples.clone(),
                    format!(
                        "Block {idx} · {} · Spectral extension",
                        layout.label(output)
                    ),
                    extension,
                )?);
            }
        }
        if let BlockSource::Enhanced { frame, .. } = source {
            // The coded block is the evidence boundary, including any
            // rematrix and coupling shared by its output channels.
            let (head, spectra) = evidence.regions[start..].split_at_mut(1);
            head[0].fields.push(("Sync frame", frame.to_string()));
            for region in spectra {
                region.fields.push(("Sync frame", frame.to_string()));
                // SPX, AHT and enhanced coupling may reference earlier syntax.
                if region.sources.is_empty() {
                    region.sources.clone_from(&head[0].sources);
                }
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
        let (codec, stage) = match self.stream {
            Stream::Standard(_) => (AC3_ID, "ac3.decode"),
            Stream::Enhanced(_) => (EAC3_ID, "eac3.decode"),
        };
        let previous = self.position.take();
        let record = session.frame(id).ok_or(DecodeError::FrameNotFound(id.0))?;
        let failed = |issue: AudioIssue| issue.at(record, stage);
        check(cancelled).map_err(failed)?;
        let access = Access::new(session, record, codec).map_err(failed)?;
        if !previous.is_some_and(|position| access.follows(position)) {
            self.stream.reset();
            match &mut self.stream {
                stream @ Stream::Standard(_) => {
                    if let Some(prior) = access.prior(1).map_err(failed)? {
                        stream
                            .decode(&prior, AudioPurpose::Pcm)
                            .map_err(|issue| issue.at(prior.frame, "ac3.preroll"))?;
                    }
                }
                Stream::Enhanced(decoder) => enhanced::preroll(decoder, &access, cancelled)?,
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
