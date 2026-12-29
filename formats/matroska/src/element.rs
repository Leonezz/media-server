use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, InspectValues, RefRole, StructSchema, ValueInfo, ValueKey, ValueStatus,
    ValueTable, WireDecode, WireInspect, WireSchema,
};

use crate::{MatroskaError, Result, vint};

pub(crate) const SEGMENT: u32 = 0x18538067;
pub(crate) const CLUSTER: u32 = 0x1f43b675;

// Look up the complete VINT including its marker. The shared VINT data
// field alone is insufficient. Use the decoder's constants for recognized
// elements and keep remaining assignments independent of parsing support.
macro_rules! element_ids {
    ($($code:expr => $label:literal, $status:ident, $spec:ident, $clause:literal;)+) => {
        struct ElementId;

        impl InspectValues for ElementId {
            const TABLE: &'static ValueTable = {
                static TABLE: ValueTable = ValueTable::new(
                    "matroska.element_id",
                    &[
                        media_standards::RFC8794.reference(RefRole::ValueTable, Some("Table 15")),
                        media_standards::RFC9559.reference(RefRole::ValueTable, Some("Table 53")),
                    ],
                    &[$(ValueInfo {
                        key: ValueKey::Exact($code as u64),
                        label: $label,
                        summary: Some(concat!($label, " element, ", stringify!($spec), " ", $clause, ".")),
                        status: ValueStatus::$status,
                        refs: &[media_standards::$spec.reference(RefRole::Semantics, Some($clause))],
                    }),+],
                );
                &TABLE
            };
        }
    };
}

// Reclaimed IDs describe historical elements in RFC 9559 Appendix A.
// Unlisted identifiers and invalid VINT encodings have no implied assignment.
element_ids! {
    0x80 => "ChapterDisplay", Assigned, RFC9559, "5.1.7.1.4.9";
    crate::track::TRACK_TYPE => "TrackType", Assigned, RFC9559, "5.1.4.1.3";
    0x85 => "ChapString", Assigned, RFC9559, "5.1.7.1.4.10";
    crate::track::CODEC_ID => "CodecID", Assigned, RFC9559, "5.1.4.1.21";
    0x88 => "FlagDefault", Assigned, RFC9559, "5.1.4.1.5";
    0x8e => "Slices", Deprecated, RFC9559, "A.5";
    0x91 => "ChapterTimeStart", Assigned, RFC9559, "5.1.7.1.4.3";
    0x92 => "ChapterTimeEnd", Assigned, RFC9559, "5.1.7.1.4.4";
    0x96 => "CueRefTime", Assigned, RFC9559, "5.1.5.1.2.8";
    0x97 => "CueRefCluster", Deprecated, RFC9559, "A.37";
    0x98 => "ChapterFlagHidden", Assigned, RFC9559, "5.1.7.1.4.5";
    0x9a => "FlagInterlaced", Assigned, RFC9559, "5.1.4.1.28.1";
    crate::record::BLOCK_DURATION => "BlockDuration", Assigned, RFC9559, "5.1.3.5.3";
    crate::track::FLAG_LACING => "FlagLacing", Assigned, RFC9559, "5.1.4.1.12";
    0x9d => "FieldOrder", Assigned, RFC9559, "5.1.4.1.28.2";
    crate::track::CHANNELS => "Channels", Assigned, RFC9559, "5.1.4.1.29.3";
    crate::record::BLOCK_GROUP => "BlockGroup", Assigned, RFC9559, "5.1.3.5";
    crate::record::GROUP_BLOCK => "Block", Assigned, RFC9559, "5.1.3.5.1";
    0xa2 => "BlockVirtual", Deprecated, RFC9559, "A.3";
    crate::record::SIMPLE_BLOCK => "SimpleBlock", Assigned, RFC9559, "5.1.3.4";
    crate::record::CODEC_STATE => "CodecState", Assigned, RFC9559, "5.1.3.5.6";
    crate::wrappers::ADDITIONAL => "BlockAdditional", Assigned, RFC9559, "5.1.3.5.2.2";
    crate::wrappers::BLOCK_MORE => "BlockMore", Assigned, RFC9559, "5.1.3.5.2.1";
    0xa7 => "Position", Assigned, RFC9559, "5.1.3.2";
    0xaa => "CodecDecodeAll", Deprecated, RFC9559, "A.22";
    0xab => "PrevSize", Assigned, RFC9559, "5.1.3.3";
    crate::record::TRACK => "TrackEntry", Assigned, RFC9559, "5.1.4.1";
    0xaf => "EncryptedBlock", Deprecated, RFC9559, "A.15";
    crate::track::PIXEL_WIDTH => "PixelWidth", Assigned, RFC9559, "5.1.4.1.28.6";
    0xb2 => "CueDuration", Assigned, RFC9559, "5.1.5.1.2.4";
    0xb3 => "CueTime", Assigned, RFC9559, "5.1.5.1.1";
    crate::track::SAMPLING_FREQUENCY => "SamplingFrequency", Assigned, RFC9559, "5.1.4.1.29.1";
    0xb6 => "ChapterAtom", Assigned, RFC9559, "5.1.7.1.4";
    0xb7 => "CueTrackPositions", Assigned, RFC9559, "5.1.5.1.2";
    0xb9 => "FlagEnabled", Assigned, RFC9559, "5.1.4.1.4";
    crate::track::PIXEL_HEIGHT => "PixelHeight", Assigned, RFC9559, "5.1.4.1.28.7";
    0xbb => "CuePoint", Assigned, RFC9559, "5.1.5.1";
    crate::fields::CRC32_ID => "CRC-32", Assigned, RFC8794, "11.3.1";
    0xc0 => "TrickTrackUID", Deprecated, RFC9559, "A.28";
    0xc1 => "TrickTrackSegmentUID", Deprecated, RFC9559, "A.29";
    0xc4 => "TrickMasterTrackSegmentUID", Deprecated, RFC9559, "A.32";
    0xc6 => "TrickTrackFlag", Deprecated, RFC9559, "A.30";
    0xc7 => "TrickMasterTrackUID", Deprecated, RFC9559, "A.31";
    0xc8 => "ReferenceFrame", Deprecated, RFC9559, "A.12";
    0xc9 => "ReferenceOffset", Deprecated, RFC9559, "A.13";
    0xca => "ReferenceTimestamp", Deprecated, RFC9559, "A.14";
    0xcb => "BlockAdditionID", Deprecated, RFC9559, "A.9";
    0xcc => "LaceNumber", Deprecated, RFC9559, "A.7";
    0xcd => "FrameNumber", Deprecated, RFC9559, "A.8";
    0xce => "Delay", Deprecated, RFC9559, "A.10";
    0xcf => "SliceDuration", Deprecated, RFC9559, "A.11";
    crate::track::TRACK_NUMBER => "TrackNumber", Assigned, RFC9559, "5.1.4.1.1";
    0xdb => "CueReference", Assigned, RFC9559, "5.1.5.1.2.7";
    crate::track::VIDEO => "Video", Assigned, RFC9559, "5.1.4.1.28";
    crate::track::AUDIO => "Audio", Assigned, RFC9559, "5.1.4.1.29";
    0xe2 => "TrackOperation", Assigned, RFC9559, "5.1.4.1.30";
    0xe3 => "TrackCombinePlanes", Assigned, RFC9559, "5.1.4.1.30.1";
    0xe4 => "TrackPlane", Assigned, RFC9559, "5.1.4.1.30.2";
    0xe5 => "TrackPlaneUID", Assigned, RFC9559, "5.1.4.1.30.3";
    0xe6 => "TrackPlaneType", Assigned, RFC9559, "5.1.4.1.30.4";
    crate::record::TIMESTAMP => "Timestamp", Assigned, RFC9559, "5.1.3.1";
    0xe8 => "TimeSlice", Deprecated, RFC9559, "A.6";
    0xe9 => "TrackJoinBlocks", Assigned, RFC9559, "5.1.4.1.30.5";
    0xea => "CueCodecState", Assigned, RFC9559, "5.1.5.1.2.6";
    0xeb => "CueRefCodecState", Deprecated, RFC9559, "A.39";
    crate::fields::VOID_ID => "Void", Assigned, RFC8794, "11.3.2";
    0xed => "TrackJoinUID", Assigned, RFC9559, "5.1.4.1.30.6";
    crate::wrappers::ADD_ID => "BlockAddID", Assigned, RFC9559, "5.1.3.5.2.3";
    0xf0 => "CueRelativePosition", Assigned, RFC9559, "5.1.5.1.2.3";
    0xf1 => "CueClusterPosition", Assigned, RFC9559, "5.1.5.1.2.2";
    0xf7 => "CueTrack", Assigned, RFC9559, "5.1.5.1.2.1";
    0xfa => "ReferencePriority", Assigned, RFC9559, "5.1.3.5.4";
    crate::record::REFERENCE_BLOCK => "ReferenceBlock", Assigned, RFC9559, "5.1.3.5.5";
    0xfd => "ReferenceVirtual", Deprecated, RFC9559, "A.4";
    0xff => "Reserved", Reserved, RFC9559, "27.1";
    0x41a4 => "BlockAddIDName", Assigned, RFC9559, "5.1.4.1.17.2";
    0x41e4 => "BlockAdditionMapping", Assigned, RFC9559, "5.1.4.1.17";
    0x41e7 => "BlockAddIDType", Assigned, RFC9559, "5.1.4.1.17.3";
    0x41ed => "BlockAddIDExtraData", Assigned, RFC9559, "5.1.4.1.17.4";
    0x41f0 => "BlockAddIDValue", Assigned, RFC9559, "5.1.4.1.17.1";
    crate::wrappers::COMP_ALGO => "ContentCompAlgo", Assigned, RFC9559, "5.1.4.1.31.6";
    crate::wrappers::COMP_SETTINGS => "ContentCompSettings", Assigned, RFC9559, "5.1.4.1.31.7";
    0x4281 => "DocTypeExtension", Assigned, RFC8794, "11.2.9";
    crate::document::DOC_TYPE => "DocType", Assigned, RFC8794, "11.2.6";
    0x4283 => "DocTypeExtensionName", Assigned, RFC8794, "11.2.10";
    0x4284 => "DocTypeExtensionVersion", Assigned, RFC8794, "11.2.11";
    crate::document::DOC_TYPE_READ_VERSION => "DocTypeReadVersion", Assigned, RFC8794, "11.2.8";
    crate::document::EBML_VERSION => "EBMLVersion", Assigned, RFC8794, "11.2.2";
    crate::document::DOC_TYPE_VERSION => "DocTypeVersion", Assigned, RFC8794, "11.2.7";
    crate::document::MAX_ID_LENGTH => "EBMLMaxIDLength", Assigned, RFC8794, "11.2.4";
    crate::document::MAX_SIZE_LENGTH => "EBMLMaxSizeLength", Assigned, RFC8794, "11.2.5";
    crate::document::EBML_READ_VERSION => "EBMLReadVersion", Assigned, RFC8794, "11.2.3";
    0x437c => "ChapLanguage", Assigned, RFC9559, "5.1.7.1.4.11";
    0x437d => "ChapLanguageBCP47", Assigned, RFC9559, "5.1.7.1.4.12";
    0x437e => "ChapCountry", Assigned, RFC9559, "5.1.7.1.4.13";
    0x4444 => "SegmentFamily", Assigned, RFC9559, "5.1.2.7";
    crate::document::DATE_UTC => "DateUTC", Assigned, RFC9559, "5.1.2.11";
    0x447a => "TagLanguage", Assigned, RFC9559, "5.1.8.1.2.2";
    0x447b => "TagLanguageBCP47", Assigned, RFC9559, "5.1.8.1.2.3";
    0x4484 => "TagDefault", Assigned, RFC9559, "5.1.8.1.2.4";
    0x4485 => "TagBinary", Assigned, RFC9559, "5.1.8.1.2.6";
    0x4487 => "TagString", Assigned, RFC9559, "5.1.8.1.2.5";
    crate::document::DURATION => "Duration", Assigned, RFC9559, "5.1.2.10";
    0x44b4 => "TagDefaultBogus", Deprecated, RFC9559, "A.43";
    0x450d => "ChapProcessPrivate", Assigned, RFC9559, "5.1.7.1.4.16";
    0x45a3 => "TagName", Assigned, RFC9559, "5.1.8.1.2.1";
    0x45b9 => "EditionEntry", Assigned, RFC9559, "5.1.7.1";
    0x45bc => "EditionUID", Assigned, RFC9559, "5.1.7.1.1";
    0x45db => "EditionFlagDefault", Assigned, RFC9559, "5.1.7.1.2";
    0x45dd => "EditionFlagOrdered", Assigned, RFC9559, "5.1.7.1.3";
    0x465c => "FileData", Assigned, RFC9559, "5.1.6.1.4";
    0x4660 => "FileMediaType", Assigned, RFC9559, "5.1.6.1.3";
    0x4661 => "FileUsedStartTime", Deprecated, RFC9559, "A.41";
    0x4662 => "FileUsedEndTime", Deprecated, RFC9559, "A.42";
    0x466e => "FileName", Assigned, RFC9559, "5.1.6.1.2";
    0x4675 => "FileReferral", Deprecated, RFC9559, "A.40";
    0x467e => "FileDescription", Assigned, RFC9559, "5.1.6.1.1";
    0x46ae => "FileUID", Assigned, RFC9559, "5.1.6.1.5";
    crate::wrappers::ENC_ALGO => "ContentEncAlgo", Assigned, RFC9559, "5.1.4.1.31.9";
    crate::wrappers::ENC_KEY_ID => "ContentEncKeyID", Assigned, RFC9559, "5.1.4.1.31.10";
    0x47e3 => "ContentSignature", Deprecated, RFC9559, "A.33";
    0x47e4 => "ContentSigKeyID", Deprecated, RFC9559, "A.34";
    0x47e5 => "ContentSigAlgo", Deprecated, RFC9559, "A.35";
    0x47e6 => "ContentSigHashAlgo", Deprecated, RFC9559, "A.36";
    crate::wrappers::AES_SETTINGS => "ContentEncAESSettings", Assigned, RFC9559, "5.1.4.1.31.11";
    crate::wrappers::CIPHER_MODE => "AESSettingsCipherMode", Assigned, RFC9559, "5.1.4.1.31.12";
    crate::document::MUXING_APP => "MuxingApp", Assigned, RFC9559, "5.1.2.13";
    0x4dbb => "Seek", Assigned, RFC9559, "5.1.1.1";
    crate::wrappers::ORDER => "ContentEncodingOrder", Assigned, RFC9559, "5.1.4.1.31.2";
    crate::wrappers::SCOPE => "ContentEncodingScope", Assigned, RFC9559, "5.1.4.1.31.3";
    crate::wrappers::KIND => "ContentEncodingType", Assigned, RFC9559, "5.1.4.1.31.4";
    crate::wrappers::COMPRESSION => "ContentCompression", Assigned, RFC9559, "5.1.4.1.31.5";
    crate::wrappers::ENCRYPTION => "ContentEncryption", Assigned, RFC9559, "5.1.4.1.31.8";
    0x535f => "CueRefNumber", Deprecated, RFC9559, "A.38";
    crate::track::NAME => "Name", Assigned, RFC9559, "5.1.4.1.18";
    0x5378 => "CueBlockNumber", Assigned, RFC9559, "5.1.5.1.2.5";
    0x537f => "TrackOffset", Deprecated, RFC9559, "A.18";
    0x53ab => "SeekID", Assigned, RFC9559, "5.1.1.1.1";
    0x53ac => "SeekPosition", Assigned, RFC9559, "5.1.1.1.2";
    0x53b8 => "StereoMode", Assigned, RFC9559, "5.1.4.1.28.3";
    0x53b9 => "OldStereoMode", Assigned, RFC9559, "5.1.4.1.28.5";
    crate::track::ALPHA_MODE => "AlphaMode", Assigned, RFC9559, "5.1.4.1.28.4";
    0x54aa => "PixelCropBottom", Assigned, RFC9559, "5.1.4.1.28.8";
    0x54b0 => "DisplayWidth", Assigned, RFC9559, "5.1.4.1.28.12";
    0x54b2 => "DisplayUnit", Assigned, RFC9559, "5.1.4.1.28.14";
    0x54b3 => "AspectRatioType", Deprecated, RFC9559, "A.24";
    0x54ba => "DisplayHeight", Assigned, RFC9559, "5.1.4.1.28.13";
    0x54bb => "PixelCropTop", Assigned, RFC9559, "5.1.4.1.28.9";
    0x54cc => "PixelCropLeft", Assigned, RFC9559, "5.1.4.1.28.10";
    0x54dd => "PixelCropRight", Assigned, RFC9559, "5.1.4.1.28.11";
    0x55aa => "FlagForced", Assigned, RFC9559, "5.1.4.1.6";
    0x55ab => "FlagHearingImpaired", Assigned, RFC9559, "5.1.4.1.7";
    0x55ac => "FlagVisualImpaired", Assigned, RFC9559, "5.1.4.1.8";
    0x55ad => "FlagTextDescriptions", Assigned, RFC9559, "5.1.4.1.9";
    0x55ae => "FlagOriginal", Assigned, RFC9559, "5.1.4.1.10";
    0x55af => "FlagCommentary", Assigned, RFC9559, "5.1.4.1.11";
    crate::track::COLOUR => "Colour", Assigned, RFC9559, "5.1.4.1.28.16";
    crate::track::MATRIX_COEFFICIENTS => "MatrixCoefficients", Assigned, RFC9559, "5.1.4.1.28.17";
    crate::track::BITS_PER_CHANNEL => "BitsPerChannel", Assigned, RFC9559, "5.1.4.1.28.18";
    0x55b3 => "ChromaSubsamplingHorz", Assigned, RFC9559, "5.1.4.1.28.19";
    0x55b4 => "ChromaSubsamplingVert", Assigned, RFC9559, "5.1.4.1.28.20";
    0x55b5 => "CbSubsamplingHorz", Assigned, RFC9559, "5.1.4.1.28.21";
    0x55b6 => "CbSubsamplingVert", Assigned, RFC9559, "5.1.4.1.28.22";
    0x55b7 => "ChromaSitingHorz", Assigned, RFC9559, "5.1.4.1.28.23";
    0x55b8 => "ChromaSitingVert", Assigned, RFC9559, "5.1.4.1.28.24";
    crate::track::RANGE => "Range", Assigned, RFC9559, "5.1.4.1.28.25";
    crate::track::TRANSFER_CHARACTERISTICS => "TransferCharacteristics", Assigned, RFC9559, "5.1.4.1.28.26";
    crate::track::PRIMARIES => "Primaries", Assigned, RFC9559, "5.1.4.1.28.27";
    0x55bc => "MaxCLL", Assigned, RFC9559, "5.1.4.1.28.28";
    0x55bd => "MaxFALL", Assigned, RFC9559, "5.1.4.1.28.29";
    0x55d0 => "MasteringMetadata", Assigned, RFC9559, "5.1.4.1.28.30";
    0x55d1 => "PrimaryRChromaticityX", Assigned, RFC9559, "5.1.4.1.28.31";
    0x55d2 => "PrimaryRChromaticityY", Assigned, RFC9559, "5.1.4.1.28.32";
    0x55d3 => "PrimaryGChromaticityX", Assigned, RFC9559, "5.1.4.1.28.33";
    0x55d4 => "PrimaryGChromaticityY", Assigned, RFC9559, "5.1.4.1.28.34";
    0x55d5 => "PrimaryBChromaticityX", Assigned, RFC9559, "5.1.4.1.28.35";
    0x55d6 => "PrimaryBChromaticityY", Assigned, RFC9559, "5.1.4.1.28.36";
    0x55d7 => "WhitePointChromaticityX", Assigned, RFC9559, "5.1.4.1.28.37";
    0x55d8 => "WhitePointChromaticityY", Assigned, RFC9559, "5.1.4.1.28.38";
    0x55d9 => "LuminanceMax", Assigned, RFC9559, "5.1.4.1.28.39";
    0x55da => "LuminanceMin", Assigned, RFC9559, "5.1.4.1.28.40";
    0x55ee => "MaxBlockAdditionID", Assigned, RFC9559, "5.1.4.1.16";
    0x5654 => "ChapterStringUID", Assigned, RFC9559, "5.1.7.1.4.2";
    crate::track::CODEC_DELAY => "CodecDelay", Assigned, RFC9559, "5.1.4.1.25";
    crate::track::SEEK_PRE_ROLL => "SeekPreRoll", Assigned, RFC9559, "5.1.4.1.26";
    crate::document::WRITING_APP => "WritingApp", Assigned, RFC9559, "5.1.2.14";
    0x5854 => "SilentTracks", Deprecated, RFC9559, "A.1";
    0x58d7 => "SilentTrackNumber", Deprecated, RFC9559, "A.2";
    0x61a7 => "AttachedFile", Assigned, RFC9559, "5.1.6.1";
    crate::wrappers::ENCODING => "ContentEncoding", Assigned, RFC9559, "5.1.4.1.31.1";
    crate::track::BIT_DEPTH => "BitDepth", Assigned, RFC9559, "5.1.4.1.29.4";
    crate::track::CODEC_PRIVATE => "CodecPrivate", Assigned, RFC9559, "5.1.4.1.22";
    0x63c0 => "Targets", Assigned, RFC9559, "5.1.8.1.1";
    0x63c3 => "ChapterPhysicalEquiv", Assigned, RFC9559, "5.1.7.1.4.8";
    0x63c4 => "TagChapterUID", Assigned, RFC9559, "5.1.8.1.1.5";
    0x63c5 => "TagTrackUID", Assigned, RFC9559, "5.1.8.1.1.3";
    0x63c6 => "TagAttachmentUID", Assigned, RFC9559, "5.1.8.1.1.6";
    0x63c9 => "TagEditionUID", Assigned, RFC9559, "5.1.8.1.1.4";
    0x63ca => "TargetType", Assigned, RFC9559, "5.1.8.1.1.2";
    0x6624 => "TrackTranslate", Assigned, RFC9559, "5.1.4.1.27";
    0x66a5 => "TrackTranslateTrackID", Assigned, RFC9559, "5.1.4.1.27.1";
    0x66bf => "TrackTranslateCodec", Assigned, RFC9559, "5.1.4.1.27.2";
    0x66fc => "TrackTranslateEditionUID", Assigned, RFC9559, "5.1.4.1.27.3";
    0x67c8 => "SimpleTag", Assigned, RFC9559, "5.1.8.1.2";
    0x68ca => "TargetTypeValue", Assigned, RFC9559, "5.1.8.1.1.1";
    0x6911 => "ChapProcessCommand", Assigned, RFC9559, "5.1.7.1.4.17";
    0x6922 => "ChapProcessTime", Assigned, RFC9559, "5.1.7.1.4.18";
    0x6924 => "ChapterTranslate", Assigned, RFC9559, "5.1.2.8";
    0x6933 => "ChapProcessData", Assigned, RFC9559, "5.1.7.1.4.19";
    0x6944 => "ChapProcess", Assigned, RFC9559, "5.1.7.1.4.14";
    0x6955 => "ChapProcessCodecID", Assigned, RFC9559, "5.1.7.1.4.15";
    0x69a5 => "ChapterTranslateID", Assigned, RFC9559, "5.1.2.8.1";
    0x69bf => "ChapterTranslateCodec", Assigned, RFC9559, "5.1.2.8.2";
    0x69fc => "ChapterTranslateEditionUID", Assigned, RFC9559, "5.1.2.8.3";
    crate::track::CONTENT_ENCODINGS => "ContentEncodings", Assigned, RFC9559, "5.1.4.1.31";
    0x6de7 => "MinCache", Deprecated, RFC9559, "A.16";
    0x6df8 => "MaxCache", Deprecated, RFC9559, "A.17";
    0x6e67 => "ChapterSegmentUUID", Assigned, RFC9559, "5.1.7.1.4.6";
    0x6ebc => "ChapterSegmentEditionUID", Assigned, RFC9559, "5.1.7.1.4.7";
    0x6fab => "TrackOverlay", Deprecated, RFC9559, "A.23";
    0x7373 => "Tag", Assigned, RFC9559, "5.1.8.1";
    0x7384 => "SegmentFilename", Assigned, RFC9559, "5.1.2.2";
    crate::document::SEGMENT_UUID => "SegmentUUID", Assigned, RFC9559, "5.1.2.1";
    0x73c4 => "ChapterUID", Assigned, RFC9559, "5.1.7.1.4.1";
    crate::track::TRACK_UID => "TrackUID", Assigned, RFC9559, "5.1.4.1.2";
    0x7446 => "AttachmentLink", Assigned, RFC9559, "5.1.4.1.24";
    crate::record::BLOCK_ADDITIONS => "BlockAdditions", Assigned, RFC9559, "5.1.3.5.2";
    crate::record::DISCARD_PADDING => "DiscardPadding", Assigned, RFC9559, "5.1.3.5.7";
    0x7670 => "Projection", Assigned, RFC9559, "5.1.4.1.28.41";
    0x7671 => "ProjectionType", Assigned, RFC9559, "5.1.4.1.28.42";
    0x7672 => "ProjectionPrivate", Assigned, RFC9559, "5.1.4.1.28.43";
    0x7673 => "ProjectionPoseYaw", Assigned, RFC9559, "5.1.4.1.28.44";
    0x7674 => "ProjectionPosePitch", Assigned, RFC9559, "5.1.4.1.28.45";
    0x7675 => "ProjectionPoseRoll", Assigned, RFC9559, "5.1.4.1.28.46";
    crate::track::OUTPUT_SAMPLING_FREQUENCY => "OutputSamplingFrequency", Assigned, RFC9559, "5.1.4.1.29.2";
    crate::document::TITLE => "Title", Assigned, RFC9559, "5.1.2.12";
    0x7d7b => "ChannelPositions", Deprecated, RFC9559, "A.27";
    0x7fff => "Reserved", Reserved, RFC9559, "27.1";
    crate::track::LANGUAGE => "Language", Assigned, RFC9559, "5.1.4.1.19";
    crate::track::LANGUAGE_BCP47 => "LanguageBCP47", Assigned, RFC9559, "5.1.4.1.20";
    crate::track::TRACK_TIMESTAMP_SCALE => "TrackTimestampScale", Assigned, RFC9559, "5.1.4.1.15";
    0x234e7a => "DefaultDecodedFieldDuration", Assigned, RFC9559, "5.1.4.1.14";
    0x2383e3 => "FrameRate", Deprecated, RFC9559, "A.26";
    crate::track::DEFAULT_DURATION => "DefaultDuration", Assigned, RFC9559, "5.1.4.1.13";
    0x258688 => "CodecName", Assigned, RFC9559, "5.1.4.1.23";
    0x26b240 => "CodecDownloadURL", Deprecated, RFC9559, "A.21";
    crate::document::TIMESTAMP_SCALE => "TimestampScale", Assigned, RFC9559, "5.1.2.9";
    0x2eb524 => "UncompressedFourCC", Assigned, RFC9559, "5.1.4.1.28.15";
    0x2fb523 => "GammaValue", Deprecated, RFC9559, "A.25";
    0x3a9697 => "CodecSettings", Deprecated, RFC9559, "A.19";
    0x3b4040 => "CodecInfoURL", Deprecated, RFC9559, "A.20";
    0x3c83ab => "PrevFilename", Assigned, RFC9559, "5.1.2.4";
    0x3cb923 => "PrevUUID", Assigned, RFC9559, "5.1.2.3";
    0x3e83bb => "NextFilename", Assigned, RFC9559, "5.1.2.6";
    0x3eb923 => "NextUUID", Assigned, RFC9559, "5.1.2.5";
    0x3fffff => "Reserved", Reserved, RFC9559, "27.1";
    0x1043a770 => "Chapters", Assigned, RFC9559, "5.1.7";
    0x114d9b74 => "SeekHead", Assigned, RFC9559, "5.1.1";
    0x1254c367 => "Tags", Assigned, RFC9559, "5.1.8";
    crate::record::INFO => "Info", Assigned, RFC9559, "5.1.2";
    crate::record::TRACKS => "Tracks", Assigned, RFC9559, "5.1.4";
    SEGMENT => "Segment", Assigned, RFC9559, "5.1";
    0x1941a469 => "Attachments", Assigned, RFC9559, "5.1.6";
    crate::record::EBML => "EBML", Assigned, RFC8794, "11.2.1";
    0x1c53bb6b => "Cues", Assigned, RFC9559, "5.1.5";
    CLUSTER => "Cluster", Assigned, RFC9559, "5.1.3";
    0x1fffffff => "Reserved", Reserved, RFC9559, "27.1";
}

/// A prefix only. The payload starts at the first remaining byte. The
/// element ID includes its marker, and its data size does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC8794, syntax = "5", syntax = "6")]
#[wire(name = "matroska_element_header")]
pub struct ElementHeader {
    #[wire(values = ElementId, rename="element_id", reference(spec = media_standards::RFC9559, role = constraint, clause = "4.2"), doc = "Element type identifier, including its variable-size integer marker bit.")]
    pub id: u32,
    #[wire(
        domain = Numeric,
        rename = "data_size",
        semantics = "6.2",
        doc = "Byte length of the element data, with all data bits set denoting an unknown length where permitted."
    )]
    pub size: Option<u64>,
}

impl ElementHeader {
    pub(crate) fn known_length(self) -> Result<usize> {
        let value = self
            .size
            .ok_or(MatroskaError::UnknownSize { id: self.id })?;
        usize::try_from(value).map_err(|_| MatroskaError::Invalid { id: self.id })
    }
}

impl WireInspect for ElementHeader {
    type Error = MatroskaError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self> {
        Self::read(c, 8)
    }
}

impl ElementHeader {
    pub(crate) fn read<C: ByteCursor>(c: &mut C, max_size_width: u8) -> Result<Self> {
        let f = Self::F;
        let id = vint::read(c, f.id, 4, |integer| {
            let bits = integer.data_bits();
            let v = integer.data;
            let marker = 1u64 << bits;
            let id = marker | v;
            // One-byte ID 0x80 is legal. All-ones data is reserved at
            // every width, so 0x407f is the shortest encoding of 127.
            if v == marker - 1 || (bits > 7 && v < (marker >> 7) - 1) {
                return Err(MatroskaError::ElementId { id: id as u32 });
            }
            Ok(id)
        })? as u32;
        let mut unknown = false;
        let size = vint::read(c, f.size, max_size_width, |integer| {
            let v = integer.data;
            unknown = v == (1u64 << integer.data_bits()) - 1;
            if unknown && !matches!(id, SEGMENT | CLUSTER) {
                return Err(MatroskaError::UnknownSize { id });
            }
            Ok(v)
        })?;
        Ok(Self {
            id,
            size: (!unknown).then_some(size),
        })
    }
}

impl WireDecode for ElementHeader {
    type Error = MatroskaError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> Result<Self> {
        Self::decode_wire(r)
    }
}
