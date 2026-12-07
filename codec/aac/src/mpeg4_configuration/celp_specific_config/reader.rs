use wire_codec::{BitDecode, BitRead};

use crate::{
    errors::AACCodecError,
    mpeg4_configuration::celp_header::{CelpBWSenhHeader, CelpHeader},
};

use super::CelpSpecificConfig;

impl BitDecode for CelpSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let is_base_layer = reader.read_bit()?;
        let celp_header = if is_base_layer {
            Some(CelpHeader::decode_bits(reader)?)
        } else {
            None
        };
        let is_bws_layer = if !is_base_layer {
            Some(reader.read_bit()?)
        } else {
            None
        };
        let celp_bwsenh_header = if is_bws_layer == Some(true) {
            Some(CelpBWSenhHeader::decode_bits(reader)?)
        } else {
            None
        };
        let celp_brs_id = if is_bws_layer == Some(false) {
            Some(reader.read_u8(2)?)
        } else {
            None
        };
        Ok(Self {
            is_base_layer,
            celp_header,
            is_bws_layer,
            celp_bwsenh_header,
            celp_brs_id,
        })
    }
}
