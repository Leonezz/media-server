//! MPEG-4 Systems code spaces shared by binary descriptors and RTP parameters.
//! The registration authority supplements the edition of ISO/IEC 14496-1
//! cited here. A registered code does not imply support in either parser.

use wire_codec::{InspectValues, RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};

// Each exact assignment defines both a public wire constant for protocol
// conversions and a lookup entry. Protocol-specific enums can keep their
// existing catch-all variants without duplicating code points.
macro_rules! mpeg4_codes {
    (
        $(#[$attr:meta])*
        $ty:ident, $name:literal, $table:literal,
        codes { $($code:literal, $symbol:ident, $status:ident, $label:literal, $summary:literal;)+ }
        ranges { $($lo:literal ..= $hi:literal, $kind:ident, $title:literal, $description:literal;)+ }
    ) => {
        $(#[$attr])*
        pub struct $ty;

        impl $ty {
            $(
                #[doc = $summary]
                pub const $symbol: u8 = $code;
            )+
        }

        impl InspectValues for $ty {
            const TABLE: &'static ValueTable = {
                static TABLE: ValueTable = ValueTable::new(
                    $name,
                    &[
                        crate::ISO_14496_1_2010.reference(RefRole::ValueTable, Some($table)),
                        crate::MP4RA_OBJECT_TYPES_20261120.reference(RefRole::ValueTable, None),
                    ],
                    &ValueTable::sorted([
                        $(ValueInfo {
                            key: ValueKey::Exact($ty::$symbol as u64),
                            status: ValueStatus::$status,
                            label: $label,
                            summary: Some($summary),
                            refs: &[],
                        },)+
                        $(ValueInfo {
                            key: ValueKey::Range($lo, $hi),
                            status: ValueStatus::$kind,
                            label: $title,
                            summary: Some($description),
                            refs: &[],
                        },)+
                    ]),
                );
                &TABLE
            };
        }
    };
}

mpeg4_codes! {
    /// Eight-bit objectTypeIndication. Audio object types inside an
    /// AudioSpecificConfig belong to a different code space.
    Mpeg4ObjectTypeIndication, "mpeg4.object_type_indication", "Table 5",
    codes {
        0x00, FORBIDDEN, Forbidden, "Forbidden", "Forbidden object type indication.";
        0x01, SYSTEMS, Assigned, "Systems", "MPEG-4 Systems, using BIFSConfig for scene descriptions.";
        0x02, BIFS_V2, Assigned, "BifsV2", "Scene description stream using BIFSv2Config.";
        0x03, INTERACTION, Assigned, "Interaction", "MPEG-4 interaction data.";
        0x04, EXTENDED_BIFS, Assigned, "ExtendedBifs", "Scene description stream using BIFSConfigEx.";
        0x05, AFX, Assigned, "Afx", "Scene description stream using AFXConfig.";
        0x06, FONT_DATA, Assigned, "FontData", "Downloadable font data.";
        0x07, SYNTHESIZED_TEXTURE, Assigned, "SynthesizedTexture", "Synthesized texture data.";
        0x08, STREAMING_TEXT, Assigned, "StreamingText", "MPEG-4 streaming text.";
        0x09, LASER, Assigned, "LASeR", "Lightweight Application Scene Representation.";
        0x0A, SAF, Assigned, "SAF", "Simple aggregation format.";
        0x20, MPEG4_VISUAL, Assigned, "Mpeg4Visual", "MPEG-4 Visual under ISO/IEC 14496-2.";
        0x21, AVC, Assigned, "Avc", "Advanced Video Coding under ITU-T H.264.";
        0x22, AVC_PARAMETER_SETS, Assigned, "AvcParameterSets", "Parameter sets for an AVC stream.";
        0x23, HEVC, Assigned, "Hevc", "High Efficiency Video Coding under ITU-T H.265.";
        0x40, MPEG4_AUDIO, Assigned, "Mpeg4Audio", "MPEG-4 Audio. DecoderSpecificInfo identifies the audio object type.";
        0x60, MPEG2_VIDEO_SIMPLE, Assigned, "Mpeg2VideoSimple", "MPEG-2 video, Simple Profile.";
        0x61, MPEG2_VIDEO_MAIN, Assigned, "Mpeg2VideoMain", "MPEG-2 video, Main Profile.";
        0x62, MPEG2_VIDEO_SNR, Assigned, "Mpeg2VideoSnr", "MPEG-2 video, SNR Scalable Profile.";
        0x63, MPEG2_VIDEO_SPATIAL, Assigned, "Mpeg2VideoSpatial", "MPEG-2 video, Spatially Scalable Profile.";
        0x64, MPEG2_VIDEO_HIGH, Assigned, "Mpeg2VideoHigh", "MPEG-2 video, High Profile.";
        0x65, MPEG2_VIDEO_422, Assigned, "Mpeg2Video422", "MPEG-2 video, 4:2:2 Profile.";
        0x66, MPEG2_AUDIO_AAC_MAIN, Assigned, "Mpeg2AudioAacMain", "MPEG-2 AAC, Main Profile.";
        0x67, MPEG2_AUDIO_AAC_LC, Assigned, "Mpeg2AudioAacLc", "MPEG-2 AAC, Low Complexity Profile.";
        0x68, MPEG2_AUDIO_AAC_SSR, Assigned, "Mpeg2AudioAacSsr", "MPEG-2 AAC, Scalable Sampling Rate Profile.";
        0x69, MPEG2_AUDIO, Assigned, "Mpeg2Audio", "ISO/IEC 13818-3 audio. The frame header identifies the layer.";
        0x6A, MPEG1_VIDEO, Assigned, "Mpeg1Video", "MPEG-1 video under ISO/IEC 11172-2.";
        0x6B, MPEG1_AUDIO, Assigned, "Mpeg1Audio", "ISO/IEC 11172-3 audio. The frame header identifies the layer.";
        0x6C, JPEG, Assigned, "Jpeg", "A sequence of complete JPEG images.";
        0x6D, PNG, Assigned, "Png", "One complete PNG image in a visual stream.";
        0x6E, JPEG_2000, Assigned, "Jpeg2000", "JPEG 2000 image coding.";
        0xA0, EVRC, Assigned, "Evrc", "Enhanced variable rate speech coding.";
        0xA1, SMV, Assigned, "Smv", "Selectable mode voice coding.";
        0xA2, CMF, Assigned, "Cmf", "3GPP2 Compact Multimedia Format.";
        0xA3, VC1, Assigned, "Vc1", "SMPTE VC-1 video.";
        0xA4, DIRAC, Assigned, "Dirac", "Dirac video coding.";
        0xA5, WITHDRAWN_AC3, Deprecated, "WithdrawnAc3", "The AC-3 assignment has been withdrawn.";
        0xA6, WITHDRAWN_EAC3, Deprecated, "WithdrawnEac3", "The Enhanced AC-3 assignment has been withdrawn.";
        0xA7, DRA, Assigned, "Dra", "DRA audio coding.";
        0xA8, G719, Assigned, "G719", "ITU-T G.719 audio coding.";
        0xA9, DTS_CORE, Assigned, "DtsCore", "DTS-HD core substream.";
        0xAA, DTS_CORE_EXTENSION, Assigned, "DtsCoreExtension", "DTS-HD core and extension substreams.";
        0xAB, DTS_XLL, Assigned, "DtsXll", "DTS-HD extension carrying XLL alone.";
        0xAC, DTS_LBR, Assigned, "DtsLbr", "DTS-HD extension carrying LBR alone.";
        0xAD, OPUS, Assigned, "Opus", "Opus audio coding.";
        0xAE, WITHDRAWN_AC4, Deprecated, "WithdrawnAc4", "The AC-4 assignment has been withdrawn.";
        0xAF, AURO_CX, Assigned, "AuroCx", "Auro-Cx three-dimensional audio.";
        0xB0, REAL_VIDEO_11, Assigned, "RealVideo11", "RealVideo version 11.";
        0xB1, VP9, Assigned, "Vp9", "VP9 video coding.";
        0xB2, DTS_UHD_2, Assigned, "DtsUhd2", "DTS-UHD Profile 2.";
        0xB3, DTS_UHD_3_PLUS, Assigned, "DtsUhd3Plus", "DTS-UHD Profile 3 or higher.";
        0xE1, VOICE_13K, Assigned, "Voice13K", "3GPP2 13K speech coding.";
        0xFF, UNSPECIFIED, Unspecified, "Unspecified", "No object type is given. Systems streams of types 1–3 and 6–9 default to 0x01.";
    }
    ranges {
        0x0B..=0x1F, Reserved, "Reserved", "Reserved for ISO assignment.";
        0x24..=0x3F, Reserved, "Reserved", "Reserved for ISO assignment.";
        0x41..=0x5F, Reserved, "Reserved", "Reserved for ISO assignment.";
        0x6F..=0x9F, Reserved, "Reserved", "Reserved for ISO assignment.";
        0xB4..=0xBF, Unassigned, "Unassigned", "Registration authority space with no assignment in this registry edition.";
        0xC0..=0xE0, Private, "Private", "User-defined object type.";
        0xE2..=0xFE, Private, "Private", "User-defined object type.";
    }
}

mpeg4_codes! {
    /// Six-bit streamType from the MPEG-4 Systems decoder configuration.
    Mpeg4StreamType, "mpeg4.stream_type", "Table 6",
    codes {
        0x00, FORBIDDEN, Forbidden, "Forbidden", "Forbidden stream type.";
        0x01, OBJECT_DESCRIPTOR_STREAM, Assigned, "ObjectDescriptorStream", "Object descriptions and their updates.";
        0x02, CLOCK_REFERENCE_STREAM, Assigned, "ClockReferenceStream", "Object clock references for synchronization.";
        0x03, SCENE_DESCRIPTION_STREAM, Assigned, "SceneDescriptionStream", "Scene description and updates.";
        0x04, VISUAL_STREAM, Assigned, "VisualStream", "Visual elementary stream.";
        0x05, AUDIO_STREAM, Assigned, "AudioStream", "Audio elementary stream.";
        0x06, MPEG7_STREAM, Assigned, "MPEG7Stream", "MPEG-7 multimedia descriptions.";
        0x07, IPMP_STREAM, Assigned, "IPMPStream", "Intellectual property management and protection data.";
        0x08, OBJECT_CONTENT_INFO_STREAM, Assigned, "ObjectContentInfoStream", "Information about the content of a media object.";
        0x09, MPEGJ_STREAM, Assigned, "MPEGJStream", "MPEG-J application data.";
        0x0A, INTERACTION_STREAM, Assigned, "InteractionStream", "Interaction events and commands.";
        0x0B, IPMP_TOOL_STREAM, Assigned, "IPMPToolStream", "Data for an IPMP tool.";
        0x0C, FONT_DATA_STREAM, Assigned, "FontDataStream", "Font data for rendering.";
        0x0D, STREAMING_TEXT, Assigned, "StreamingText", "Streaming text presentation.";
    }
    ranges {
        0x0E..=0x1F, Reserved, "Reserved", "Reserved for ISO stream types.";
        0x20..=0x3F, Private, "Private", "User-defined stream type.";
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignments_preserve_registry_updates_and_wire_boundaries() {
        let objects = Mpeg4ObjectTypeIndication::TABLE;
        let streams = Mpeg4StreamType::TABLE;
        for (table, clause, size) in [(objects, "Table 5", 256), (streams, "Table 6", 64)] {
            assert_eq!(
                table.refs,
                [
                    crate::ISO_14496_1_2010.reference(RefRole::ValueTable, Some(clause)),
                    crate::MP4RA_OBJECT_TYPES_20261120.reference(RefRole::ValueTable, None),
                ]
            );
            for code in 0..size {
                assert!(table.lookup(code).is_some(), "{} {code}", table.name);
            }
            assert!(table.lookup(size).is_none());
            assert_eq!(table.lookup(0).unwrap().status, ValueStatus::Forbidden);
        }
        assert_eq!(objects.lookup(0x23).unwrap().label, "Hevc");
        assert_eq!(objects.lookup(0x40).unwrap().label, "Mpeg4Audio");
        assert_eq!(objects.lookup(0x6b).unwrap().label, "Mpeg1Audio");
        assert_eq!(objects.lookup(0x6d).unwrap().label, "Png");
        assert_eq!(objects.lookup(0xad).unwrap().label, "Opus");
        assert_eq!(objects.lookup(0xe1).unwrap().label, "Voice13K");
        for (code, status) in [
            (0x24, ValueStatus::Reserved),
            (0xa5, ValueStatus::Deprecated),
            (0xa6, ValueStatus::Deprecated),
            (0xae, ValueStatus::Deprecated),
            (0xb3, ValueStatus::Assigned),
            (0xb4, ValueStatus::Unassigned),
            (0xbf, ValueStatus::Unassigned),
            (0xc0, ValueStatus::Private),
            (0xe0, ValueStatus::Private),
            (0xe2, ValueStatus::Private),
            (0xfe, ValueStatus::Private),
            (0xff, ValueStatus::Unspecified),
        ] {
            assert_eq!(objects.lookup(code).unwrap().status, status, "{code:#x}");
        }
        assert_eq!(streams.lookup(0x05).unwrap().label, "AudioStream");
        assert_eq!(streams.lookup(0x0d).unwrap().label, "StreamingText");
        assert_eq!(streams.lookup(0x0e).unwrap().status, ValueStatus::Reserved);
        assert_eq!(streams.lookup(0x1f).unwrap().status, ValueStatus::Reserved);
        assert_eq!(streams.lookup(0x20).unwrap().status, ValueStatus::Private);
        assert_eq!(streams.lookup(0x3f).unwrap().status, ValueStatus::Private);
    }
}
