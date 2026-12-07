use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{ELDEXT_TERM, ELDSpecificConfig, EldExtData, LdSbr, LdSbrHeader};

impl BitEncode for ELDSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.frame_length_flag);
        writer.write_bit(self.aac_section_data_resilience_flag);
        writer.write_bit(self.aac_scalefactor_data_resilience_flag);
        writer.write_bit(self.aac_spectral_data_resilience_flag);
        if let Some(ld_sbr) = self.ld_sbr.as_ref() {
            writer.write_bit(true);
            ld_sbr.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        for item in &self.eld_ext_data {
            item.encode_bits(writer)?;
        }
        writer.write_bits(4, ELDEXT_TERM as u64)?;
        Ok(())
    }
}

impl BitEncode for EldExtData {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(4, self.eld_ext_type as u64)?;
        let len = self.other_byte.len();
        if len < 15 {
            writer.write_bits(4, len as u64)?;
        } else if len < 255 + 15 {
            writer.write_bits(4, 15)?;
            writer.write_bits(8, (len - 15) as u64)?;
        } else {
            writer.write_bits(4, 15)?;
            writer.write_bits(8, 255)?;
            writer.write_bits(16, (len - 255 - 15) as u64)?;
        }
        writer.write_bytes(&self.other_byte)?;
        Ok(())
    }
}

impl BitEncode for LdSbr {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.ld_sbr_sampling_rate);
        writer.write_bit(self.ld_sbr_crc_flag);
        self.ld_sbr_header.encode_bits(writer)
    }
}

impl BitEncode for LdSbrHeader {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        for item in &self.sbr_headers {
            item.encode_bits(writer)?;
        }
        Ok(())
    }
}
