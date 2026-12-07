use wire_codec::{BitDecode, BitDecodeWith, BitRead};

use crate::{errors::AACCodecError, mpeg4_configuration::sbr_header::SbrHeader};

use super::{ELDEXT_TERM, ELDSpecificConfig, EldExtData, LdSbr, LdSbrHeader};

impl BitDecodeWith<u8> for ELDSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        channel_configuration: u8,
    ) -> Result<Self, Self::Error> {
        let frame_length_flag = reader.read_bit()?;
        let aac_section_data_resilience_flag = reader.read_bit()?;
        let aac_scalefactor_data_resilience_flag = reader.read_bit()?;
        let aac_spectral_data_resilience_flag = reader.read_bit()?;
        let ld_sbr_present_flag = reader.read_bit()?;
        let ld_sbr = if ld_sbr_present_flag {
            Some(LdSbr::decode_bits_with(reader, channel_configuration)?)
        } else {
            None
        };
        let mut eld_ext_data = Vec::new();
        loop {
            let eld_ext_type = reader.read_u8(4)?;
            if eld_ext_type == ELDEXT_TERM {
                break;
            }
            eld_ext_data.push(EldExtData::decode_bits_with(reader, eld_ext_type)?);
        }
        Ok(Self {
            frame_length_flag,
            aac_section_data_resilience_flag,
            aac_scalefactor_data_resilience_flag,
            aac_spectral_data_resilience_flag,
            ld_sbr_present_flag,
            ld_sbr,
            eld_ext_data,
        })
    }
}

impl BitDecodeWith<u8> for EldExtData {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        eld_ext_type: u8,
    ) -> Result<Self, Self::Error> {
        let mut eld_ext_len = reader.read_u32(4)?;
        if eld_ext_len == 15 {
            let ext_add = reader.read_u32(8)?;
            eld_ext_len += ext_add;
            if ext_add == 255 {
                eld_ext_len += reader.read_u32(16)?;
            }
        }
        let other_byte = reader.read_bytes_vec(eld_ext_len as usize)?;
        Ok(Self {
            eld_ext_type,
            other_byte,
        })
    }
}

impl BitDecodeWith<u8> for LdSbr {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        channel_configuration: u8,
    ) -> Result<Self, Self::Error> {
        let ld_sbr_sampling_rate = reader.read_bit()?;
        let ld_sbr_crc_flag = reader.read_bit()?;
        let ld_sbr_header = LdSbrHeader::decode_bits_with(reader, channel_configuration)?;
        Ok(Self {
            ld_sbr_sampling_rate,
            ld_sbr_crc_flag,
            ld_sbr_header,
        })
    }
}

impl BitDecodeWith<u8> for LdSbrHeader {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        channel_configuration: u8,
    ) -> Result<Self, Self::Error> {
        let num_sbr_header = match channel_configuration {
            1 | 2 => 1,
            3 => 2,
            4..=6 => 3,
            7 => 4,
            _ => 0,
        };
        let mut sbr_headers = Vec::with_capacity(num_sbr_header);
        for _ in 0..num_sbr_header {
            sbr_headers.push(SbrHeader::decode_bits(reader)?);
        }
        Ok(Self {
            num_sbr_header,
            sbr_headers,
        })
    }
}
