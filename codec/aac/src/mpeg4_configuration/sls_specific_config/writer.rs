use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::SLSSpecificConfig;

impl BitEncode for SLSSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(3, self.pcm_word_length as u64)?;
        writer.write_bit(self.aac_core_present);
        writer.write_bit(self.lle_main_stream);
        writer.write_bit(self.reserved_bit);
        writer.write_bits(3, self.frame_length as u64)?;
        if let Some(config) = self.program_config_element.as_ref() {
            config.encode_bits(writer)?;
        }
        Ok(())
    }
}
