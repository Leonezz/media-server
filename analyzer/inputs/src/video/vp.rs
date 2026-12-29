//! VP8 and VP9 use the same configuration envelope. Their coded samples
//! have different grammars, including the optional VP9 superframe index.
use super::*;
use crate::{
    codecs,
    ingest::{
        presentation::{Producers, Vp8, Vp9},
        vp,
    },
    targets as t, units as u,
};
use analyzer_core::{AnalysisSession, Key, model::PreviewLimit, presentation::PictureId};
use codec_vp8::{
    frame::Vp8Frame,
    vpcc::{VpCodec, VpCodecConfigurationRecord, VpLevelPolicy, VpcCFullBox},
};
use codec_vp9::{
    header::{Vp9ColorConfig, Vp9Frame, Vp9PictureSize, Vp9Profile},
    superframe::{Vp9Superframe, Vp9SuperframeIndex},
};
use wire_codec::{WireInspect, WireInspectWith};

pub(super) const VP8: Binding = Binding {
    codec: codecs::VP8,
    common: Some(VideoCodecCommon::VP8),
    install: install::<Producers<Vp8>>,
    create: || Box::new(Reader::new(VpCodec::Vp8)),
    limit: Some(|_| None),
    configuration: Some(config_syntax(|raw, _| config(raw, VpCodec::Vp8))),
    syntax: &[Syntax::new(
        t::VP8_FRAME,
        "VP8",
        RecordRole::Video,
        |raw, _| trace(Vp8Frame::inspect_bytes(raw)),
    )],
    unit: |kind| match kind {
        u::VP8_FRAME => Some(UnitProfile {
            badge: "VP8",
            role: UnitRole::Video,
        }),
        u::VP_CODEC_CONFIG => Some(VP_CONFIG),
        _ => None,
    },
    roots: &["sample_data", "vpcc_record", "vpcc_full_box", "vp8_frame"],
    sample: |raw, _, _| trace(Vp8Frame::inspect_bytes(raw)),
    contextual: |_, node, _| {
        (node.desc == Vp8Frame::F.compressed_data.descriptor()).then_some(u::VP8_FRAME)
    },
    mount: None,
};

pub(super) const VP9: Binding = Binding {
    codec: codecs::VP9,
    common: Some(VideoCodecCommon::VP9),
    install: install::<Producers<Vp9>>,
    create: || Box::new(Reader::new(VpCodec::Vp9)),
    limit: Some(|config| {
        let VideoConfig::Vp9(vp9) = config else {
            return None;
        };
        vp9.vpcc.validate_for(VpCodec::Vp9).is_err().then(|| {
            TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
                Key::literal("unsupported_vp9_format"),
                "Unsupported VP9 profile, bit depth or chroma sampling in vpcC",
            ))
        })
    }),
    configuration: Some(config_syntax(|raw, _| config(raw, VpCodec::Vp9))),
    syntax: &[
        Syntax::new(t::VP9_FRAME_HEADER, "VP9", RecordRole::Video, |raw, _| {
            trace(Vp9Superframe::inspect_sample(raw))
        }),
        Syntax::new(
            t::VP9_SUPERFRAME_INDEX,
            "VP9 index",
            RecordRole::Video,
            |raw, _| trace(Vp9SuperframeIndex::inspect_bytes(raw)),
        ),
    ],
    unit: |kind| match kind {
        u::VP9_FRAME => Some(UnitProfile {
            badge: "VP9",
            role: UnitRole::Video,
        }),
        u::VP9_SUPERFRAME_INDEX => Some(UnitProfile {
            badge: "VP9 index",
            role: UnitRole::Metadata,
        }),
        u::VP_CODEC_CONFIG => Some(VP_CONFIG),
        _ => None,
    },
    roots: &[
        "sample_data",
        "vpcc_record",
        "vpcc_full_box",
        "vp9_superframe",
        "vp9_frame",
    ],
    sample: |raw, _, _| trace(Vp9Superframe::inspect_sample(raw)),
    contextual: |_, node, _| {
        (node.desc == Vp9Frame::F.coded_frame.descriptor()).then_some(u::VP9_FRAME)
    },
    mount: None,
};

const VP_CONFIG: UnitProfile = UnitProfile {
    badge: "vpcC",
    role: UnitRole::Configuration,
};
const fn config_syntax(inspect: fn(Bytes, &VideoParameters) -> Trace) -> Syntax {
    Syntax {
        standalone: Some(|bytes| {
            let policy = VpLevelPolicy::AllowV1_0Undefined;
            if bytes.len() == VpCodecConfigurationRecord::LEN {
                trace(VpCodecConfigurationRecord::inspect_bytes_with(
                    bytes, policy,
                ))
            } else {
                trace(VpcCFullBox::inspect_bytes_with(bytes, policy))
            }
        }),
        ..Syntax::new(
            t::VP_CODEC_CONFIG,
            "vpcC",
            RecordRole::Configuration,
            inspect,
        )
    }
}
fn config(bytes: Bytes, codec: VpCodec) -> Trace {
    trace(VpCodecConfigurationRecord::inspect_vpcc_flexible(
        bytes, codec,
    ))
}

#[derive(Debug)]
struct Reader {
    codec: VpCodec,
    invalid_config: bool,
}
impl Reader {
    fn new(codec: VpCodec) -> Self {
        Self {
            codec,
            invalid_config: false,
        }
    }
}
impl AccessUnits for Reader {
    fn read(&mut self, mut packet: Packet<'_>) -> Outcome {
        if packet.kind == FrameKind::Config {
            packet.append(u::VP_CODEC_CONFIG, t::VP_CODEC_CONFIG, "vpcC");
            self.invalid_config = packet.truncated
                || VpCodecConfigurationRecord::decode_vpcc_flexible(&packet.bytes, self.codec)
                    .is_err();
            return Outcome::new(packet.kind, self.invalid_config);
        }
        let parsed = vp::index_sample(
            self.codec,
            packet.bytes,
            packet.start,
            packet.id,
            packet.units,
            packet.children,
        );
        let kind = if matches!(parsed, Ok(true)) && !self.invalid_config {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        };
        Outcome::new(kind, parsed.is_err())
    }
}

/// Coded facts for one VP9 reconstruction, independent of the sample
/// that displays it. Missing references may leave just the size unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vp9PictureFormat {
    pub profile: Vp9Profile,
    pub color: Option<Vp9ColorConfig>,
    pub size: Option<Vp9PictureSize>,
}

/// Resolve a hidden or visible picture without reopening its payload.
/// For show-existing, pass the display event's target picture.
pub fn indexed_vp9_picture(
    session: &AnalysisSession,
    picture: PictureId,
) -> Option<Vp9PictureFormat> {
    use crate::index::BuiltinSession;
    let graph = session.presentation();
    let producer = graph.action(graph.picture(picture)?.producer)?;
    if session.frame(producer.record)?.codec != codecs::VP9 {
        return None;
    }
    let analyzer = session.builtin()?.analyzers.video(codecs::VP9_ID)?;
    (analyzer as &dyn std::any::Any)
        .downcast_ref::<Producers<Vp9>>()?
        .format(producer.track, picture)
}

/// A VP9 keyframe can initialize a decoder without an out-of-band codec
/// record. This synthesized record is only for decoder startup. It is not
/// a configuration frame and has no source coordinates in the recording.
pub struct Vp9Restart {
    pub width: u32,
    pub height: u32,
    pub vpcc: Vec<u8>,
}

impl Vp9Restart {
    pub fn from_keyframe(raw: &Bytes) -> Option<Self> {
        use codec_vp9::config::{VpcCFullBox, inspect_vp9_sample, vpcc_from_vp9_intra_info};
        use wire_codec::WireEncode;

        let header = inspect_vp9_sample(raw).ok()?;
        if !header.is_keyframe() {
            return None;
        }
        let intra = header.intra_info()?;
        let config = vpcc_from_vp9_intra_info(header.profile, intra, None).ok()?;
        Some(Self {
            width: intra.width.get(),
            height: intra.height.get(),
            vpcc: VpcCFullBox::from(config).encode_to_vec().ok()?,
        })
    }
}
