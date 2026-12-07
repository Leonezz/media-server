use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{HVXCConfig, HvxcSpecificConfig};

impl BitEncode for HvxcSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if let Some(config) = self.config.as_ref() {
            writer.write_bit(true);
            config.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        Ok(())
    }
}

impl BitEncode for HVXCConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let rate: u8 = self.hvxc_rate_mode.into();
        writer.write_bit(self.hvxc_var_mode.into());
        writer.write_bits(2, rate as u64)?;
        writer.write_bit(self.extension_flag);
        Ok(())
    }
}
