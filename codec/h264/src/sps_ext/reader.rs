use wire_codec::{BitDecode, BitRead};

use crate::errors::H264CodecError;

use super::{AuxFormatIdcRelated, SpsExt};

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
