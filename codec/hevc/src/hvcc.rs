//! ISO/IEC 14496-15 §8.3.3.1.2 `HEVCDecoderConfigurationRecord` (`hvcC`).

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{ByteReader, ByteWriter, WireCodecError, WireDecode, WireEncode};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    nalu::{HevcNalUnit, HevcNaluType},
    params::{HevcChromaFormatIdc, HevcSps},
    ptl::{HevcProfileTierLevel, HevcTier},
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
    pub min_spatial_segmentation_idc: u16,
    pub parallelism_type: u8,
    pub chroma_format: HevcChromaFormatIdc,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub avg_frame_rate: u16,
    pub constant_frame_rate: u8,
    pub num_temporal_layers: u8,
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
            profile_tier_level: parsed_sps.profile_tier_level.clone(),
            min_spatial_segmentation_idc: 0,
            parallelism_type: 0,
            chroma_format: parsed_sps.chroma_format_idc,
            bit_depth_luma: parsed_sps.bit_depth_luma,
            bit_depth_chroma: parsed_sps.bit_depth_chroma,
            avg_frame_rate: 0,
            constant_frame_rate: 0,
            num_temporal_layers: parsed_sps.max_sub_layers_minus1 + 1,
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
        let general_profile_space = (b1 >> 6) & 0x03;
        let general_tier_flag = HevcTier::from_bool(((b1 >> 5) & 0x01) != 0);
        let general_profile_idc = b1 & 0x1F;
        let general_profile_compatibility_flags = reader.read_u32_be()?;
        let c_hi = u64::from(reader.read_u16_be()?);
        let c_lo = u64::from(reader.read_u32_be()?);
        let general_constraint_indicator_flags = (c_hi << 32) | c_lo;
        let general_level_idc = reader.read_u8()?;

        let min_spatial_segmentation_idc = reader.read_u16_be()? & 0x0FFF;
        let parallelism_type = reader.read_u8()? & 0x03;
        let chroma_format = HevcChromaFormatIdc::try_from_u64(u64::from(reader.read_u8()? & 0x03))?;
        let bit_depth_luma = (reader.read_u8()? & 0x07) + 8;
        let bit_depth_chroma = (reader.read_u8()? & 0x07) + 8;
        let avg_frame_rate = reader.read_u16_be()?;
        let b21 = reader.read_u8()?;
        let constant_frame_rate = (b21 >> 6) & 0x03;
        let num_temporal_layers = (b21 >> 3) & 0x07;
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
        let b1 = ((ptl.general_profile_space & 0x03) << 6)
            | ((ptl.general_tier_flag.is_high() as u8) << 5)
            | (ptl.general_profile_idc & 0x1F);
        writer.write_u8(b1);
        writer.write_u32_be(ptl.general_profile_compatibility_flags);
        let c = ptl.general_constraint_indicator_flags & 0xFFFF_FFFF_FFFF;
        writer.write_u16_be(((c >> 32) & 0xFFFF) as u16);
        writer.write_u32_be((c & 0xFFFF_FFFF) as u32);
        writer.write_u8(ptl.general_level_idc);

        writer.write_u16_be(0xF000 | (self.min_spatial_segmentation_idc & 0x0FFF));
        writer.write_u8(0xFC | (self.parallelism_type & 0x03));
        writer.write_u8(0xFC | (self.chroma_format.as_u8() & 0x03));
        writer.write_u8(0xF8 | (self.bit_depth_luma.saturating_sub(8) & 0x07));
        writer.write_u8(0xF8 | (self.bit_depth_chroma.saturating_sub(8) & 0x07));
        writer.write_u16_be(self.avg_frame_rate);

        let b21 = ((self.constant_frame_rate & 0x03) << 6)
            | ((self.num_temporal_layers & 0x07) << 3)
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
