use wire_codec::{BitDecode, BitRead};

use crate::errors::AACCodecError;

use super::DSTSpecificConfig;

impl BitDecode for DSTSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let dsddst_coded = reader.read_bit()?;
        let n_channels = reader.read_u16(14)?;
        let reserved = reader.read_bit()?;
        Ok(Self {
            dsddst_coded,
            n_channels,
            reserved,
        })
    }
}
