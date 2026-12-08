//! ISO/IEC 14496-15 §8.3.3.1.2 `HEVCDecoderConfigurationRecord` (`hvcC`).

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{ByteReader, ByteWriter, WireCodecError, WireDecode, WireEncode};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    nalu::{HevcNalUnit, HevcNaluType},
    params::{HevcBitDepth, HevcChromaFormatIdc, HevcSps},
    ptl::{
        HevcConstraintFlags, HevcLevel, HevcProfileIdc, HevcProfileSpace, HevcProfileTierLevel,
        HevcTier,
    },
};

pub const HVCC_CONFIGURATION_VERSION: u8 = 1;

/// Validated length-prefixed NALU size byte width (`1`, `2`, or `4` bytes; `lengthSizeMinusOne == 2` is invalid in `hvcC`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HevcNaluLengthSize {
    OneByte = 1,
    TwoBytes = 2,
    #[default]
    FourBytes = 4,
}

impl HevcNaluLengthSize {
    pub fn try_from_minus_one(val: u8) -> HevcCodecResult<Self> {
        match val & 0x03 {
            0 => Ok(Self::OneByte),
            1 => Ok(Self::TwoBytes),
            3 => Ok(Self::FourBytes),
            other => Err(HevcCodecError::InvalidNaluLengthSizeMinusOne(other)),
        }
    }

    #[inline]
    pub const fn byte_len(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn minus_one(self) -> u8 {
        (self as u8) - 1
    }
}

/// Closed 2-bit ISO/IEC 14496-15 §8.3.3.1.2 `parallelismType` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HevcParallelismType {
    /// `0`: Mixed-type parallel decoding or parallelism type unknown.
    #[default]
    MixedOrUnknown = 0,
    /// `1`: Slice-based parallel decoding.
    SliceBased = 1,
    /// `2`: Tile-based parallel decoding.
    TileBased = 2,
    /// `3`: Entropy-coding-sync / Wavefront-based parallel decoding (`WPP`).
    WavefrontBased = 3,
}

impl HevcParallelismType {
    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        match val & 0x03 {
            0 => Self::MixedOrUnknown,
            1 => Self::SliceBased,
            2 => Self::TileBased,
            _ => Self::WavefrontBased,
        }
    }

    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        if val > 3 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "parallelismType",
                reason: format!("{val} out of 2-bit range 0..=3"),
            });
        }
        Ok(Self::from_2bits(val))
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for HevcParallelismType {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<HevcParallelismType> for u8 {
    #[inline]
    fn from(pt: HevcParallelismType) -> Self {
        pt.as_u8()
    }
}

/// Closed 2-bit ISO/IEC 14496-15 §8.3.3.1.2 `constantFrameRate` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HevcConstantFrameRate {
    /// `0`: Unknown whether stream is of constant frame rate.
    #[default]
    Unknown = 0,
    /// `1`: Stream is of constant frame rate.
    Constant = 1,
    /// `2`: Representation of each temporal layer in the stream is of constant frame rate.
    PerTemporalLayer = 2,
    /// `3`: Reserved by ISO/IEC 14496-15.
    Reserved3 = 3,
}

impl HevcConstantFrameRate {
    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        match val & 0x03 {
            0 => Self::Unknown,
            1 => Self::Constant,
            2 => Self::PerTemporalLayer,
            _ => Self::Reserved3,
        }
    }

    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        if val > 3 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "constantFrameRate",
                reason: format!("{val} out of 2-bit range 0..=3"),
            });
        }
        Ok(Self::from_2bits(val))
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for HevcConstantFrameRate {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<HevcConstantFrameRate> for u8 {
    #[inline]
    fn from(cfr: HevcConstantFrameRate) -> Self {
        cfr.as_u8()
    }
}

/// Validated 12-bit ISO/IEC 14496-15 `min_spatial_segmentation_idc` (`0..=4095`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcSpatialSegmentationIdc(u16);

impl HevcSpatialSegmentationIdc {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u16) -> HevcCodecResult<Self> {
        if val > 0x0FFF {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "min_spatial_segmentation_idc",
                reason: format!("{val} exceeds 12-bit limit 4095"),
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn from_12bits(val: u16) -> Self {
        Self(val & 0x0FFF)
    }

    #[inline]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for HevcSpatialSegmentationIdc {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcSpatialSegmentationIdc> for u16 {
    #[inline]
    fn from(idc: HevcSpatialSegmentationIdc) -> Self {
        idc.0
    }
}

/// Validated 3-bit ISO/IEC 14496-15 `numTemporalLayers` (`0..=7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcTemporalLayerCount(u8);

impl Default for HevcTemporalLayerCount {
    fn default() -> Self {
        Self::ONE
    }
}

impl HevcTemporalLayerCount {
    pub const UNKNOWN: Self = Self(0);
    pub const ONE: Self = Self(1);

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val > 7 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "numTemporalLayers",
                reason: format!("{val} exceeds 3-bit limit 7"),
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn from_3bits(val: u8) -> Self {
        Self(val & 0x07)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcTemporalLayerCount {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcTemporalLayerCount> for u8 {
    #[inline]
    fn from(count: HevcTemporalLayerCount) -> Self {
        count.0
    }
}

/// NALU array inside `HEVCDecoderConfigurationRecord` (e.g. `VPS`, `SPS`, `PPS`, or `SEI`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcParameterSetArray {
    pub array_completeness: bool,
    pub nal_unit_type: HevcNaluType,
    pub nalus: Vec<Bytes>,
}

/// Normative ISO/IEC 14496-15 §8.3.3.1.2 `HEVCDecoderConfigurationRecord` (`hvcC`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HevcDecoderConfigurationRecord {
    pub profile_tier_level: HevcProfileTierLevel,
    pub min_spatial_segmentation_idc: HevcSpatialSegmentationIdc,
    pub parallelism_type: HevcParallelismType,
    pub chroma_format: HevcChromaFormatIdc,
    pub bit_depth_luma: HevcBitDepth,
    pub bit_depth_chroma: HevcBitDepth,
    pub avg_frame_rate: u16,
    pub constant_frame_rate: HevcConstantFrameRate,
    pub num_temporal_layers: HevcTemporalLayerCount,
    pub temporal_id_nested: bool,
    pub length_size: HevcNaluLengthSize,
    pub arrays: Vec<HevcParameterSetArray>,
}

impl HevcDecoderConfigurationRecord {
    pub const FIXED_HEADER_LEN: usize = 23;

    /// Build an `hvcC` record from raw `VPS`, `SPS`, and `PPS` NAL units and a parsed [`HevcSps`].
    pub fn from_parameter_sets(
        vps_nalus: Vec<Bytes>,
        sps_nalus: Vec<Bytes>,
        pps_nalus: Vec<Bytes>,
        parsed_sps: &HevcSps,
    ) -> Self {
        let mut arrays = Vec::with_capacity(3);
        if !vps_nalus.is_empty() {
            arrays.push(HevcParameterSetArray {
                array_completeness: true,
                nal_unit_type: HevcNaluType::VpsNut,
                nalus: vps_nalus,
            });
        }
        if !sps_nalus.is_empty() {
            arrays.push(HevcParameterSetArray {
                array_completeness: true,
                nal_unit_type: HevcNaluType::SpsNut,
                nalus: sps_nalus,
            });
        }
        if !pps_nalus.is_empty() {
            arrays.push(HevcParameterSetArray {
                array_completeness: true,
                nal_unit_type: HevcNaluType::PpsNut,
                nalus: pps_nalus,
            });
        }
        Self {
            profile_tier_level: parsed_sps.profile_tier_level,
            min_spatial_segmentation_idc: HevcSpatialSegmentationIdc::ZERO,
            parallelism_type: HevcParallelismType::MixedOrUnknown,
            chroma_format: parsed_sps.chroma_format_idc,
            bit_depth_luma: parsed_sps.bit_depth_luma,
            bit_depth_chroma: parsed_sps.bit_depth_chroma,
            avg_frame_rate: 0,
            constant_frame_rate: HevcConstantFrameRate::Unknown,
            num_temporal_layers: HevcTemporalLayerCount::from_3bits(
                parsed_sps.max_sub_layers_minus1.get() + 1,
            ),
            temporal_id_nested: parsed_sps.temporal_id_nesting_flag,
            length_size: HevcNaluLengthSize::FourBytes,
            arrays,
        }
    }

    pub fn first_nalu_of_type(&self, target: HevcNaluType) -> Option<HevcNalUnit> {
        self.arrays
            .iter()
            .filter(|a| a.nal_unit_type == target)
            .flat_map(|a| a.nalus.iter())
            .find_map(|raw| HevcNalUnit::decode_from_bytes(raw.clone()).ok())
    }

    pub fn first_raw_of_type(&self, target: HevcNaluType) -> Option<&Bytes> {
        self.arrays
            .iter()
            .filter(|a| a.nal_unit_type == target)
            .flat_map(|a| a.nalus.iter())
            .next()
    }

    #[inline]
    pub fn rfc6381_codec_suffix(&self) -> String {
        self.profile_tier_level.rfc6381_suffix()
    }

    pub fn encoded_len(&self) -> usize {
        Self::FIXED_HEADER_LEN
            + self
                .arrays
                .iter()
                .map(|arr| 3 + arr.nalus.iter().map(|n| 2 + n.len()).sum::<usize>())
                .sum::<usize>()
    }
}

impl WireDecode for HevcDecoderConfigurationRecord {
    type Error = HevcCodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let version = reader.read_u8()?;
        if version != HVCC_CONFIGURATION_VERSION {
            return Err(HevcCodecError::UnsupportedHvccVersion(version));
        }
        let b1 = reader.read_u8()?;
        let general_profile_space = HevcProfileSpace::from_2bits((b1 >> 6) & 0x03);
        let general_tier_flag = HevcTier::from_bool(((b1 >> 5) & 0x01) != 0);
        let general_profile_idc = HevcProfileIdc::from_5bits(b1 & 0x1F);
        let general_profile_compatibility_flags = reader.read_u32_be()?;
        let general_constraint_indicator_flags =
            HevcConstraintFlags::from_bytes(reader.read_array::<6>()?);
        let general_level_idc = HevcLevel::new(reader.read_u8()?);

        let min_spatial_segmentation_idc =
            HevcSpatialSegmentationIdc::from_12bits(reader.read_u16_be()?);
        let parallelism_type = HevcParallelismType::from_2bits(reader.read_u8()?);
        let chroma_format = HevcChromaFormatIdc::try_from_u64(u64::from(reader.read_u8()? & 0x03))?;
        let bit_depth_luma = HevcBitDepth::try_from_minus8(u64::from(reader.read_u8()? & 0x07))?;
        let bit_depth_chroma = HevcBitDepth::try_from_minus8(u64::from(reader.read_u8()? & 0x07))?;
        let avg_frame_rate = reader.read_u16_be()?;
        let b21 = reader.read_u8()?;
        let constant_frame_rate = HevcConstantFrameRate::from_2bits((b21 >> 6) & 0x03);
        let num_temporal_layers = HevcTemporalLayerCount::from_3bits((b21 >> 3) & 0x07);
        let temporal_id_nested = ((b21 >> 2) & 0x01) != 0;
        let length_size = HevcNaluLengthSize::try_from_minus_one(b21 & 0x03)?;

        let num_arrays = reader.read_u8()? as usize;
        let mut arrays = Vec::with_capacity(num_arrays);
        for _ in 0..num_arrays {
            let hdr = reader.read_u8()?;
            let array_completeness = (hdr & 0x80) != 0;
            let nal_unit_type = HevcNaluType::from_6bits(hdr & 0x3F);
            let num_nalus = reader.read_u16_be()? as usize;
            let mut nalus = Vec::with_capacity(num_nalus);
            for _ in 0..num_nalus {
                let nalu_len = reader.read_u16_be()? as usize;
                nalus.push(reader.read_bytes(nalu_len)?);
            }
            arrays.push(HevcParameterSetArray {
                array_completeness,
                nal_unit_type,
                nalus,
            });
        }

        Ok(Self {
            profile_tier_level: HevcProfileTierLevel {
                general_profile_space,
                general_tier_flag,
                general_profile_idc,
                general_profile_compatibility_flags,
                general_constraint_indicator_flags,
                general_level_idc,
            },
            min_spatial_segmentation_idc,
            parallelism_type,
            chroma_format,
            bit_depth_luma,
            bit_depth_chroma,
            avg_frame_rate,
            constant_frame_rate,
            num_temporal_layers,
            temporal_id_nested,
            length_size,
            arrays,
        })
    }
}

impl WireEncode for HevcDecoderConfigurationRecord {
    type Error = HevcCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(HVCC_CONFIGURATION_VERSION);
        let ptl = &self.profile_tier_level;
        let b1 = (ptl.general_profile_space.as_u8() << 6)
            | ((ptl.general_tier_flag.is_high() as u8) << 5)
            | ptl.general_profile_idc.as_u8();
        writer.write_u8(b1);
        writer.write_u32_be(ptl.general_profile_compatibility_flags);
        writer.write_slice(ptl.general_constraint_indicator_flags.as_bytes());
        writer.write_u8(ptl.general_level_idc.get());

        writer.write_u16_be(0xF000 | self.min_spatial_segmentation_idc.get());
        writer.write_u8(0xFC | self.parallelism_type.as_u8());
        writer.write_u8(0xFC | self.chroma_format.as_u8());
        writer.write_u8(0xF8 | (self.bit_depth_luma.minus8() & 0x07));
        writer.write_u8(0xF8 | (self.bit_depth_chroma.minus8() & 0x07));
        writer.write_u16_be(self.avg_frame_rate);

        let b21 = (self.constant_frame_rate.as_u8() << 6)
            | (self.num_temporal_layers.get() << 3)
            | ((self.temporal_id_nested as u8) << 2)
            | (self.length_size.minus_one() & 0x03);
        writer.write_u8(b21);

        let num_arrays =
            u8::try_from(self.arrays.len()).map_err(|_| WireCodecError::LengthOverflow {
                value: self.arrays.len(),
                max: u8::MAX as usize,
            })?;
        writer.write_u8(num_arrays);
        for arr in &self.arrays {
            let hdr = ((arr.array_completeness as u8) << 7) | (arr.nal_unit_type.as_u8() & 0x3F);
            writer.write_u8(hdr);
            let num_nalus =
                u16::try_from(arr.nalus.len()).map_err(|_| WireCodecError::LengthOverflow {
                    value: arr.nalus.len(),
                    max: u16::MAX as usize,
                })?;
            writer.write_u16_be(num_nalus);
            for nalu in &arr.nalus {
                let nalu_len =
                    u16::try_from(nalu.len()).map_err(|_| WireCodecError::LengthOverflow {
                        value: nalu.len(),
                        max: u16::MAX as usize,
                    })?;
                writer.write_u16_be(nalu_len);
                writer.write_slice(nalu);
            }
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
