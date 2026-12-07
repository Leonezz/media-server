use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::SSCSpecificConfig;

impl BitEncode for SSCSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(2, self.decoder_level as u64)?;
        writer.write_bits(4, self.update_rate as u64)?;
        writer.write_bits(2, self.synthesis_method as u64)?;
        if let Some(ext) = self.mode_ext {
            writer.write_bits(2, ext as u64)?;
        }
        if let Some(reserved) = self.reserved {
            writer.write_bits(2, reserved as u64)?;
        }
        Ok(())
    }
}
