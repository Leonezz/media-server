use std::fmt;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::errors::{TurnMessageError, TurnMessageResult};

pub const TURN_CHANNEL_DATA_FIRST_BYTE_MIN: u8 = 0x40;
pub const TURN_CHANNEL_DATA_FIRST_BYTE_MAX: u8 = 0x4F;
pub const TURN_CHANNEL_DATA_HEADER_LEN: usize = 4;

//  0                   1                   2                   3
//  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |          Channel Number       |             Length            |
// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
// |                                                               |
// /                        Application Data                       /
// /                                                               /
// |                                                               |
// |                               +-------------------------------+
// |                               |
// +-------------------------------+
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelData {
    pub channel_number: u16,
    pub length: u16,
    pub application_data: Vec<u8>,
}

impl fmt::Display for ChannelData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "channel_number: 0x{:04x}, length: {}",
            self.channel_number, self.length
        )
    }
}

impl ChannelData {
    pub fn new(channel_number: u16, data: Vec<u8>) -> Self {
        let length = u16::try_from(data.len()).expect("channel data length exceeds u16::MAX");
        Self {
            channel_number,
            length,
            application_data: data,
        }
    }

    pub fn decode(raw: &[u8]) -> TurnMessageResult<Self> {
        Self::decode_from_slice(raw)
    }

    pub fn encode(&self) -> TurnMessageResult<tokio_util::bytes::Bytes> {
        self.encode_to_bytes()
    }
}

impl WireDecode for ChannelData {
    type Error = TurnMessageError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let first_byte = reader.peek_u8()?;
        if !(TURN_CHANNEL_DATA_FIRST_BYTE_MIN..=TURN_CHANNEL_DATA_FIRST_BYTE_MAX)
            .contains(&first_byte)
        {
            return Err(TurnMessageError::NotChannelData(first_byte));
        }
        let channel_number = reader.read_u16_be()?;
        let length = reader.read_u16_be()?;
        let application_data = reader.read_vec(length as usize)?;
        Ok(Self {
            channel_number,
            length,
            application_data,
        })
    }
}

impl WireEncode for ChannelData {
    type Error = TurnMessageError;

    fn encoded_size_hint(&self) -> usize {
        TURN_CHANNEL_DATA_HEADER_LEN + self.application_data.len()
    }

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let len = u16::try_from(self.application_data.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "channel data payload exceeds 65535 bytes",
            )
        })?;
        writer.write_u16_be(self.channel_number);
        writer.write_u16_be(len);
        writer.write_slice(&self.application_data);
        Ok(())
    }
}
