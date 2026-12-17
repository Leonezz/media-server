use wire_codec::{BitEncode, BitWrite};

use crate::errors::H264CodecError;

use super::{AuxFormatIdcRelated, SpsExt};

impl BitEncode for AuxFormatIdcRelated {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if self.bit_depth_aux_minus8 > 4 {
            return Err(H264CodecError::SyntaxError(format!(
                "bit_depth_aux_minus8 out of range [0, 4]: {}",
                self.bit_depth_aux_minus8
            )));
        }
        writer.write_ue(self.bit_depth_aux_minus8 as u64)?;
        writer.write_bit(self.alpha_incr_flag);
        let bit_depth = (self.bit_depth_aux_minus8 as u32) + 9;
        writer.write_bits(bit_depth, self.alpha_opaque_value as u64)?;
        writer.write_bits(bit_depth, self.alpha_transparent_value as u64)?;
        Ok(())
    }
}

impl BitEncode for SpsExt {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if self.aux_format_idc > 3 {
            return Err(H264CodecError::SyntaxError(format!(
                "aux_format_idc out of range [0, 3]: {}",
                self.aux_format_idc
            )));
        }
        if (self.aux_format_idc != 0) != self.aux_format_idc_related.is_some() {
            return Err(H264CodecError::SyntaxError(
                "aux_format_idc_related presence must match aux_format_idc != 0".into(),
            ));
        }
        writer.write_ue(self.seq_parameter_set_id)?;
        writer.write_ue(self.aux_format_idc as u64)?;
        if let Some(aux_format_related) = &self.aux_format_idc_related {
            aux_format_related.encode_bits(writer)?;
        }
        writer.write_bit(self.additional_extension_flag);
        Ok(())
    }
}
