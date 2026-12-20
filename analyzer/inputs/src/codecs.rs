//! Identities exported by the built-in track analyzers.
use analyzer_core::{CodecKind, Key, TrackCapabilityReason, model::PreviewLimit};
use codec_common::{audio::AudioConfig, video::VideoConfig};
use codec_h264::sps::chroma_format_idc::ChromaFormatIdc;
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
    codec: &CodecKind,
    config: Option<&Encoded>,
) -> Option<TrackCapabilityReason> {
    // vpcC validation admits only profile 0, 8-bit 4:2:0 for VP8.
    if codec.id() == Some(VP8_ID) {
        return None;
    }
    if matches!(codec.id(), Some(AVC_ID | HEVC_ID | VP9_ID | AV1_ID)) {
        // avc3/hev1 can supply parameter sets in-band. Check known restrictions
        // only when this sample has an effective sequence configuration.
        let Encoded::VideoConfig { config, .. } = config? else {
            return None;
        };
        return match config.as_ref() {
            VideoConfig::Av1(av1) => {
                let c = &av1.av1c;
                (c.seq_profile != codec_av1::seq::Av1Profile::Main
                    || c.mono_chrome
                    || !c.chroma_subsampling_x
                    || !c.chroma_subsampling_y
                    || c.bit_depth == codec_av1::seq::Av1BitDepth::Bit12)
                    .then(|| {
                        TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
                            Key::literal("unsupported_av1_format"),
                            "AV1 preview requires Main profile, 4:2:0 at 8 or 10 bits",
                        ))
                    })
            }
            VideoConfig::Vp9(vp9) => (!matches!(vp9.vpcc.profile.as_u8(), 0 | 2)).then(|| {
                TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
                    Key::literal("unsupported_vp9_format"),
                    "VP9 preview requires profile 0 or 2, 4:2:0 at 8, 10 or 12 bits",
                ))
            }),
            VideoConfig::H264(avc) => {
                let sps = avc.sps.as_ref()?;
                // OpenH264 accepts monochrome and 4:2:0, both progressive 8-bit.
                if !sps.frame_mbs_only()
                    || sps.get_bit_depth_luma_minus8().unwrap_or(0) != 0
                    || sps.get_bit_depth_chroma_minus8().unwrap_or(0) != 0
                    || matches!(
                        sps.get_chroma_format_idc(),
                        Some(ChromaFormatIdc::Chroma422 | ChromaFormatIdc::Chroma444)
                    )
                {
                    return Some(avc_format());
                }
                // OpenH264's ParseSps also checks the profile independently of
                // pixel format. Lossless x264 can signal profile 244 for 4:2:0.
                (!matches!(sps.profile_idc, 66 | 77 | 83 | 86 | 88 | 100))
                    .then(|| avc_profile(sps.profile_idc))
            }
            VideoConfig::Hevc(hevc) => {
                let sps = hevc.sps.as_ref()?;
                (!crate::model::supports_hevc_preview_format(
                    sps.chroma_format_idc.as_u8(),
                    sps.bit_depth_luma.get(),
                    sps.bit_depth_chroma.get(),
                ))
                .then(hevc_format)
            }
            _ => None,
        };
    }
    if !matches!(codec.id(), Some(AAC_ID | OPUS_ID)) {
        return Some(TrackCapabilityReason::NoPreviewDecoder {
            codec: codec.clone(),
        });
    }
    let Some(Encoded::AudioConfig { config, .. }) = config else {
        return Some(TrackCapabilityReason::InvalidDecoderConfig {
            code: "missing_audio_config".to_owned(),
        });
    };
    match config.as_ref() {
        AudioConfig::AAC(asc) => crate::model::aac_preview_limit(asc),
        AudioConfig::Mp3(_) | AudioConfig::Ac3(_) => {
            Some(TrackCapabilityReason::NoPreviewDecoder {
                codec: codec.clone(),
            })
        }
        AudioConfig::Opus(opus) => {
            let family = opus.channel_mapping.as_ref().map_or(0, |m| m.family());
            (!crate::model::supports_opus_preview(family)).then(|| opus_mapping(family))
        }
    }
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
