use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{CelpBWSenhHeader, CelpHeader, MPEExciationMode};

impl BitEncode for MPEExciationMode {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(5, self.mpe_configuration as u64)?;
        writer.write_bits(2, self.num_enh_layers as u64)?;
        writer.write_bit(self.bandwidth_scalability_mode);
        Ok(())
    }
}

impl BitEncode for CelpHeader {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.excitation_mode.into());
        writer.write_bit(self.sample_rate_mode.into());
        writer.write_bit(self.fine_rate_control.into());
        if let Some(rpe) = self.rpe_configuration {
            writer.write_bits(3, rpe as u64)?;
        }
        if let Some(mpe) = self.mpe_exciation_mode {
            mpe.encode_bits(writer)?;
        }
        Ok(())
    }
}

impl BitEncode for CelpBWSenhHeader {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(2, self.bws_configuration as u64)?;
        Ok(())
    }
}
