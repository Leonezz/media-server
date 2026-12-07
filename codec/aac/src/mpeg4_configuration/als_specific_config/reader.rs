use wire_codec::{BitDecode, BitRead};

use crate::errors::AACCodecError;

use super::{ALSSpecificConfig, AuxData};

#[inline]
pub(super) fn als_chan_pos_bits(channels: u16) -> u32 {
    let total = (channels as u32) + 1;
    if total <= 1 {
        1
    } else {
        u32::BITS - (total - 1).leading_zeros()
    }
}

impl BitDecode for AuxData {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let aux_size = reader.read_u32(32)?;
        let aux_data = reader.read_bytes_vec(aux_size as usize)?;
        Ok(Self { aux_size, aux_data })
    }
}

impl BitDecode for ALSSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let mut bits_read: usize = 0;
        let als_id = reader.read_u32(32)?;
        bits_read += 32;
        let samp_freq = reader.read_u32(32)?;
        bits_read += 32;
        let samples = reader.read_u32(32)?;
        bits_read += 32;
        let channels = reader.read_u16(16)?;
        bits_read += 16;
        let file_type = reader.read_u8(3)?;
        bits_read += 3;
        let resolution = reader.read_u8(3)?;
        bits_read += 3;
        let floating = reader.read_bit()?;
        bits_read += 1;
        let msb_first = reader.read_bit()?;
        bits_read += 1;
        let frame_length = reader.read_u16(16)?;
        bits_read += 16;
        let random_access = reader.read_u8(8)?;
        bits_read += 8;
        let ra_flag = reader.read_u8(2)?;
        bits_read += 2;
        let adapt_order = reader.read_bit()?;
        bits_read += 1;
        let coef_table = reader.read_u8(2)?;
        bits_read += 2;
        let long_term_prediction = reader.read_bit()?;
        bits_read += 1;
        let max_order = reader.read_u16(10)?;
        bits_read += 10;
        let block_switching = reader.read_u8(2)?;
        bits_read += 2;
        let bgmc_mode = reader.read_bit()?;
        bits_read += 1;
        let sb_part = reader.read_bit()?;
        bits_read += 1;
        let joint_stereo = reader.read_bit()?;
        bits_read += 1;
        let mc_coding = reader.read_bit()?;
        bits_read += 1;
        let chan_config = reader.read_bit()?;
        bits_read += 1;
        let chan_sort = reader.read_bit()?;
        bits_read += 1;
        let crc_enabled = reader.read_bit()?;
        bits_read += 1;
        let rlslms = reader.read_bit()?;
        bits_read += 1;
        let reserved = reader.read_u8(5)?;
        bits_read += 5;
        let aux_data_enabled = reader.read_bit()?;
        bits_read += 1;
        let chan_config_info = if chan_config {
            bits_read += 16;
            Some(reader.read_u16(16)?)
        } else {
            None
        };
        let chan_pos = if chan_sort {
            let bits_cnt = als_chan_pos_bits(channels);
            let mut pos = Vec::with_capacity((channels as usize) + 1);
            for _ in 0..=channels {
                pos.push(reader.read_u16(bits_cnt)?);
            }
            bits_read += pos.len() * (bits_cnt as usize);
            Some(pos)
        } else {
            None
        };
        let align_bits = ((8 - (bits_read % 8)) % 8) as u32;
        let byte_align = if align_bits > 0 {
            reader.read_u8(align_bits)?
        } else {
            0
        };
        let header_size = reader.read_u32(32)?;
        let trailer_size = reader.read_u32(32)?;
        let orig_header = reader.read_bytes_vec(header_size as usize)?;
        let orig_trailer = reader.read_bytes_vec(trailer_size as usize)?;
        let crc = if crc_enabled {
            Some(reader.read_u32(32)?)
        } else {
            None
        };
        let ra_unit_size = if ra_flag == 2 && random_access > 0 {
            let cnt = samples.saturating_sub(1) / ((frame_length as u32) + 1) + 1;
            let mut unit_size = Vec::with_capacity(cnt as usize);
            for _ in 0..cnt {
                unit_size.push(reader.read_u32(32)?);
            }
            Some(unit_size)
        } else {
            None
        };
        let aux_data = if aux_data_enabled {
            Some(AuxData::decode_bits(reader)?)
        } else {
            None
        };
        Ok(Self {
            als_id,
            samp_freq,
            samples,
            channels,
            file_type,
            resolution,
            floating,
            msb_first,
            frame_length,
            random_access,
            ra_flag,
            adapt_order,
            coef_table,
            long_term_prediction,
            max_order,
            block_switching,
            bgmc_mode,
            sb_part,
            joint_stereo,
            mc_coding,
            chan_config,
            chan_sort,
            crc_enabled,
            rlslms,
            reserved,
            aux_data_enabled,
            chan_config_info,
            chan_pos,
            byte_align,
            header_size,
            trailer_size,
            orig_header,
            orig_trailer,
            crc,
            ra_unit_size,
            aux_data,
        })
    }
}
