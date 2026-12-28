use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{BsHeaderExtra1, BsHeaderExtra2, SbrHeader};

impl BitEncode for BsHeaderExtra1 {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(2, self.bs_freq_scale as u64)?;
        writer.write_bit(self.bs_alter_scale);
        writer.write_bits(2, self.bs_noise_bands as u64)?;
        Ok(())
    }
}

impl BitEncode for BsHeaderExtra2 {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(2, self.bs_limiter_bands as u64)?;
        writer.write_bits(2, self.bs_limiter_gains as u64)?;
        writer.write_bit(self.bs_interpol_freq);
        writer.write_bit(self.bs_smoothing_mode);
        Ok(())
    }
}

impl BitEncode for SbrHeader {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.validate()?;
        self.write_validated(writer)
    }
}

impl SbrHeader {
    pub(in crate::mpeg4_configuration) fn write_validated<W: BitWrite + ?Sized>(
        &self,
        writer: &mut W,
    ) -> Result<(), AACCodecError> {
        writer.write_bit(self.bs_amp_res);
        writer.write_bits(4, self.bs_start_freq as u64)?;
        writer.write_bits(4, self.bs_stop_freq as u64)?;
        writer.write_bits(3, self.bs_xover_band as u64)?;
        writer.write_bits(2, self.bs_reserved as u64)?;
        writer.write_bit(self.extra1.is_some());
        writer.write_bit(self.extra2.is_some());
        if let Some(extra1) = self.extra1 {
            extra1.encode_bits(writer)?;
        }
        if let Some(extra2) = self.extra2 {
            extra2.encode_bits(writer)?;
        }
        Ok(())
    }
}
