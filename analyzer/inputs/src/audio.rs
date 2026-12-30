//! Audio capabilities installed by the built-in input bundle. A reader
//! supplies framing, the binding supplies the grammar and the sample clock.
use std::num::NonZeroU8;

use analyzer_core::{
    CodecId, CodecKind, FrameKind, InspectTarget, Key, SubUnitKind, TrackAnalyzers,
    TrackCapabilityReason, ViewDescriptor, ViewKind,
    inspect::{RecordRole, SyntaxProfile, SyntaxScope, UnitProfile, UnitRole, UnitScope},
};
use codec_aac::{
    adts::AdtsFrame,
    mpeg4_configuration::{
        audio_specific_config::AudioSpecificConfig, usac_specific_config::UsacConfig,
    },
    raw_data_block::{RawDataBlockPrefix, RawDataBlockUnit, low_delay},
    usac_frame::{FrameContext, UsacFrame},
};
use codec_ac3::{Ac3Config, Ac3Frame};
use codec_common::audio::{AudioCodecCommon, AudioConfig};
use codec_mp3::Mp3Frame;
use codec_opus::{
    access_unit::OpusAccessUnit, dops::OpusSpecificBox, head::OpusHead, toc::OpusToc,
};
use tokio_util::bytes::Bytes;
use wire_codec::{SyntaxTree, WireDecode, WireFrame, WireInspect, WireInspectWith};

mod alac;
mod demuxed;
pub(crate) mod eac3;
pub(crate) mod elementary;
mod file_audio;
mod flac;
pub(crate) mod recorded;
pub use demuxed::{DemuxedAudio, DemuxedRecord};

use crate::{
    codecs::*,
    index::audio::{Aac, Fixed, Opus},
    targets, units,
};

/// The adapter's effective configuration can differ from the signalled
/// record. Retrieve physical declaration bytes via audio_configuration().
pub fn effective_audio_config(
    session: &crate::AnalysisSession,
    id: crate::FrameId,
) -> Option<&AudioConfig> {
    use crate::{Movie, index::BuiltinSession};
    let containers = &session.builtin()?.container_configs;
    if !containers.audio_configs.is_empty()
        && let Some(frame) = session.frame(id)
        && let Some(header) = session.sample_binding(frame).configuration
        && let Some(config) = containers.audio_configs.get(&header)
    {
        return Some(&config.config);
    }
    if let Some(config) = containers.adts.program(id) {
        return Some(config);
    }
    if let Some(run) = containers.elementary.at(id) {
        return run.info.config.media();
    }
    if let Some(packet) = containers.pcap.audio(id) {
        return Some(&packet.info.config);
    }
    match session.mp4_config(id)? {
        media_core::MediaFrame::AudioConfig { config, .. } => Some(config.as_ref()),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IndexedAudioConfig {
    pub config: AudioConfig,
    pub duration_us: Option<u64>,
}

pub(crate) type Trace = (SyntaxTree, Option<String>);

fn index_unit(
    draft: &mut crate::ingest::IngestDraft,
    frame_id: crate::FrameId,
    range: std::ops::Range<usize>,
    syntax: Option<&'static Syntax>,
) -> Vec<crate::SubUnitId> {
    use crate::{SubUnit, SubUnitId};
    let Some(syntax) = syntax.filter(|_| !range.is_empty()) else {
        return Vec::new();
    };
    let id = SubUnitId(draft.sub_units.len() as u32);
    draft.sub_units.push(SubUnit {
        id,
        frame_id,
        kind: syntax.kind,
        label: syntax.label.to_owned(),
        byte_range: range,
        inspect_target: syntax.target,
    });
    vec![id]
}

/// Only the inspector needs a borrowed, per-frame codec declaration.
#[derive(Clone, Copy)]
pub(crate) enum TraceContext<'a> {
    Packet(PacketLayout),
    Flac(&'a codec_flac::StreamInfo),
    Alac(&'a codec_alac::SpecificConfig),
    Usac(&'a UsacConfig),
}
impl Default for TraceContext<'_> {
    fn default() -> Self {
        Self::Packet(PacketLayout::default())
    }
}
impl<'a> TraceContext<'a> {
    pub fn for_frame(session: &'a crate::AnalysisSession, id: Option<crate::FrameId>) -> Self {
        use crate::MovieInventory;
        if let Some(description) = id.and_then(|id| session.mp4_description(id)) {
            if let Some(config) = description.flac_config() {
                return Self::Flac(config.stream_info());
            }
            if let Some(config) = description.alac_config() {
                return Self::Alac(config.specific());
            }
            if let Some(config) = description.usac_config() {
                return Self::Usac(config);
            }
        }
        Self::Packet(PacketLayout::for_frame(session, id))
    }
}

pub(crate) struct Syntax {
    pub kind: SubUnitKind,
    pub target: InspectTarget,
    pub label: &'static str,
    badge: &'static str,
    configuration: bool,
    watches: &'static [&'static str],
    pub trace: fn(Bytes, TraceContext<'_>) -> Trace,
    /// Fields in this syntax that need decoder context for a complete read.
    contextual: Option<fn(&wire_codec::SyntaxNode, &wire_codec::SyntaxNode) -> Option<UnitScope>>,
}

impl Syntax {
    pub fn profile(&self) -> SyntaxProfile {
        SyntaxProfile {
            scope: SyntaxScope::Codec,
            role: if self.configuration {
                RecordRole::Configuration
            } else if self.target == targets::OPUS_TAGS {
                RecordRole::Data
            } else {
                RecordRole::Audio
            },
            badge: self.badge,
            watches: self.watches,
            ..SyntaxProfile::default()
        }
    }
    pub fn unit_profile(&self) -> UnitProfile {
        UnitProfile {
            badge: self.badge,
            role: if self.configuration {
                UnitRole::Configuration
            } else if self.target == targets::OPUS_TAGS {
                UnitRole::Metadata
            } else {
                UnitRole::Audio
            },
        }
    }
}

fn trace<T: WireInspect<Error: From<wire_codec::WireCodecError>>>(
    bytes: Bytes,
    _: TraceContext<'_>,
) -> Trace {
    let report = T::inspect_bytes(bytes);
    (report.tree, report.parsed.err().map(|e| e.to_string()))
}

const ASC: Syntax = Syntax {
    kind: units::AUDIO_SPECIFIC_CONFIG,
    target: targets::AAC_AUDIO_SPECIFIC_CONFIG,
    label: "AudioSpecificConfig",
    badge: "ASC",
    configuration: true,
    watches: &["audio_object_type", "sampling_frequency_index"],
    contextual: None,
    trace: trace::<AudioSpecificConfig>,
};
pub(crate) const ADTS: Syntax = Syntax {
    kind: units::AAC_ADTS_FRAME,
    target: targets::AAC_ADTS_FRAME,
    label: "ADTS frame",
    badge: "ADTS",
    configuration: false,
    watches: &["sampling_frequency_index", "aac_frame_length"],
    contextual: Some(|_, node| AdtsFrame::is_contextual(node).then_some(UnitScope::Branch)),
    trace: trace::<AdtsFrame>,
};
const RAW_DATA_BLOCK: Syntax = Syntax {
    kind: units::AAC_RAW_DATA_BLOCK,
    target: targets::AAC_RAW_DATA_BLOCK,
    label: "AAC raw data block",
    badge: "AAC",
    configuration: false,
    watches: &[
        "id_syn_ele",
        "element_instance_tag",
        "global_gain",
        "max_sfb",
    ],
    contextual: Some(|_, node| RawDataBlockUnit::is_contextual(node).then_some(UnitScope::Branch)),
    trace: |bytes, context| match context {
        TraceContext::Packet(PacketLayout::AacLowDelay(first)) => {
            let report = low_delay::BlockPrefix::inspect_bytes_with(bytes, first);
            (report.tree, report.parsed.err().map(|e| e.to_string()))
        }
        TraceContext::Packet(_) => trace::<RawDataBlockUnit>(bytes, context),
        TraceContext::Flac(_) | TraceContext::Alac(_) | TraceContext::Usac(_) => (
            SyntaxTree::default(),
            Some("AAC block requires an AAC layout".into()),
        ),
    },
};
const USAC_FRAME: Syntax = Syntax {
    kind: units::USAC_FRAME,
    target: targets::USAC_FRAME,
    label: "USAC frame",
    badge: "USAC",
    configuration: false,
    watches: &["usac_independency_flag", "num_pre_roll_frames", "core_mode"],
    contextual: Some(|root, node| {
        (root.desc == UsacFrame::SCHEMA.root.descriptor() && UsacFrame::is_contextual(node))
            .then_some(UnitScope::Whole)
    }),
    trace: |bytes, context| {
        let TraceContext::Usac(config) = context else {
            return (
                SyntaxTree::default(),
                Some("USAC frame requires a USAC configuration".into()),
            );
        };
        let report = UsacFrame::inspect_bytes_with(bytes, FrameContext::new(config));
        (
            report.tree,
            report.parsed.err().map(|error| error.to_string()),
        )
    },
};
const OPUS_TAGS: Syntax = Syntax {
    kind: units::OPUS_TAGS,
    target: targets::OPUS_TAGS,
    label: "OpusTags",
    badge: "OpusTags",
    configuration: false,
    watches: &["vendor", "user_comment_list_length"],
    contextual: None,
    trace: trace::<codec_opus::tags::OpusTagsPacket>,
};
const OPUS_HEAD: Syntax = Syntax {
    kind: units::OPUS_HEAD,
    target: targets::OPUS_HEAD,
    label: "OpusHead",
    badge: "OpusHead",
    configuration: true,
    watches: &["output_channel_count", "pre_skip"],
    contextual: None,
    trace: trace::<OpusHead>,
};
const DOPS: Syntax = Syntax {
    kind: units::OPUS_SPECIFIC_BOX,
    target: targets::OPUS_SPECIFIC_BOX,
    label: "dOps",
    badge: "dOps",
    configuration: true,
    watches: &["output_channel_count", "pre_skip"],
    contextual: None,
    trace: trace::<OpusSpecificBox>,
};
const OPUS_PACKET: Syntax = Syntax {
    kind: units::OPUS_PACKET,
    target: targets::OPUS_PACKET,
    label: "Opus Packet",
    badge: "Opus",
    configuration: false,
    watches: &["config", "c"],
    contextual: Some(|_, node| OpusAccessUnit::is_contextual(node).then_some(UnitScope::Branch)),
    trace: |bytes, context| {
        let TraceContext::Packet(layout) = context else {
            return (
                SyntaxTree::default(),
                Some("Opus packet requires an Opus layout".into()),
            );
        };
        let report = OpusAccessUnit::inspect_bytes_with(bytes, layout.opus_streams());
        (report.tree, report.parsed.err().map(|e| e.to_string()))
    },
};
const MPEG_FRAME: Syntax = Syntax {
    kind: units::MP3_FRAME,
    target: targets::MP3_FRAME,
    label: "Layer III frame",
    badge: "MP3",
    configuration: false,
    watches: &[
        "bitrate_index",
        "sampling_frequency_index",
        "main_data_begin",
    ],
    contextual: Some(|_, node| {
        (node.desc == Mp3Frame::F.main_data.descriptor()).then_some(UnitScope::Branch)
    }),
    trace: trace::<Mp3Frame>,
};
const DAC3: Syntax = Syntax {
    kind: units::AC3_SPECIFIC_BOX,
    target: targets::AC3_SPECIFIC_BOX,
    label: "dac3",
    badge: "dac3",
    configuration: true,
    watches: &["fscod", "acmod", "lfeon", "bit_rate_code"],
    contextual: None,
    trace: trace::<Ac3Config>,
};
const SYNCFRAME: Syntax = Syntax {
    kind: units::AC3_FRAME,
    target: targets::AC3_FRAME,
    label: "AC-3 syncframe",
    badge: "AC-3",
    configuration: false,
    watches: &["fscod", "frmsizecod", "acmod", "lfeon"],
    contextual: Some(|root, node| {
        (root.desc == Ac3Frame::SCHEMA.root.descriptor()
            && node.desc == Ac3Frame::F.body.descriptor())
        .then_some(UnitScope::Branch)
    }),
    trace: trace::<Ac3Frame>,
};

/// The checked frame supplies its own clock. Do not infer it from the
/// transport timescale or from a declaration on a different track.
#[derive(Debug, Clone)]
pub(crate) struct FrameInfo<C = AudioConfig> {
    pub config: C,
    pub rate: u32,
    pub samples: u32,
    pub channels: u8,
    pub bitrate: u32,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum FrameError {
    #[error("Invalid audio specific configuration")]
    Aac(#[from] codec_aac::errors::AACCodecError),
    #[error("Invalid Opus record")]
    Opus(#[from] codec_opus::errors::OpusCodecError),
    #[error("Invalid Layer III frame")]
    Mp3(#[from] codec_mp3::Mp3Error),
    #[error("Invalid AC-3 or E-AC-3 access unit")]
    Ac3(#[from] codec_ac3::Ac3Error),
}

impl FrameError {
    /// Recoverable failures stay with their indexed record. Only include
    /// fields explicitly selected by the codec, never the raw error text.
    pub(crate) fn report(&self) -> yams_diagnostics::DiagnosticReport {
        use yams_diagnostics::{Diagnostic, DiagnosticReport};
        DiagnosticReport::capture(self).with_fallback(self.diagnostic_or("audio.frame"))
    }
}

impl yams_diagnostics::Diagnostic for FrameError {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        match self {
            Self::Aac(error) => error.diagnostic(),
            Self::Opus(error) => error.diagnostic(),
            Self::Mp3(error) => error.diagnostic(),
            Self::Ac3(error) => error.diagnostic(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Framing {
    pub length: fn(&[u8]) -> Result<Option<usize>, FrameError>,
    pub parse: fn(Bytes) -> Result<ParsedFrame, FrameError>,
    pub views: &'static [ViewDescriptor],
}

/// The header can still locate the next access unit after a checksum failure.
/// Only a verified frame can establish decoder state.
pub(crate) struct ParsedFrame<C = AudioConfig> {
    pub info: FrameInfo<C>,
    pub checksum: Result<(), FrameError>,
}

impl<C> ParsedFrame<C> {
    pub fn verified(self) -> Result<FrameInfo<C>, FrameError> {
        self.checksum?;
        Ok(self.info)
    }
}

impl Framing {
    pub fn read(&self, bytes: Bytes) -> Result<FrameInfo, FrameError> {
        (self.parse)(bytes)?.verified()
    }
}

/// Packet grammar selected by the active sequence header. A missing
/// layout means there is no grammar we can safely attach to the sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PacketLayout {
    #[default]
    Single,
    Opus {
        streams: NonZeroU8,
        channels: u16,
    },
    AacLowDelay(low_delay::FirstElement),
}

impl PacketLayout {
    fn from_head(head: &OpusHead) -> Self {
        Self::Opus {
            streams: head.channel_mapping.stream_count(),
            channels: head.output_channel_count.get().into(),
        }
    }

    fn aac(asc: &AudioSpecificConfig) -> Option<Self> {
        if RawDataBlockPrefix::matches_config(asc) {
            Some(Self::Single)
        } else {
            low_delay::FirstElement::from_config(asc).map(Self::AacLowDelay)
        }
    }

    fn opus_streams(self) -> NonZeroU8 {
        match self {
            Self::Opus { streams, .. } => streams,
            _ => NonZeroU8::MIN,
        }
    }

    fn opus_channels(self) -> Option<u16> {
        match self {
            Self::Opus { channels, .. } => Some(channels),
            _ => None,
        }
    }

    pub fn for_frame(session: &crate::AnalysisSession, frame: Option<crate::FrameId>) -> Self {
        use crate::ingest::flv::FlvSession;
        let Some(frame) = frame.and_then(|id| session.frame(id)) else {
            return Self::default();
        };
        let Some(provider) = binding(&frame.codec) else {
            return Self::default();
        };
        if let Some(config) = effective_audio_config(session, frame.id) {
            return provider.grammar.layout(Some(config)).unwrap_or_default();
        }
        provider
            .flv_layout(session.flv_config_at(frame.byte_range.start).audio_mapping)
            .unwrap_or_default()
    }
}

pub(crate) type Declaration = Option<(CodecId, Option<PacketLayout>)>;
type PacketReader = fn(&[u8], PacketLayout) -> Result<PacketInfo, FrameError>;

/// A sequence header can be inspected even if its declared sample mapping
/// needs a different packet grammar. Empty announcements carry no updates.
pub(crate) struct FlvAudio {
    pub header: &'static Syntax,
    pub read_header: fn(Bytes) -> Result<Option<HeaderInfo>, FrameError>,
    pub read_packet: Option<PacketReader>,
}

pub(crate) struct HeaderInfo {
    pub rate: Option<u32>,
    pub channels: Option<u16>,
    pub packet_layout: Option<PacketLayout>,
}

pub(super) struct PacketInfo {
    pub rate: u32,
    pub channels: u16,
    pub samples: u32,
    pub duration: String,
}

impl PacketInfo {
    pub fn milliseconds(&self) -> Option<i64> {
        let n = u64::from(self.samples) * 1000;
        let rate = u64::from(self.rate);
        n.is_multiple_of(rate).then(|| (n / rate) as i64)
    }
}

fn opus_layout(config: Option<&AudioConfig>) -> Option<PacketLayout> {
    match config {
        None => Some(PacketLayout::default()),
        Some(AudioConfig::Opus(c)) => match &c.channel_mapping {
            Some(mapping) => Some(PacketLayout::Opus {
                streams: mapping.stream_count(),
                channels: c.channels.count().into(),
            }),
            None if c.channels.count() <= 2 => Some(PacketLayout::default()),
            // A transport channel count alone does not describe multiplexing.
            None => None,
        },
        _ => None,
    }
}

fn opus_packet(bytes: &[u8], layout: PacketLayout) -> Result<PacketInfo, FrameError> {
    let samples = OpusAccessUnit::samples_48k(bytes, layout.opus_streams())?;
    let duration = std::time::Duration::from_micros(u64::from(samples) * 1_000_000 / 48_000);
    Ok(PacketInfo {
        rate: 48_000,
        channels: layout
            .opus_channels()
            .unwrap_or_else(|| u16::from(OpusToc::from_byte(bytes[0]).channels().get())),
        samples,
        duration: format!("{duration:?}"),
    })
}

/// Identifying a codec does not establish its packet grammar. An MP4-only
/// declaration is bound by the sample description, outside AudioConfig.
enum PacketGrammar {
    Single,
    Configured(fn(Option<&AudioConfig>) -> Option<PacketLayout>),
    Mp4Only,
}

impl PacketGrammar {
    fn layout(&self, config: Option<&AudioConfig>) -> Option<PacketLayout> {
        match self {
            Self::Single => Some(PacketLayout::default()),
            Self::Configured(resolve) => resolve(config),
            Self::Mp4Only => None,
        }
    }
}

pub(crate) struct Binding {
    pub codec: CodecKind,
    common: &'static [AudioCodecCommon],
    pub sample: Option<&'static Syntax>,
    /// Packet grammar is independent of the installed PCM backend.
    grammar: PacketGrammar,
    pub mp4_config: Option<&'static Syntax>,
    pub flv: Option<FlvAudio>,
    pub framing: Option<Framing>,
    /// Whether the first selected sample can be decoded without earlier bytes.
    pub independent: Option<fn(Bytes) -> Result<bool, FrameError>>,
    demuxed: Option<demuxed::Project>,
    pub install: fn(&mut TrackAnalyzers, &Binding),
    limit: fn(&AudioConfig) -> Option<TrackCapabilityReason>,
}

impl Binding {
    pub fn id(&self) -> CodecId {
        self.codec.id().expect("built-in audio codec identity")
    }

    pub fn preview_limit(&self, config: &AudioConfig) -> Option<TrackCapabilityReason> {
        if !self.common.contains(&AudioCodecCommon::from(config)) {
            return Some(TrackCapabilityReason::InvalidDecoderConfig {
                code: "incompatible_audio_config".to_owned(),
            });
        }
        (self.limit)(config)
    }

    pub fn flv_layout(&self, declaration: Declaration) -> Option<PacketLayout> {
        if matches!(self.grammar, PacketGrammar::Mp4Only) {
            return None;
        }
        declaration
            .filter(|(id, _)| *id == self.id())
            .map_or_else(|| self.grammar.layout(None), |(_, layout)| layout)
    }

    pub fn flv_syntax(&self, kind: FrameKind, declaration: Declaration) -> Option<&'static Syntax> {
        let allowed = self.flv_layout(declaration).is_some();
        match kind {
            FrameKind::Config => Some(self.flv.as_ref()?.header),
            FrameKind::Audio if allowed => self.sample,
            _ => None,
        }
    }

    fn packet(&self, config: Option<&AudioConfig>) -> Option<&'static Syntax> {
        self.sample
            .filter(|_| self.grammar.layout(config).is_some())
    }

    pub fn mp4_syntax(
        &self,
        kind: FrameKind,
        config: Option<&media_core::MediaFrame>,
    ) -> Option<&'static Syntax> {
        match kind {
            FrameKind::Config => self.mp4_config,
            FrameKind::Audio if matches!(self.grammar, PacketGrammar::Mp4Only) => self.sample,
            FrameKind::Audio => self.packet(match config {
                Some(media_core::MediaFrame::AudioConfig { config, .. }) => Some(config),
                _ => None,
            }),
            _ => None,
        }
    }
}

const G711_SAMPLE: Syntax = Syntax {
    kind: units::G711_FRAME,
    target: targets::G711_FRAME,
    label: "G.711 Frame",
    badge: "G.711",
    configuration: false,
    watches: &[],
    trace: trace::<codec_g711::G711Frame>,
    contextual: None,
};
const G722_SAMPLE: Syntax = Syntax {
    kind: units::G722_FRAME,
    target: targets::G722_FRAME,
    label: "G.722 Frame",
    badge: "G.722",
    configuration: false,
    watches: &[],
    trace: trace::<codec_g722::G722Frame>,
    contextual: None,
};

fn fixed(providers: &mut TrackAnalyzers, binding: &Binding) {
    let framing = binding.framing.expect("fixed-duration audio framing");
    providers
        .register_audio(binding.id(), Fixed::new(framing))
        .expect("unique audio provider");
}

pub(crate) static BUILTINS: &[Binding] = &[
    eac3::BINDING,
    flac::BINDING,
    alac::BINDING,
    Binding {
        codec: USAC,
        common: &[],
        grammar: PacketGrammar::Mp4Only,
        sample: Some(&USAC_FRAME),
        mp4_config: Some(&ASC),
        framing: None,
        flv: None,
        independent: None,
        demuxed: None,
        install: |providers, binding| {
            file_audio::install(
                providers,
                binding,
                const {
                    &[ViewDescriptor {
                        key: Key::literal("usac-clock"),
                        title: "USAC access units and sample clock",
                        kind: ViewKind::AudioTiming,
                    }]
                },
                |desc| {
                    let config = desc.usac_config()?;
                    Some(analyzer_core::AudioProperties {
                        programs: Vec::new(),
                        sample_rate: Some(config.frequency().hz()),
                        channels: config.output_channels().map(u16::from),
                        bit_rate: None,
                    })
                },
            );
        },
        limit: |_| None,
    },
    Binding {
        codec: AAC,
        independent: None,
        demuxed: Some(demuxed::aac),
        common: &[AudioCodecCommon::AAC],
        sample: Some(&RAW_DATA_BLOCK),
        grammar: PacketGrammar::Configured(|c| match c {
            Some(AudioConfig::AAC(asc)) => PacketLayout::aac(asc),
            _ => None,
        }),
        mp4_config: Some(&ASC),
        framing: None,
        flv: Some(FlvAudio {
            header: &ASC,
            read_header: |payload| {
                if payload.is_empty() {
                    return Ok(None);
                }
                let asc = AudioSpecificConfig::parse(&payload)?;
                let (rate, channels) = crate::index::audio::aac_output(&asc);
                Ok(Some(HeaderInfo {
                    rate,
                    channels,
                    packet_layout: PacketLayout::aac(&asc),
                }))
            },
            read_packet: None,
        }),
        install: |set, binding| {
            set.register_audio(binding.id(), Aac::default())
                .expect("unique AAC provider")
        },
        limit: |config| {
            let AudioConfig::AAC(asc) = config else {
                return None;
            };
            crate::model::aac_preview_limit(asc)
        },
    },
    Binding {
        codec: OPUS,
        independent: None,
        demuxed: Some(demuxed::opus),
        common: &[AudioCodecCommon::OPUS],
        grammar: PacketGrammar::Configured(opus_layout),
        sample: Some(&OPUS_PACKET),
        mp4_config: Some(&DOPS),
        framing: None,
        flv: Some(FlvAudio {
            header: &OPUS_HEAD,
            read_header: |payload| {
                let head = OpusHead::decode_exact(payload)?;
                Ok(Some(HeaderInfo {
                    rate: Some(48_000),
                    channels: Some(head.output_channel_count.get().into()),
                    packet_layout: Some(PacketLayout::from_head(&head)),
                }))
            },
            read_packet: Some(opus_packet),
        }),
        install: |set, binding| {
            set.register_audio(binding.id(), Opus::default())
                .expect("unique Opus provider")
        },
        limit: |config| {
            let AudioConfig::Opus(opus) = config else {
                return None;
            };
            opus.channel_mapping
                .as_ref()
                .filter(|m| !m.can_render())
                .map(|m| opus_mapping(m.family()))
        },
    },
    Binding {
        independent: Some(
            |bytes| Ok(Mp3Frame::decode_exact(bytes)?.side_info.main_data_begin == 0),
        ),
        codec: MP3,
        common: &[AudioCodecCommon::MP3, AudioCodecCommon::MP38KHZ],
        grammar: PacketGrammar::Single,
        sample: Some(&MPEG_FRAME),
        mp4_config: None,
        flv: None,
        install: fixed,
        demuxed: Some(demuxed::fixed),
        limit: |_| None,
        framing: Some(Framing {
            length: |bytes| Ok(Mp3Frame::peek_frame_len(bytes)?),
            parse: |bytes| {
                let frame = Mp3Frame::decode_exact(bytes)?;
                let config = frame.config();
                Ok(ParsedFrame {
                    checksum: frame.validate_crc().map_err(Into::into),
                    info: FrameInfo {
                        config: AudioConfig::Mp3(config),
                        rate: config.sample_rate(),
                        samples: config.samples_per_frame(),
                        channels: config.channels(),
                        bitrate: frame.header.bitrate_bps(),
                    },
                })
            },
            views: &[ViewDescriptor {
                key: Key::literal("layer-iii-clock"),
                title: "Layer III frames and granules",
                kind: ViewKind::AudioTiming,
            }],
        }),
    },
    Binding {
        independent: None,
        codec: AC3,
        common: &[AudioCodecCommon::AC3],
        grammar: PacketGrammar::Single,
        sample: Some(&SYNCFRAME),
        mp4_config: Some(&DAC3),
        flv: None,
        install: fixed,
        demuxed: Some(demuxed::fixed),
        limit: |_| None,
        framing: Some(Framing {
            length: |bytes| Ok(Ac3Frame::peek_frame_len(bytes)?),
            parse: |bytes| {
                let frame = Ac3Frame::decode_exact(bytes)?;
                let config = frame.config();
                Ok(ParsedFrame {
                    checksum: frame.validate_crc().map_err(Into::into),
                    info: FrameInfo {
                        config: AudioConfig::Ac3(config),
                        rate: config.sample_rate(),
                        samples: config.samples_per_frame(),
                        channels: config.channels(),
                        bitrate: config.bit_rate(),
                    },
                })
            },
            views: &[ViewDescriptor {
                key: Key::literal("ac3-clock"),
                title: "Syncframes, blocks and speaker layout",
                kind: ViewKind::AudioTiming,
            }],
        }),
    },
    Binding {
        independent: Some(|_| Ok(true)),
        codec: G711_PCMU,
        common: &[AudioCodecCommon::G711MULawLogarithmicPCM],
        grammar: PacketGrammar::Single,
        sample: Some(&G711_SAMPLE),
        mp4_config: None,
        flv: None,
        install: |set, binding| {
            set.register_audio(
                binding.id(),
                crate::index::audio::SampleAudio {
                    rate: 8_000,
                    samples_per_byte: 1,
                    bitrate: 64_000,
                    ..Default::default()
                },
            )
            .expect("unique PCMU provider")
        },
        demuxed: Some(demuxed::sample_audio),
        limit: |_| None,
        framing: None,
    },
    Binding {
        independent: Some(|_| Ok(true)),
        codec: G711_PCMA,
        common: &[AudioCodecCommon::G711ALawLogarithmicPCM],
        grammar: PacketGrammar::Single,
        sample: Some(&G711_SAMPLE),
        mp4_config: None,
        flv: None,
        install: |set, binding| {
            set.register_audio(
                binding.id(),
                crate::index::audio::SampleAudio {
                    rate: 8_000,
                    samples_per_byte: 1,
                    bitrate: 64_000,
                    ..Default::default()
                },
            )
            .expect("unique PCMA provider")
        },
        demuxed: Some(demuxed::sample_audio),
        limit: |_| None,
        framing: None,
    },
    Binding {
        independent: None,
        codec: G722,
        common: &[AudioCodecCommon::G722],
        grammar: PacketGrammar::Single,
        sample: Some(&G722_SAMPLE),
        mp4_config: None,
        flv: None,
        install: |set, binding| {
            set.register_audio(
                binding.id(),
                crate::index::audio::SampleAudio {
                    rate: 16_000,
                    samples_per_byte: 2,
                    bitrate: 64_000,
                    ..Default::default()
                },
            )
            .expect("unique G.722 provider")
        },
        demuxed: Some(demuxed::sample_audio),
        limit: |_| None,
        framing: None,
    },
];

pub(crate) fn binding(codec: &CodecKind) -> Option<&'static Binding> {
    let id = codec.id()?;
    BUILTINS.iter().find(|binding| binding.id() == id)
}

pub(crate) fn identify(codec: AudioCodecCommon) -> CodecKind {
    BUILTINS
        .iter()
        .find(|binding| binding.common.contains(&codec))
        .map_or_else(
            || CodecKind::Unknown(codec.get_codec_name().to_owned()),
            |b| b.codec.clone(),
        )
}

fn syntaxes() -> impl Iterator<Item = &'static Syntax> {
    [&ADTS, &OPUS_TAGS]
        .into_iter()
        .chain(BUILTINS.iter().flat_map(|b| {
            [b.sample, b.mp4_config, b.flv.as_ref().map(|flv| flv.header)]
                .into_iter()
                .flatten()
        }))
}

pub(crate) fn contextual_unit(
    root: &wire_codec::SyntaxNode,
    node: &wire_codec::SyntaxNode,
) -> Option<(SubUnitKind, UnitScope)> {
    syntaxes().find_map(|syntax| {
        let scope = (syntax.contextual?)(root, node)?;
        Some((syntax.kind, scope))
    })
}

pub(crate) fn by_target(target: InspectTarget) -> Option<&'static Syntax> {
    syntaxes().find(|entry| entry.target == target)
}

pub(crate) fn by_unit(unit: &SubUnitKind) -> Option<&'static Syntax> {
    syntaxes().find(|entry| entry.kind == *unit)
}
