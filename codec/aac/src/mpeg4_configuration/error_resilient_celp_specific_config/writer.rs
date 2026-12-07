use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{ErScCelpHeader, ErrorResilientCelpSpecificConfig};

impl BitEncode for ErrorResilientCelpSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if let Some(celp_header) = self.er_sc_celp_header.as_ref() {
            writer.write_bit(true);
            celp_header.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
            if let Some(senh_header) = self.celp_bw_senh_header {
                writer.write_bit(true);
                senh_header.encode_bits(writer)?;
            } else {
                writer.write_bit(false);
                writer.write_bits(2, self.celp_brs_id.unwrap_or(0) as u64)?;
            }
        }
        Ok(())
    }
}

impl BitEncode for ErScCelpHeader {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.excitation_mode.into());
        writer.write_bit(self.sample_rate_mode.into());
        writer.write_bit(self.fine_rate_control.into());
        writer.write_bit(self.silence_compression);
        if let Some(rpe) = self.rpe_configuration {
            writer.write_bits(3, rpe as u64)?;
        }
        if let Some(mpe) = self.excitation_mode_mpe {
            mpe.encode_bits(writer)?;
        }
        Ok(())
    }
}
