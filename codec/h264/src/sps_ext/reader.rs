use wire_codec::{
    BitCursor, BitDecode, BitRead, ByteCursor, StructSchema, WireInspect, WireSchema,
};

use crate::errors::H264CodecError;

use super::{AuxFormatIdcRelated, SpsExt};

#[derive(WireSchema)]
#[wire(name = "h264_sps_ext")]
#[wire_transient(rbsp)]
#[wire_transient(seq_parameter_set_id)]
#[wire_transient(aux_format_idc)]
#[wire_scope(aux_format_idc_related)]
#[wire_transient(bit_depth_aux_minus8)]
#[wire_transient(alpha_incr_flag)]
#[wire_transient(alpha_opaque_value)]
#[wire_transient(alpha_transparent_value)]
#[wire_transient(additional_extension_flag)]
struct SpsExtSchema;

impl AuxFormatIdcRelated {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &SpsExtSchema::F;
        let bit_depth_aux_minus8 = u8::try_from(cursor.ue(f.bit_depth_aux_minus8)?)
            .map_err(|_| H264CodecError::SyntaxError("bit_depth_aux_minus8 exceeds u8".into()))?;
        if bit_depth_aux_minus8 > 4 {
            return Err(H264CodecError::SyntaxError(format!(
                "bit_depth_aux_minus8 out of range [0, 4]: {bit_depth_aux_minus8}"
            )));
        }
        let alpha_incr_flag = cursor.bit(f.alpha_incr_flag)?;
        let bit_depth = (bit_depth_aux_minus8 as u32) + 9;
        let alpha_opaque_value = cursor.bits(f.alpha_opaque_value, bit_depth)? as u16;
        let alpha_transparent_value = cursor.bits(f.alpha_transparent_value, bit_depth)? as u16;
        Ok(Self {
            bit_depth_aux_minus8,
            alpha_incr_flag,
            alpha_opaque_value,
            alpha_transparent_value,
        })
    }
}

impl BitDecode for AuxFormatIdcRelated {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let bit_depth_aux_minus8 = u8::try_from(reader.read_ue()?)
            .map_err(|_| H264CodecError::SyntaxError("bit_depth_aux_minus8 exceeds u8".into()))?;
        if bit_depth_aux_minus8 > 4 {
            return Err(H264CodecError::SyntaxError(format!(
                "bit_depth_aux_minus8 out of range [0, 4]: {bit_depth_aux_minus8}"
            )));
        }
        let alpha_incr_flag = reader.read_bit()?;
        let bit_depth = (bit_depth_aux_minus8 as u32) + 9;
        let alpha_opaque_value = reader.read_u16(bit_depth)?;
        let alpha_transparent_value = reader.read_u16(bit_depth)?;
        Ok(Self {
            bit_depth_aux_minus8,
            alpha_incr_flag,
            alpha_opaque_value,
            alpha_transparent_value,
        })
    }
}

impl SpsExt {
    pub fn decode_bits_cursor<C: BitCursor>(cursor: &mut C) -> Result<Self, H264CodecError> {
        let f = &SpsExtSchema::F;
        let seq_parameter_set_id = cursor.ue(f.seq_parameter_set_id)?;
        let aux_format_idc = u8::try_from(cursor.ue(f.aux_format_idc)?)
            .map_err(|_| H264CodecError::SyntaxError("aux_format_idc exceeds u8".into()))?;
        let aux_format_idc_related = if aux_format_idc != 0 {
            Some(cursor.scope(
                f.aux_format_idc_related,
                AuxFormatIdcRelated::decode_bits_cursor,
            )?)
        } else {
            None
        };
        let additional_extension_flag = cursor.bit(f.additional_extension_flag)?;
        Ok(Self {
            seq_parameter_set_id,
            aux_format_idc,
            aux_format_idc_related,
            additional_extension_flag,
        })
    }
}

impl WireInspect for SpsExt {
    type Error = H264CodecError;
    const SCHEMA: &'static StructSchema = &SpsExtSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let rem = cursor.remaining();
        cursor.rbsp_bits(SpsExtSchema::F.rbsp, rem, Self::decode_bits_cursor)
    }
}

impl BitDecode for SpsExt {
    type Error = H264CodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let seq_parameter_set_id = reader.read_ue()?;
        let aux_format_idc = u8::try_from(reader.read_ue()?)
            .map_err(|_| H264CodecError::SyntaxError("aux_format_idc exceeds u8".into()))?;
        let aux_format_idc_related = if aux_format_idc != 0 {
            Some(AuxFormatIdcRelated::decode_bits(reader)?)
        } else {
            None
        };
        let additional_extension_flag = reader.read_bit()?;
        Ok(Self {
            seq_parameter_set_id,
            aux_format_idc,
            aux_format_idc_related,
            additional_extension_flag,
        })
    }
}
