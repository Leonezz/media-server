use std::fmt;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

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
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "turn_channel_data", spec = media_standards::RFC8656, syntax = "12.4")]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Up to three bytes align ChannelData to a four-byte boundary. Alignment is required over TCP or TLS over TCP and optional over UDP."
)]
pub struct ChannelData {
    /// TURN channel number from 0x4000 through 0x4FFF identifying the peer binding for this payload.
    #[wire(domain = Identifier, hex)]
    pub channel_number: u16,
    /// Byte length of the application data, excluding the four-byte ChannelData header and any padding.
    #[wire(domain = Numeric, unit = "bytes")]
    pub length: u16,
    /// Raw application payload bytes of the length declared in the header, relayed over the bound channel.
    #[wire(domain = Opaque)]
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
        Self::decode_exact(raw)
    }

    pub fn encode(&self) -> TurnMessageResult<bytes::Bytes> {
        self.encode_to_bytes()
    }
}

impl WireInspect for ChannelData {
    type Error = TurnMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut first = [0u8; 1];
        if c.peek_up_to(&mut first) == 1
            && !(TURN_CHANNEL_DATA_FIRST_BYTE_MIN..=TURN_CHANNEL_DATA_FIRST_BYTE_MAX)
                .contains(&first[0])
        {
            return Err(TurnMessageError::NotChannelData(first[0]));
        }
        let channel_number = c.try_map_u16_be(f.channel_number, |ch| {
            let first_byte = (ch >> 8) as u8;
            if !(TURN_CHANNEL_DATA_FIRST_BYTE_MIN..=TURN_CHANNEL_DATA_FIRST_BYTE_MAX)
                .contains(&first_byte)
            {
                return Err(TurnMessageError::NotChannelData(first_byte));
            }
            Ok(ch)
        })?;
        let length = c.u16_be(f.length)?;
        let application_data = c.bytes(f.application_data, length as usize)?.to_vec();
        let pad = (4 - usize::from(length) % 4) % 4;
        if pad != 0 && c.remaining() >= pad {
            c.advance(f.padding, pad)?;
        }
        Ok(Self {
            channel_number,
            length,
            application_data,
        })
    }
}

impl WireDecode for ChannelData {
    type Error = TurnMessageError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_tcp_prefix_leaves_the_next_message_intact() {
        let bytes = [0x40, 1, 0, 1, 42, 0, 0, 0, 0x40, 2, 0, 0];
        let (first, rest) = ChannelData::decode_prefix(&bytes[..]).unwrap();
        let inspected = ChannelData::inspect_slice(&bytes[..8]);
        assert_eq!(inspected.parsed.unwrap(), first);
        for (path, domain) in [
            ("channel_number", wire_codec::ValueDomain::Identifier),
            ("length", wire_codec::ValueDomain::Numeric),
            ("application_data", wire_codec::ValueDomain::Opaque),
            ("padding", wire_codec::ValueDomain::Reserved),
        ] {
            let node = inspected.tree.find_by_path(path).unwrap();
            assert_eq!(node.desc.semantics.domain, Some(domain), "{path}");
        }
        assert_eq!(first.application_data, [42]);
        assert_eq!(
            ChannelData::decode_exact(rest).unwrap().channel_number,
            0x4002
        );
        assert_eq!(ChannelData::decode(&bytes[..5]).unwrap(), first);
    }

    #[test]
    fn non_channel_data_returns_not_channel_data_without_advancing() {
        assert!(matches!(
            ChannelData::decode(&[0x00]),
            Err(TurnMessageError::NotChannelData(0x00))
        ));

        let mut reader = ByteReader::from_slice(&[0x00, 0x01, 0x00, 0x00]);
        assert!(matches!(
            <ChannelData as WireDecode>::decode(&mut reader),
            Err(TurnMessageError::NotChannelData(0x00))
        ));
        assert_eq!(reader.remaining(), 4);
    }
}
