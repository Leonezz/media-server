use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect, WireSchema};

use super::{C0S0Packet, C1S1Packet, C2S2Packet, Version, errors::HandshakeError};

#[derive(WireSchema)]
#[wire(name = "rtmp_c0s0_packet")]
#[wire_transient(version)]
struct C0S0PacketSchema;

impl WireInspect for C0S0Packet {
    type Error = HandshakeError;
    const SCHEMA: &'static StructSchema = &C0S0PacketSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let version = cursor.u8(C0S0PacketSchema::F.version)?;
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

#[derive(WireSchema)]
#[wire(name = "rtmp_c1s1_packet")]
#[wire_transient(timestamp)]
#[wire_transient(zeros)]
#[wire_transient(random_bytes)]
struct C1S1PacketSchema;

impl WireInspect for C1S1Packet {
    type Error = HandshakeError;
    const SCHEMA: &'static StructSchema = &C1S1PacketSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &C1S1PacketSchema::F;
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

#[derive(WireSchema)]
#[wire(name = "rtmp_c2s2_packet")]
#[wire_transient(timestamp)]
#[wire_transient(timestamp2)]
#[wire_transient(random_echo)]
struct C2S2PacketSchema;

impl WireInspect for C2S2Packet {
    type Error = HandshakeError;
    const SCHEMA: &'static StructSchema = &C2S2PacketSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &C2S2PacketSchema::F;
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
