use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::DSTSpecificConfig;

impl BitEncode for DSTSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.dsddst_coded);
        writer.write_bits(14, self.n_channels as u64)?;
        writer.write_bit(self.reserved);
        Ok(())
    }
}
