use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{ALSSpecificConfig, AuxData, reader::als_chan_pos_bits};

impl BitEncode for AuxData {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(32, self.aux_size as u64)?;
        writer.write_bytes(&self.aux_data)?;
        Ok(())
    }
}

impl BitEncode for ALSSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let mut len_write: usize = 0;
        writer.write_bits(32, self.als_id as u64)?;
        len_write += 32;
        writer.write_bits(32, self.samp_freq as u64)?;
        len_write += 32;
        writer.write_bits(32, self.samples as u64)?;
        len_write += 32;
        writer.write_bits(16, self.channels as u64)?;
        len_write += 16;
        writer.write_bits(3, self.file_type as u64)?;
        len_write += 3;
        writer.write_bits(3, self.resolution as u64)?;
        len_write += 3;
        writer.write_bit(self.floating);
        len_write += 1;
        writer.write_bit(self.msb_first);
        len_write += 1;
        writer.write_bits(16, self.frame_length as u64)?;
        len_write += 16;
        writer.write_bits(8, self.random_access as u64)?;
        len_write += 8;
        writer.write_bits(2, self.ra_flag as u64)?;
        len_write += 2;
        writer.write_bit(self.adapt_order);
        len_write += 1;
        writer.write_bits(2, self.coef_table as u64)?;
        len_write += 2;
        writer.write_bit(self.long_term_prediction);
        len_write += 1;
        writer.write_bits(10, self.max_order as u64)?;
        len_write += 10;
        writer.write_bits(2, self.block_switching as u64)?;
        len_write += 2;
        writer.write_bit(self.bgmc_mode);
        len_write += 1;
        writer.write_bit(self.sb_part);
        len_write += 1;
        writer.write_bit(self.joint_stereo);
        len_write += 1;
        writer.write_bit(self.mc_coding);
        len_write += 1;
        writer.write_bit(self.chan_config);
        len_write += 1;
        writer.write_bit(self.chan_sort);
        len_write += 1;
        writer.write_bit(self.crc_enabled);
        len_write += 1;
        writer.write_bit(self.rlslms);
        len_write += 1;
        writer.write_bits(5, self.reserved as u64)?;
        len_write += 5;
        writer.write_bit(self.aux_data_enabled);
        len_write += 1;
        if let Some(info) = self.chan_config_info {
            writer.write_bits(16, info as u64)?;
            len_write += 16;
        }
        if let Some(chan_pos) = self.chan_pos.as_ref() {
            let chan_pos_bits = als_chan_pos_bits(self.channels);
            for &item in chan_pos {
                writer.write_bits(chan_pos_bits, item as u64)?;
            }
            len_write += chan_pos.len() * (chan_pos_bits as usize);
        }
        let to_align = ((8 - (len_write % 8)) % 8) as u32;
        if to_align > 0 {
            writer.write_bits(to_align, 0)?;
        }
        writer.write_bits(32, self.header_size as u64)?;
        writer.write_bits(32, self.trailer_size as u64)?;
        writer.write_bytes(&self.orig_header)?;
        writer.write_bytes(&self.orig_trailer)?;
        if let Some(crc) = self.crc {
            writer.write_bits(32, crc as u64)?;
        }
        if let Some(ra_unit_size) = self.ra_unit_size.as_ref() {
            for &item in ra_unit_size {
                writer.write_bits(32, item as u64)?;
            }
        }
        if let Some(aux_data) = self.aux_data.as_ref() {
            aux_data.encode_bits(writer)?;
        }
        Ok(())
    }
}
