use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode};

use super::{C0S0Packet, C1S1Packet, C2S2Packet, Version, errors::HandshakeError};

impl WireDecode for C0S0Packet {
    type Error = HandshakeError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let version = reader.read_u8()?;
        let version = match version {
            0 => Version::V0,
            1 => Version::V1,
            2 => Version::V2,
            3 => Version::V3,
            _ => return Err(HandshakeError::BadVersion(version)),
        };
        Ok(C0S0Packet { version })
    }
}

impl WireDecode for C1S1Packet {
    type Error = HandshakeError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let time = reader.read_u32_be()?;
        let zero = reader.read_u32_be()?;
        let buf = reader.read_array::<1528>()?;
        Ok(C1S1Packet {
            timestamp: time::Duration::from_millis(time as u64),
            _zeros: zero,
            random_bytes: buf,
        })
    }
}

impl WireDecode for C2S2Packet {
    type Error = HandshakeError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let time = reader.read_u32_be()?;
        let time2 = reader.read_u32_be()?;
        let buf = reader.read_array::<1528>()?;
        Ok(C2S2Packet {
            timestamp: time::Duration::from_millis(time as u64),
            timestamp2: time::Duration::from_millis(time2 as u64),
            random_echo: buf,
        })
    }
}
