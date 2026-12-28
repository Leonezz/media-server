use codec_h26x::ParameterKind;
use wire_codec::InspectLabel;

use crate::errors::H264CodecError;

/// @see: Recommendation  ITU-T H.264 (V15) (08/2024)   – Coding of moving video
/// Table 7-1 – NAL unit type codes, syntax element categories, and NAL unit type classes
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h264.nal_unit_type", spec = media_standards::H264_V15, clause = "Table 7-1")]
pub enum NALUType {
    /// Coded slice of a non-IDR picture.
    NonIDRSlice = 1,
    /// Coded slice data partition A.
    DataPartitionASlice = 2,
    /// Coded slice data partition B.
    DataPartitionBSlice = 3,
    /// Coded slice data partition C.
    DataPartitionCSlice = 4,
    /// Coded slice of an instantaneous decoding refresh picture.
    IDRSlice = 5,
    /// Supplemental enhancement information.
    SEI = 6,
    /// Sequence parameter set.
    SPS = 7,
    /// Picture parameter set.
    PPS = 8,
    /// Access unit delimiter.
    AccessUnitDelimiter = 9,
    /// End of sequence.
    EndOfSequence = 10,
    /// End of stream.
    EndOfStream = 11,
    /// Filler data.
    FillerData = 12,
    /// Sequence parameter set extension.
    SPSExtension = 13,
    /// Prefix NAL unit.
    PrefixNALU = 14,
    /// Subset sequence parameter set.
    SubsetSPS = 15,
    /// Depth parameter set.
    DPS = 16,
    /// Coded slice of an auxiliary coded picture without partitioning.
    SliceWithoutPartitioning = 19,
    /// Coded slice extension.
    SliceExtension = 20,
    /// Coded slice extension for a depth view or 3D-AVC texture view.
    SliceExtensionForDepthViewOr3DAVCTextureView = 21,
    /// The specification does not assign a payload syntax to these codes.
    #[inspect(value = 0, range = 24..=31, status = unspecified)]
    Unspecified(u8),
    /// Reserved for future specification.
    #[inspect(range = 17..=18, range = 22..=23, status = reserved)]
    Reserved(u8),
}

impl From<NALUType> for u8 {
    fn from(value: NALUType) -> Self {
        match value {
            NALUType::NonIDRSlice => 1,
            NALUType::DataPartitionASlice => 2,
            NALUType::DataPartitionBSlice => 3,
            NALUType::DataPartitionCSlice => 4,
            NALUType::IDRSlice => 5,
            NALUType::SEI => 6,
            NALUType::SPS => 7,
            NALUType::PPS => 8,
            NALUType::AccessUnitDelimiter => 9,
            NALUType::EndOfSequence => 10,
            NALUType::EndOfStream => 11,
            NALUType::FillerData => 12,
            NALUType::SPSExtension => 13,
            NALUType::PrefixNALU => 14,
            NALUType::SubsetSPS => 15,
            NALUType::DPS => 16,
            NALUType::SliceWithoutPartitioning => 19,
            NALUType::SliceExtension => 20,
            NALUType::SliceExtensionForDepthViewOr3DAVCTextureView => 21,
            NALUType::Unspecified(v) | NALUType::Reserved(v) => v,
        }
    }
}

pub const H264_NALU_TYPE_U8_MASK: u8 = 0b11111;

impl TryFrom<u8> for NALUType {
    type Error = H264CodecError;
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(Self::from_header_byte(value))
    }
}

impl NALUType {
    /// Numbered slots maintained by the primary AVC slice decoder.
    pub const fn parameter_kind(self) -> Option<ParameterKind> {
        match self {
            Self::SPS => Some(ParameterKind::Sps),
            Self::PPS => Some(ParameterKind::Pps),
            _ => None,
        }
    }

    /// VCL also includes partitions and extensions that the primary slice
    /// parser may reject. They must not be silently treated as metadata.
    pub const fn is_vcl(self) -> bool {
        matches!(
            self,
            Self::NonIDRSlice
                | Self::IDRSlice
                | Self::DataPartitionASlice
                | Self::DataPartitionBSlice
                | Self::DataPartitionCSlice
                | Self::SliceWithoutPartitioning
                | Self::SliceExtension
                | Self::SliceExtensionForDepthViewOr3DAVCTextureView
        )
    }

    /// Extract the type without requiring the rest of the NAL to be valid.
    pub const fn from_header_byte(value: u8) -> Self {
        match value & H264_NALU_TYPE_U8_MASK {
            1 => Self::NonIDRSlice,
            2 => Self::DataPartitionASlice,
            3 => Self::DataPartitionBSlice,
            4 => Self::DataPartitionCSlice,
            5 => Self::IDRSlice,
            6 => Self::SEI,
            7 => Self::SPS,
            8 => Self::PPS,
            9 => Self::AccessUnitDelimiter,
            10 => Self::EndOfSequence,
            11 => Self::EndOfStream,
            12 => Self::FillerData,
            13 => Self::SPSExtension,
            14 => Self::PrefixNALU,
            15 => Self::SubsetSPS,
            16 => Self::DPS,
            19 => Self::SliceWithoutPartitioning,
            20 => Self::SliceExtension,
            21 => Self::SliceExtensionForDepthViewOr3DAVCTextureView,
            v @ (17..=18 | 22..=23) => Self::Reserved(v),
            v => Self::Unspecified(v),
        }
    }
}
