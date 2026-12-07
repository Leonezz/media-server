use wire_codec::{BitDecodeWith, BitRead};

use crate::errors::AACCodecError;

use super::SSCSpecificConfig;

impl BitDecodeWith<u8> for SSCSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        channel_configuration: u8,
    ) -> Result<Self, Self::Error> {
        let decoder_level = reader.read_u8(2)?;
        let update_rate = reader.read_u8(4)?;
        let synthesis_method = reader.read_u8(2)?;
        let (mode_ext, reserved) = if channel_configuration != 1 {
            let mode_ext = reader.read_u8(2)?;
            let reserved = if channel_configuration == 2 && mode_ext == 1 {
                Some(reader.read_u8(2)?)
            } else {
                None
            };
            (Some(mode_ext), reserved)
        } else {
            (None, None)
        };
        Ok(Self {
            decoder_level,
            update_rate,
            synthesis_method,
            mode_ext,
            reserved,
        })
    }
}
