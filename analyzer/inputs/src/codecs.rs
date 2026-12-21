//! Identities exported by the built-in track analyzers.
use analyzer_core::{CodecKind, Key, TrackCapabilityReason, model::PreviewLimit};
use media_core::MediaFrame as Encoded;

pub const AVC_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("H264");
pub const AVC: CodecKind = CodecKind::known(AVC_ID, "H.264");
pub const HEVC_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Hevc");
pub const HEVC: CodecKind = CodecKind::known(HEVC_ID, "HEVC");
pub const AV1_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Av1");
pub const AV1: CodecKind = CodecKind::known(AV1_ID, "AV1");
pub const VP9_ID: analyzer_core::CodecId = analyzer_core::CodecId::literal("Vp9");
pub const VP9: CodecKind = CodecKind::known(VP9_ID, "VP9");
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

pub(crate) fn aac_profile() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_aac_profile"),
        "Preview requires AAC-LC",
    ))
}
pub(crate) fn aac_channels(configuration: u8) -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(
        PreviewLimit::new(
            Key::literal("unsupported_aac_channels"),
            format!("AAC preview requires mono or stereo (channelConfiguration {configuration})"),
        )
        .with_field(Key::literal("configuration"), configuration.into()),
    )
}
pub(crate) fn aac_frame_length() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_aac_frame_length"),
        "AAC preview requires 1024 samples per frame",
    ))
}
pub(crate) fn avc_format() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_avc_format"),
        "H.264 preview requires progressive 8-bit monochrome or 4:2:0",
    ))
}
pub(crate) fn avc_profile(profile_idc: u8) -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(
        PreviewLimit::new(
            Key::literal("unsupported_avc_profile"),
            format!("H.264 preview does not support profile_idc {profile_idc}"),
        )
        .with_field(Key::literal("profile_idc"), profile_idc.into()),
    )
}
pub(crate) fn hevc_format() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        Key::literal("unsupported_hevc_format"),
        "HEVC preview requires 4:2:0 with 8, 10 or 12 bits per component",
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
                avc_profile(244),
                serde_json::json!({"kind":"unsupported_avc_profile","profile_idc":244}),
            ),
            (
                aac_channels(6),
                serde_json::json!({"kind":"unsupported_aac_channels","configuration":6}),
            ),
            (
                opus_mapping(1),
                serde_json::json!({"kind":"unsupported_opus_mapping","family":1}),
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
