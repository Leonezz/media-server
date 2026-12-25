use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{ErrorProtectionSpecificConfig, PredefinedSet, PredefinedSetClass};

impl BitEncode for ErrorProtectionSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        self.validate()?;
        self.write_validated(writer)
    }
}

impl ErrorProtectionSpecificConfig {
    pub(in crate::mpeg4_configuration) fn write_validated<W: BitWrite + ?Sized>(
        &self,
        writer: &mut W,
    ) -> Result<(), AACCodecError> {
        writer.write_bits(8, self.predefined_sets.len() as u64)?;
        writer.write_bits(2, self.interleave_type as u64)?;
        writer.write_bits(3, self.bit_stuffing as u64)?;
        writer.write_bits(3, self.number_of_concatenated_frame as u64)?;
        for item in &self.predefined_sets {
            item.encode_bits(writer)?;
        }
        writer.write_bit(self.header_protection);
        if let Some(header_rate) = self.header_rate {
            writer.write_bits(5, header_rate as u64)?;
        }
        if let Some(header_crclen) = self.header_crclen {
            writer.write_bits(5, header_crclen as u64)?;
        }
        Ok(())
    }
}

impl BitEncode for PredefinedSet {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(6, self.class.len() as u64)?;
        for item in &self.class {
            item.encode_bits(writer)?;
        }
        if let Some(order) = self.class_output_order.as_ref() {
            writer.write_bit(true);
            for &item in order {
                writer.write_bits(6, item as u64)?;
            }
        } else {
            writer.write_bit(false);
        }
        Ok(())
    }
}

impl BitEncode for PredefinedSetClass {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.length_escape);
        writer.write_bit(self.rate_escape);
        writer.write_bit(self.crclen_escape);
        if let Some(flag) = self.concatenate_flag {
            writer.write_bit(flag);
        }
        writer.write_bits(2, self.fec_type as u64)?;
        if let Some(flag) = self.termination_switch {
            writer.write_bit(flag);
        }
        if let Some(interleave) = self.interleave_switch {
            writer.write_bits(2, interleave as u64)?;
        }
        writer.write_bit(self.class_optional);
        if let Some(num_bits_for_length) = self.number_of_bits_for_length {
            writer.write_bits(4, num_bits_for_length as u64)?;
        }
        if let Some(class_length) = self.class_length {
            writer.write_bits(16, class_length as u64)?;
        }
        if let Some(class_rate7) = self.class_rate_7bits {
            writer.write_bits(7, class_rate7 as u64)?;
        }
        if let Some(class_rate5) = self.class_rate_5bits {
            writer.write_bits(5, class_rate5 as u64)?;
        }
        if let Some(class_crclen) = self.class_crclen {
            writer.write_bits(5, class_crclen as u64)?;
        }
        Ok(())
    }
}
