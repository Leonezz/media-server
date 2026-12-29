//! Identities exported by the built-in track analyzers.
use analyzer_core::{CodecKind, Key, TrackCapabilityReason, model::PreviewLimit};
use media_core::MediaFrame as Encoded;

/// Codecs installed by the input bundle, in provider order. Decoders are
/// installed independently by the host.
pub fn available() -> impl Iterator<Item = (analyzer_core::TrackKind, &'static CodecKind)> {
    use analyzer_core::TrackKind;
    crate::video::Bindings::default()
        .codecs()
        .map(|codec| (TrackKind::Video, codec))
        .chain(
            crate::audio::BUILTINS
                .iter()
                .map(|b| (TrackKind::Audio, &b.codec)),
        )
}

pub const AVC_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("H264");
pub const AVC: CodecKind = CodecKind::known(AVC_ID, "H.264");
pub const HEVC_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Hevc");
pub const HEVC: CodecKind = CodecKind::known(HEVC_ID, "HEVC");
pub const VVC_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Vvc");
pub const VVC: CodecKind = CodecKind::known(VVC_ID, "VVC");
pub const AV1_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Av1");
pub const AV1: CodecKind = CodecKind::known(AV1_ID, "AV1");
pub const AV2_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Av2");
pub const AV2: CodecKind = CodecKind::known(AV2_ID, "AV2");
pub const VP9_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Vp9");
pub const VP9: CodecKind = CodecKind::known(VP9_ID, "VP9");
pub const MPEG2_VIDEO_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Mpeg2Video");
pub const MPEG2_VIDEO: CodecKind = CodecKind::known(MPEG2_VIDEO_ID, "MPEG-2 Video");
pub const MPEG4_VISUAL_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Mpeg4Visual");
pub const MPEG4_VISUAL: CodecKind = CodecKind::known(MPEG4_VISUAL_ID, "MPEG-4 Visual");
pub const MJPEG_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Mjpeg");
pub const MJPEG: CodecKind = CodecKind::known(MJPEG_ID, "Motion JPEG");
pub const PRORES_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("ProRes");
pub const PRORES: CodecKind = CodecKind::known(PRORES_ID, "ProRes");
pub const VP8_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Vp8");
pub const VP8: CodecKind = CodecKind::known(VP8_ID, "VP8");
pub const AAC_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Aac");
pub const AAC: CodecKind = CodecKind::known(AAC_ID, "AAC");
pub const OPUS_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Opus");
pub const OPUS: CodecKind = CodecKind::known(OPUS_ID, "Opus");

pub const MP3_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Mp3");
pub const MP3: CodecKind = CodecKind::known(MP3_ID, "MP3");
pub const AC3_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Ac3");
pub const AC3: CodecKind = CodecKind::known(AC3_ID, "AC-3");
pub const EAC3_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Eac3");
pub const EAC3: CodecKind = CodecKind::known(EAC3_ID, "E-AC-3");
pub const G711_PCMU_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Pcmu");
pub const G711_PCMU: CodecKind = CodecKind::known(G711_PCMU_ID, "G.711 PCMU");
pub const G711_PCMA_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Pcma");
pub const G711_PCMA: CodecKind = CodecKind::known(G711_PCMA_ID, "G.711 PCMA");
pub const G722_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("G722");
pub const G722: CodecKind = CodecKind::known(G722_ID, "G.722");

pub(crate) fn aac_profile() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_aac_profile"),
        "Preview supports AAC-LC, HE-AAC and HE-AACv2",
    ))
}
pub(crate) fn aac_channels(configuration: u8) -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(
        PreviewLimit::new(
            Key::literal("unsupported_aac_channels"),
            format!("AAC preview does not support channelConfiguration {configuration}"),
        )
        .with_field(Key::literal("configuration"), configuration.into()),
    )
}
pub(crate) fn aac_sample_rate() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_aac_sample_rate"),
        "AAC has no scalefactor band layout at this sample rate",
    ))
}
pub(crate) fn aac_core_coder() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_aac_core_coder"),
        "AAC preview cannot use a dependent core coder",
    ))
}
pub(crate) fn avc_format() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_avc_format"),
        "Native H.264 analysis requires 8–14 bits per sample with matching depths for jointly coded components",
    ))
}
const H262_HEADER_ONLY: Key = Key::literal("h262_no_picture");
const VISUAL_HEADER_ONLY: Key = Key::literal("mpeg4_no_picture");

pub(crate) fn mpeg_picture_required(codec: &CodecKind) -> Option<TrackCapabilityReason> {
    let limit = match codec.id()? {
        MPEG2_VIDEO_ID => PreviewLimit::new(
            H262_HEADER_ONLY,
            "No framed H.262 picture with an active sequence",
        ),
        MPEG4_VISUAL_ID => PreviewLimit::new(
            VISUAL_HEADER_ONLY,
            "No framed coded MPEG-4 Visual picture with an active layer",
        ),
        _ => return None,
    };
    Some(TrackCapabilityReason::PreviewLimit(limit))
}

pub(crate) fn mpeg_header_only(caps: &mut crate::TrackCapabilities, codec: &CodecKind) {
    if !caps.indexed
        && caps.demux_supported
        && let Some(reason) = mpeg_picture_required(codec)
    {
        caps.reason = Some(reason);
        caps.preview_compatible = false;
    }
}

pub(crate) fn pending_mpeg_picture(reason: Option<&TrackCapabilityReason>) -> bool {
    matches!(reason,Some(TrackCapabilityReason::PreviewLimit(limit)) if matches!(limit.kind(),H262_HEADER_ONLY|VISUAL_HEADER_ONLY))
}

const HEVC_BASE_LAYER: Key = Key::literal("unsupported_hevc_base_layer");
const HEVC_FORMAT: Key = Key::literal("unsupported_hevc_format");

pub(crate) fn hevc_provisional(reason: Option<&TrackCapabilityReason>) -> bool {
    match reason {
        None => true,
        Some(TrackCapabilityReason::PreviewLimit(limit)) => {
            matches!(limit.kind(), HEVC_BASE_LAYER | HEVC_FORMAT)
        }
        _ => false,
    }
}

pub(crate) fn hevc_limit(
    base: bool,
    sps: Option<&codec_hevc::params::HevcSps>,
) -> Option<TrackCapabilityReason> {
    if !base {
        return Some(hevc_base_layer());
    }
    (!sps?.supports_reconstruction_format()).then(hevc_format)
}

pub(crate) fn hevc_base_layer() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        HEVC_BASE_LAYER,
        "HEVC preview requires a base layer in this stream",
    ))
}
pub(crate) fn hevc_format() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        HEVC_FORMAT,
        "Native HEVC analysis requires 8–16 bits with a common depth and no separate colour planes",
    ))
}
pub(crate) fn opus_mapping(family: u8) -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(
        PreviewLimit::new(
            Key::literal("unsupported_opus_mapping"),
            format!("Preview does not support Opus mapping family {family}"),
        )
        .with_field(Key::literal("family"), family.into()),
    )
}

pub(crate) fn preview_limit(
    video: crate::video::Bindings,
    codec: &CodecKind,
    config: Option<&Encoded>,
) -> Option<TrackCapabilityReason> {
    if let Some(binding) = video.get(codec) {
        return binding.preview_limit(config);
    }
    let Some(audio) = crate::audio::binding(codec) else {
        return Some(TrackCapabilityReason::NoPreviewDecoder {
            codec: codec.clone(),
        });
    };
    let Some(Encoded::AudioConfig { config, .. }) = config else {
        return Some(TrackCapabilityReason::InvalidDecoderConfig {
            code: "missing_audio_config".to_owned(),
        });
    };
    audio.preview_limit(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_constraints_keep_their_typed_report_attributes() {
        for (reason, expected) in [
            (
                avc_format(),
                serde_json::json!({"kind":"unsupported_avc_format"}),
            ),
            (
                aac_channels(15),
                serde_json::json!({"kind":"unsupported_aac_channels","configuration":15}),
            ),
            (
                opus_mapping(42),
                serde_json::json!({"kind":"unsupported_opus_mapping","family":42}),
            ),
            (
                hevc_base_layer(),
                serde_json::json!({"kind":"unsupported_hevc_base_layer"}),
            ),
            (
                hevc_format(),
                serde_json::json!({"kind":"unsupported_hevc_format"}),
            ),
        ] {
            let json = serde_json::to_value(&reason).unwrap();
            assert_eq!(json, expected);
            let restored: TrackCapabilityReason = serde_json::from_value(json).unwrap();
            assert_eq!(serde_json::to_value(restored).unwrap(), expected);
        }
    }

    #[test]
    fn stable_report_ids_are_independent_of_display_labels() {
        for (codec, id) in [
            (AVC, "H264"),
            (HEVC, "Hevc"),
            (AV1, "Av1"),
            (MPEG2_VIDEO, "Mpeg2Video"),
            (MPEG4_VISUAL, "Mpeg4Visual"),
            (MJPEG, "Mjpeg"),
            (PRORES, "ProRes"),
            (VP8, "Vp8"),
            (VP9, "Vp9"),
            (AAC, "Aac"),
            (OPUS, "Opus"),
        ] {
            let value = serde_json::to_value(&codec).unwrap();
            assert_eq!(value, id);
            let parsed: CodecKind = serde_json::from_value(value).unwrap();
            assert_eq!(parsed.id(), codec.id());
        }
        assert_eq!(AVC.short_name(), "H.264");
        let unknown = CodecKind::Unknown("H264".into());
        assert_eq!(
            serde_json::to_value(unknown).unwrap(),
            serde_json::json!({"Unknown":"H264"})
        );
    }
}
