use std::ops::Range;

use tokio_util::bytes::Buf;
use wire_codec::{BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect};

use crate::{
    errors::H264CodecError,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    slice::pps_sps_id,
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
        let chroma_format_idc =
            c.msb_fields::<1, _, _, H264CodecError, _>(f.chroma_format_byte, |b| {
                b.u8_bits(f.reserved_6_bits_1, 6)?;
                b.try_map_bits(f.chroma_format_idc, 2, |v| {
                    ChromaFormatIdc::try_from(v as u8)
                })
            })?;
        let bit_depth_luma_minus8 =
            c.msb_fields::<1, _, _, H264CodecError, _>(f.bit_depth_luma_byte, |b| {
                b.u8_bits(f.reserved_5_bits_1, 5)?;
                Ok(b.u8_bits(f.bit_depth_luma_minus8, 3)?)
            })?;
        let bit_depth_chroma_minus8 =
            c.msb_fields::<1, _, _, H264CodecError, _>(f.bit_depth_chroma_byte, |b| {
                b.u8_bits(f.reserved_5_bits_1_chroma, 5)?;
                Ok(b.u8_bits(f.bit_depth_chroma_minus8, 3)?)
            })?;
        let num_of_sequence_parameter_ext = c.u8(f.num_of_sequence_parameter_ext)?;
        let mut sequence_parameter_set_ext =
            Vec::with_capacity(num_of_sequence_parameter_ext as usize);
        for idx in 0..num_of_sequence_parameter_ext {
            let entry = c.scope_indexed(f.sequence_parameter_set_ext, u32::from(idx), |ec| {
                let len = ec.u16_be(f.nalu_length)?;
                let nalu_bytes = ec.bytes(f.nalu_bytes, len as usize)?;
                let nalu = NalUnit::decode_exact(nalu_bytes)?;
                SpsExt::try_from(&nalu)
            })?;
            sequence_parameter_set_ext.push(entry);
        }
        Self::try_new(
            chroma_format_idc,
            u64::from(bit_depth_luma_minus8),
            u64::from(bit_depth_chroma_minus8),
            sequence_parameter_set_ext,
        )
    }
}

impl WireDecode for SpsExtRelated {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl AvcDecoderConfigurationRecord {
    /// Complete SPS and PPS entries in wire order, indexed separately per array.
    /// Ranges are relative to avcC, including the NAL header but not the length.
    /// Indexing does not require a decodable RBSP and stops at the first empty
    /// or incomplete entry so a damaged tail does not hide earlier parameters.
    pub fn parameter_set_ranges(data: &[u8]) -> Vec<(NALUType, usize, Range<usize>)> {
        let mut ranges = Vec::new();
        // The arrays follow four fixed octets and the lengthSizeMinusOne byte.
        let Some(arrays) = data.get(5..) else {
            return ranges;
        };
        let mut cursor = ByteReader::new(arrays);
        let _ = Self::visit_arrays(&mut cursor, |c, kind, idx, len| {
            if len == 0 {
                return Err(H264CodecError::SyntaxError(
                    "empty avcC parameter set".into(),
                ));
            }
            let start = data.len() - ByteCursor::remaining(c);
            c.advance(usize::from(len))?;
            ranges.push((kind, idx, start..start + usize::from(len)));
            Ok(())
        });
        ranges
    }

    /// Visit each length-prefixed NAL at its first byte. The visitor consumes
    /// exactly that NAL, either by skipping its bytes or by decoding it.
    fn visit_arrays<C: ByteCursor>(
        c: &mut C,
        mut visit: impl FnMut(&mut C, NALUType, usize, u16) -> Result<(), H264CodecError>,
    ) -> Result<(u8, u8, u8), H264CodecError> {
        let f = &Self::F;
        let (reserved, sps_count) =
            c.msb_fields::<1, _, _, H264CodecError, _>(f.sps_count_byte, |b| {
                Ok((
                    b.u8_bits(f.reserved_3_bits_1, 3)?,
                    b.u8_bits(f.num_of_sequence_parameter_sets, 5)?,
                ))
            })?;
        for idx in 0..sps_count {
            c.scope_indexed(f.sequence_parameter_sets, u32::from(idx), |ec| {
                let len = ec.u16_be(f.nalu_length)?;
                visit(ec, NALUType::SPS, idx.into(), len)
            })?;
        }
        let pps_count = c.u8(f.num_of_picture_parameter_sets)?;
        for idx in 0..pps_count {
            c.scope_indexed(f.picture_parameter_sets, u32::from(idx), |ec| {
                let len = ec.u16_be(f.nalu_length)?;
                visit(ec, NALUType::PPS, idx.into(), len)
            })?;
        }
        Ok((reserved, sps_count, pps_count))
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

        let mut sequence_parameter_sets = Vec::new();
        let mut picture_parameter_sets = Vec::new();
        let (reserved_3_bits_1, num_of_sequence_parameter_sets, num_of_picture_parameter_sets) =
            Self::visit_arrays(c, |ec, kind, _, len| {
                if kind == NALUType::SPS {
                    let nalu = ec.sub_bytes(f.nalu_bytes, len as usize, NalUnit::decode_wire)?;
                    let sps = Sps::try_from(&nalu)?;
                    sequence_parameter_sets.push(ParameterSetInAvcDecoderConfigurationRecord {
                        sequence_parameter_set_length: len,
                        parameter_set: sps,
                    });
                } else {
                    let chroma_for = |body: &[u8]| {
                        let id = pps_sps_id(body).ok()?;
                        let sps = sequence_parameter_sets
                            .iter()
                            .rev()
                            .find(|s| s.parameter_set.seq_parameter_set_id == id)?;
                        Some(
                            sps.parameter_set
                                .get_chroma_format_idc()
                                .unwrap_or(ChromaFormatIdc::Chroma420),
                        )
                    };
                    let nalu = ec.sub_bytes(f.nalu_bytes, len as usize, |c| {
                        NalUnit::read_with_chroma(c, None, chroma_for)
                    })?;
                    let chroma = chroma_for(&nalu.body).unwrap_or(ChromaFormatIdc::Chroma420);
                    let pps = Pps::try_from((chroma, &nalu))?;
                    picture_parameter_sets.push(ParameterSetInAvcDecoderConfigurationRecord {
                        sequence_parameter_set_length: len,
                        parameter_set: pps,
                    });
                }
                Ok(())
            })?;

        // Note: real-world encoders (FFmpeg/OBS) sometimes omit the optional High-profile tail!
        let sps_ext_related =
            if [100, 110, 122, 144, 244].contains(&avc_profile_indication) && c.has_remaining() {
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
