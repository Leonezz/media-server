use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{GAExtension, GASpecificConfig};

impl BitEncode for GASpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.frame_length_flag);
        if let Some(delay) = self.core_coder_delay {
            writer.write_bit(true);
            writer.write_bits(14, delay as u64)?;
        } else {
            writer.write_bit(false);
        }
        writer.write_bit(self.extension.is_some() || self.extension_flag);
        if let Some(config) = self.program_config_element.as_ref() {
            config.encode_bits(writer)?;
        }
        if let Some(nr) = self.layer_nr {
            writer.write_bits(3, nr as u64)?;
        }
        if let Some(extension) = self.extension.as_ref() {
            extension.encode_bits(writer)?;
        }
        Ok(())
    }
}

impl BitEncode for GAExtension {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if let Some(num_of_sub_frame) = self.num_of_sub_frame {
            writer.write_bits(5, num_of_sub_frame as u64)?;
        }
        if let Some(layer_length) = self.layer_length {
            writer.write_bits(11, layer_length as u64)?;
        }
        if let Some(flag) = self.aac_section_data_resilience_flag {
            writer.write_bit(flag);
        }
        if let Some(flag) = self.aac_scalefactor_data_resilience_flag {
            writer.write_bit(flag);
        }
        if let Some(flag) = self.aac_spectral_data_resilience_flag {
            writer.write_bit(flag);
        }
        writer.write_bit(self.extension_flag3);
        Ok(())
    }
}
