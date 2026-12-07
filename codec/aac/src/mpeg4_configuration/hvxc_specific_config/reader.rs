use wire_codec::{BitDecode, BitRead};

use crate::errors::AACCodecError;

use super::{HVXCConfig, HvxcSpecificConfig};

impl BitDecode for HVXCConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let hvxc_var_mode = reader.read_bit()?.into();
        let hvxc_rate_mode = reader.read_u8(2)?;
        let extension_flag = reader.read_bit()?;
        if extension_flag {
            return Err(AACCodecError::InvalidSyntax(
                "HVXCConfig extensionFlag == true is TBD in MPEG-4 Version 2",
            ));
        }
        Ok(Self {
            hvxc_var_mode,
            hvxc_rate_mode: hvxc_rate_mode.try_into()?,
            extension_flag,
        })
    }
}

impl BitDecode for HvxcSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let is_base_layer = reader.read_bit()?;
        let config = if is_base_layer {
            Some(HVXCConfig::decode_bits(reader)?)
        } else {
            None
        };
        Ok(Self {
            is_base_layer,
            config,
        })
    }
}
