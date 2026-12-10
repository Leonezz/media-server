use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect};

use super::{C0S0Packet, C1S1Packet, C2S2Packet, Version, errors::HandshakeError};

impl WireInspect for C0S0Packet {
    type Error = HandshakeError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let version = cursor.u8(Self::F.version)?;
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

impl WireDecode for C0S0Packet {
    type Error = HandshakeError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for C1S1Packet {
    type Error = HandshakeError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let time = cursor.u32_be(f.timestamp)?;
        let zero = cursor.u32_be(f.zeros)?;
        let buf = cursor.array::<1528>(f.random_bytes)?;
        Ok(C1S1Packet {
            timestamp: time::Duration::from_millis(time as u64),
            zeros: zero,
            random_bytes: buf,
        })
    }
}

impl WireDecode for C1S1Packet {
    type Error = HandshakeError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireInspect for C2S2Packet {
    type Error = HandshakeError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let time = cursor.u32_be(f.timestamp)?;
        let time2 = cursor.u32_be(f.timestamp2)?;
        let buf = cursor.array::<1528>(f.random_echo)?;
        Ok(C2S2Packet {
            timestamp: time::Duration::from_millis(time as u64),
            timestamp2: time::Duration::from_millis(time2 as u64),
            random_echo: buf,
        })
    }
}

impl WireDecode for C2S2Packet {
    type Error = HandshakeError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
