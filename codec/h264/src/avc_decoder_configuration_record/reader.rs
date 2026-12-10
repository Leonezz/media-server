use tokio_util::bytes::Buf;
use wire_codec::{BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect};

use crate::{
    errors::H264CodecError,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    sps_ext::SpsExt,
};

use super::{
    AvcDecoderConfigurationRecord, ParameterSetInAvcDecoderConfigurationRecord, SpsExtRelated,
};

impl WireInspect for SpsExtRelated {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (reserved_6_bits_1, chroma_format_idc) =
            c.msb_fields::<1, _, _, H264CodecError, _>(f.chroma_format_byte, |b| {
                let reserved = b.u8_bits(f.reserved_6_bits_1, 6)?;
                let chroma = b.try_map_bits(f.chroma_format_idc, 2, |v| {
                    ChromaFormatIdc::try_from(v as u8)
                })?;
                Ok((reserved, chroma))
            })?;
        let (reserved_5_bits_1, bit_depth_luma_minus8) = c
            .msb_fields::<1, _, _, H264CodecError, _>(f.bit_depth_luma_byte, |b| {
                let reserved = b.u8_bits(f.reserved_5_bits_1, 5)?;
                let luma = b.u8_bits(f.bit_depth_luma_minus8, 3)?;
                Ok((reserved, luma))
            })?;
        let (_reserved_5_bits_1, bit_depth_chroma_minus8) = c
            .msb_fields::<1, _, _, H264CodecError, _>(f.bit_depth_chroma_byte, |b| {
                let reserved = b.u8_bits(f._reserved_5_bits_1, 5)?;
                let chroma = b.u8_bits(f.bit_depth_chroma_minus8, 3)?;
                Ok((reserved, chroma))
            })?;
        let num_of_sequence_parameter_ext = c.u8(f.num_of_sequence_parameter_ext)?;
        let mut sequence_parameter_set_ext =
            Vec::with_capacity(num_of_sequence_parameter_ext as usize);
        for idx in 0..num_of_sequence_parameter_ext {
            let entry = c.scope_indexed(f.sequence_parameter_set_ext, u32::from(idx), |ec| {
                let len = ec.u16_be(f.nalu_length)?;
                let nalu_bytes = ec.bytes(f.nalu_bytes, len as usize)?;
                let nalu = NalUnit::decode_from_bytes(nalu_bytes)?;
                let sps_ext = SpsExt::try_from(&nalu)?;
                Ok::<_, H264CodecError>(ParameterSetInAvcDecoderConfigurationRecord {
                    sequence_parameter_set_length: len,
                    parameter_set: sps_ext,
                })
            })?;
            sequence_parameter_set_ext.push(entry);
        }
        Ok(Self {
            reserved_6_bits_1,
            chroma_format_idc,
            reserved_5_bits_1,
            bit_depth_luma_minus8,
            _reserved_5_bits_1,
            bit_depth_chroma_minus8,
            num_of_sequence_parameter_ext,
            sequence_parameter_set_ext,
        })
    }
}

impl WireDecode for SpsExtRelated {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for AvcDecoderConfigurationRecord {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let configuration_version = c.try_map_u8(f.configuration_version, |v| {
            if v != 1 {
                return Err(H264CodecError::UnknownAvcDecoderConfigurationVersion(v));
            }
            Ok(v)
        })?;
        let avc_profile_indication = c.u8(f.avc_profile_indication)?;
        let profile_compatibility = c.u8(f.profile_compatibility)?;
        let avc_level_indication = c.u8(f.avc_level_indication)?;

        let (reserved_6_bits_1, length_size_minus_one) = c
            .msb_fields::<1, _, _, H264CodecError, _>(f.nalu_length_size_byte, |b| {
                let reserved = b.u8_bits(f.reserved_6_bits_1, 6)?;
                let len_m1 = b.try_map_bits(f.length_size_minus_one, 2, |v| {
                    let v = v as u8;
                    if v > 3 || v == 2 {
                        return Err(H264CodecError::InvalidLengthSizeMinusOne(v));
                    }
                    Ok(v)
                })?;
                Ok((reserved, len_m1))
            })?;

        let (reserved_3_bits_1, num_of_sequence_parameter_sets) = c
            .msb_fields::<1, _, _, H264CodecError, _>(f.sps_count_byte, |b| {
                let reserved = b.u8_bits(f.reserved_3_bits_1, 3)?;
                let count = b.u8_bits(f.num_of_sequence_parameter_sets, 5)?;
                Ok((reserved, count))
            })?;

        let mut sequence_parameter_sets =
            Vec::with_capacity(num_of_sequence_parameter_sets as usize);
        for idx in 0..num_of_sequence_parameter_sets {
            let entry = c.scope_indexed(f.sequence_parameter_sets, u32::from(idx), |ec| {
                let len = ec.u16_be(f.nalu_length)?;
                let nalu_bytes = ec.bytes(f.nalu_bytes, len as usize)?;
                let nalu = NalUnit::decode_from_bytes(nalu_bytes)?;
                let sps = Sps::try_from(&nalu)?;
                Ok::<_, H264CodecError>(ParameterSetInAvcDecoderConfigurationRecord {
                    sequence_parameter_set_length: len,
                    parameter_set: sps,
                })
            })?;
            sequence_parameter_sets.push(entry);
        }

        let chroma = sequence_parameter_sets
            .first()
            .and_then(|s| s.parameter_set.get_chroma_format_idc())
            .unwrap_or(ChromaFormatIdc::Chroma420);

        let num_of_picture_parameter_sets = c.u8(f.num_of_picture_parameter_sets)?;
        let mut picture_parameter_sets = Vec::with_capacity(num_of_picture_parameter_sets as usize);
        for idx in 0..num_of_picture_parameter_sets {
            let entry = c.scope_indexed(f.picture_parameter_sets, u32::from(idx), |ec| {
                let len = ec.u16_be(f.nalu_length)?;
                let nalu_bytes = ec.bytes(f.nalu_bytes, len as usize)?;
                let nalu = NalUnit::decode_from_bytes(nalu_bytes)?;
                let pps = Pps::try_from((chroma, &nalu))?;
                Ok::<_, H264CodecError>(ParameterSetInAvcDecoderConfigurationRecord {
                    sequence_parameter_set_length: len,
                    parameter_set: pps,
                })
            })?;
            picture_parameter_sets.push(entry);
        }

        // Note: real-world encoders (FFmpeg/OBS) sometimes omit the optional High-profile tail!
        let sps_ext_related =
            if [100, 110, 122, 144].contains(&avc_profile_indication) && c.remaining() >= 4 {
                Some(c.scope(f.sps_ext_related, SpsExtRelated::decode_wire)?)
            } else {
                None
            };

        Ok(Self {
            configuration_version,
            avc_profile_indication,
            profile_compatibility,
            avc_level_indication,
            reserved_6_bits_1,
            length_size_minus_one,
            reserved_3_bits_1,
            num_of_sequence_parameter_sets,
            sequence_parameter_sets,
            num_of_picture_parameter_sets,
            picture_parameter_sets,
            sps_ext_related,
        })
    }
}

impl WireDecode for AvcDecoderConfigurationRecord {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
