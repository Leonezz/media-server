//! Audio capabilities installed by the built-in input bundle. A reader
//! supplies framing, the binding supplies the grammar and the sample clock.
use analyzer_core::{
    CodecId, CodecKind, FrameKind, InspectTarget, Key, SubUnitKind, TrackAnalyzers,
    TrackCapabilityReason, ViewDescriptor, ViewKind,
    inspect::{RecordRole, SyntaxProfile, SyntaxScope, UnitProfile, UnitRole},
};
use codec_aac::{
    adts::AdtsFrame, mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    raw_data_block::RawDataBlockPrefix,
};
use codec_ac3::{Ac3Config, Ac3Frame};
use codec_common::audio::{AudioCodecCommon, AudioConfig};
use codec_mp3::Mp3Frame;
use codec_opus::{
    dops::OpusSpecificBox,
    head::OpusHead,
    packet::{OpusPacket, OpusPacketSummary},
};
use tokio_util::bytes::Bytes;
use wire_codec::{SyntaxTree, WireDecode, WireFrame, WireInspect};

mod demuxed;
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
    if !containers.negotiated.is_empty()
        && let Some(frame) = session.frame(id)
        && let Some(header) = session.sample_binding(frame).configuration
        && let Some(config) = containers.negotiated.get(&header)
    {
        return Some(&config.config);
    }
    if let Some(run) = containers.elementary.at(id) {
        return Some(&run.info.config);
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
pub(crate) struct NegotiatedAudio {
    pub config: AudioConfig,
    pub duration_us: Option<u64>,
}

pub(crate) type Trace = (SyntaxTree, Option<String>);

pub(crate) struct Syntax {
    pub kind: SubUnitKind,
    pub target: InspectTarget,
    pub label: &'static str,
    badge: &'static str,
    configuration: bool,
    watches: &'static [&'static str],
    pub trace: fn(Bytes) -> Trace,
    /// Fields in this syntax that need decoder context for a complete read.
    contextual: Option<fn(&wire_codec::SyntaxNode) -> bool>,
}

impl Syntax {
    pub fn profile(&self) -> SyntaxProfile {
        SyntaxProfile {
            scope: SyntaxScope::Codec,
            role: if self.configuration {
                RecordRole::Configuration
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
            } else {
                UnitRole::Audio
            },
        }
    }
}

fn trace<T: WireInspect<Error: From<wire_codec::WireCodecError>>>(bytes: Bytes) -> Trace {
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
    contextual: None,
    trace: trace::<AdtsFrame>,
};
const RAW_DATA_BLOCK: Syntax = Syntax {
    kind: units::AAC_RAW_DATA_BLOCK,
    target: targets::AAC_RAW_DATA_BLOCK,
    label: "AAC raw data block",
    badge: "AAC",
    configuration: false,
    watches: &["id_syn_ele", "element_instance_tag"],
    contextual: None,
    trace: trace::<RawDataBlockPrefix>,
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
    contextual: None,
    trace: trace::<OpusPacket>,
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
    contextual: Some(|node| node.desc == Mp3Frame::F.main_data.descriptor()),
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
    contextual: Some(|node| node.desc == Ac3Frame::F.body.descriptor()),
    trace: trace::<Ac3Frame>,
};

/// The checked frame supplies its own clock. Do not infer it from the
/// transport timescale or from a declaration on a different track.
#[derive(Debug, Clone)]
pub(crate) struct FrameInfo {
    pub config: AudioConfig,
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
    #[error("Invalid AC-3 syncframe")]
    Ac3(#[from] codec_ac3::Ac3Error),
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
pub(crate) struct ParsedFrame {
    pub info: FrameInfo,
    pub checksum: Result<(), FrameError>,
}

impl ParsedFrame {
    pub fn verified(self) -> Result<FrameInfo, FrameError> {
        self.checksum?;
        Ok(self.info)
    }
}

impl Framing {
    pub fn read(&self, bytes: Bytes) -> Result<FrameInfo, FrameError> {
        (self.parse)(bytes)?.verified()
    }
}

type PacketReader = fn(&[u8]) -> Result<PacketInfo, FrameError>;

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
    pub packet_syntax: bool,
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

fn opus_packet(bytes: &[u8]) -> Result<PacketInfo, FrameError> {
    let packet = OpusPacketSummary::inspect(bytes)?;
    Ok(PacketInfo {
        rate: 48_000,
        channels: u16::from(packet.toc.channels().get()),
        samples: packet.total_samples_48k(),
        duration: format!("{:?}", packet.duration()),
    })
}

pub(crate) struct Binding {
    pub codec: CodecKind,
    common: &'static [AudioCodecCommon],
    pub sample: Option<&'static Syntax>,
    /// Packet grammar is independent of the installed PCM backend.
    accepts_packet: fn(Option<&AudioConfig>) -> bool,
    pub mp4_config: Option<&'static Syntax>,
    pub flv: Option<FlvAudio>,
    pub framing: Option<Framing>,
    /// Whether the first selected sample can be decoded without earlier bytes.
    pub independent: Option<fn(Bytes) -> Result<bool, FrameError>>,
    demuxed: demuxed::Project,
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

    pub fn flv_syntax(
        &self,
        kind: FrameKind,
        declaration: Option<(CodecId, bool)>,
    ) -> Option<&'static Syntax> {
        let allowed = declaration
            .filter(|(id, _)| *id == self.id())
            .map_or_else(|| (self.accepts_packet)(None), |(_, supported)| supported);
        match kind {
            FrameKind::Config => Some(self.flv.as_ref()?.header),
            FrameKind::Audio if allowed => self.sample,
            _ => None,
        }
    }

    fn packet(&self, config: Option<&AudioConfig>) -> Option<&'static Syntax> {
        self.sample.filter(|_| (self.accepts_packet)(config))
    }

    pub fn mp4_syntax(
        &self,
        kind: FrameKind,
        config: Option<&media_core::MediaFrame>,
    ) -> Option<&'static Syntax> {
        match kind {
            FrameKind::Config => self.mp4_config,
            FrameKind::Audio => self.packet(match config {
                Some(media_core::MediaFrame::AudioConfig { config, .. }) => Some(config),
                _ => None,
            }),
            _ => None,
        }
    }
}

fn fixed(providers: &mut TrackAnalyzers, binding: &Binding) {
    let framing = binding.framing.expect("fixed-duration audio framing");
    providers
        .register_audio(binding.id(), Fixed::new(framing))
        .expect("unique audio provider");
}

pub(crate) static BUILTINS: &[Binding] = &[
    Binding {
        codec: AAC,
        independent: None,
        demuxed: demuxed::aac,
        common: &[AudioCodecCommon::AAC],
        sample: Some(&RAW_DATA_BLOCK),
        accepts_packet: |c| matches!(c, Some(AudioConfig::AAC(asc)) if RawDataBlockPrefix::matches_config(asc)),
        mp4_config: Some(&ASC),
        framing: None,
        flv: Some(FlvAudio {
            header: &ASC,
            read_header: |payload| {
                if payload.is_empty() {
                    return Ok(None);
                }
                let asc = AudioSpecificConfig::parse(&payload)?;
                Ok(Some(HeaderInfo {
                    rate: asc
                        .sampling_frequency
                        .or_else(|| asc.sampling_frequency_index.get_sampling_frequency()),
                    channels: asc.core_channels().map(u16::from),
                    packet_syntax: RawDataBlockPrefix::matches_config(&asc),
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
        demuxed: demuxed::opus,
        common: &[AudioCodecCommon::OPUS],
        accepts_packet: |c| {
            c.is_none_or(|c| matches!(c, AudioConfig::Opus(info)
            if info.channels.count() <= 2 && info.channel_mapping.as_ref().is_none_or(|mapping| mapping.family() == 0)))
        },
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
                    packet_syntax: head.channel_mapping.family() == 0,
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
            let family = opus.channel_mapping.as_ref().map_or(0, |m| m.family());
            (!crate::model::supports_opus_preview(family)).then(|| opus_mapping(family))
        },
    },
    Binding {
        independent: Some(
            |bytes| Ok(Mp3Frame::decode_exact(bytes)?.side_info.main_data_begin == 0),
        ),
        codec: MP3,
        common: &[AudioCodecCommon::MP3, AudioCodecCommon::MP38KHZ],
        accepts_packet: |_| true,
        sample: Some(&MPEG_FRAME),
        mp4_config: None,
        flv: None,
        install: fixed,
        demuxed: demuxed::fixed,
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
        accepts_packet: |_| true,
        sample: Some(&SYNCFRAME),
        mp4_config: Some(&DAC3),
        flv: None,
        install: fixed,
        demuxed: demuxed::fixed,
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
    std::iter::once(&ADTS).chain(BUILTINS.iter().flat_map(|b| {
        [b.sample, b.mp4_config, b.flv.as_ref().map(|flv| flv.header)]
            .into_iter()
            .flatten()
    }))
}

pub(crate) fn contextual_unit(node: &wire_codec::SyntaxNode) -> Option<SubUnitKind> {
    syntaxes()
        .find(|syntax| syntax.contextual.is_some_and(|matches| matches(node)))
        .map(|syntax| syntax.kind)
}

pub(crate) fn by_target(target: InspectTarget) -> Option<&'static Syntax> {
    syntaxes().find(|entry| entry.target == target)
}

pub(crate) fn by_unit(unit: &SubUnitKind) -> Option<&'static Syntax> {
    syntaxes().find(|entry| entry.kind == *unit)
}
