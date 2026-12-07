use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::CelpSpecificConfig;

impl BitEncode for CelpSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if let Some(celp_header) = self.celp_header.as_ref() {
            writer.write_bit(true);
            celp_header.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
            if let Some(celp_bwsenh_header) = self.celp_bwsenh_header {
                writer.write_bit(true);
                celp_bwsenh_header.encode_bits(writer)?;
            } else {
                writer.write_bit(false);
                writer.write_bits(2, self.celp_brs_id.unwrap_or(0) as u64)?;
            }
        }
        Ok(())
    }
}
