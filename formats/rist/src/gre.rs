//! VSF TR-06-2 GRE-over-UDP packet syntax (`0x88B5` keepalive, `0x88B6` reduced-overhead RTP/RTCP, `0xCCE0` VSF).

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::errors::{RistFormatError, RistFormatResult};

pub const GRE_PROTO_KEEPALIVE: u16 = 0x88B5;
pub const GRE_PROTO_REDUCED_OVERHEAD: u16 = 0x88B6;
pub const GRE_PROTO_VSF: u16 = 0xCCE0;
pub const GRE_PROTO_IPV4: u16 = 0x0800;
pub const DEFAULT_KEEPALIVE_BODY: &[u8; 8] = &[0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x25, 0x20];

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rist_gre_packet")]
#[wire_scope(flags_and_version)]
#[wire_transient(resv0)]
#[wire_transient(resv1)]
#[wire_transient(version)]
#[wire_transient(checksum_resv)]
pub struct GrePacket {
    pub has_checksum: bool,
    pub has_key: bool,
    pub has_seq: bool,
    #[wire(hex)]
    pub protocol_type: u16,
    #[wire(hex)]
    pub checksum: Option<u16>,
    #[wire(hex)]
    pub key: Option<u32>,
    pub sequence_number: Option<u32>,
    pub payload: Bytes,
}

impl GrePacket {
    pub fn reduced_overhead(src_port: u16, dst_port: u16, body: &[u8]) -> Self {
        let mut payload = Vec::with_capacity(4 + body.len());
        payload.extend_from_slice(&src_port.to_be_bytes());
        payload.extend_from_slice(&dst_port.to_be_bytes());
        payload.extend_from_slice(body);
        Self {
            has_checksum: false,
            has_key: false,
            has_seq: false,
            protocol_type: GRE_PROTO_REDUCED_OVERHEAD,
            checksum: None,
            key: None,
            sequence_number: None,
            payload: Bytes::from(payload),
        }
    }

    pub fn keepalive(body: Bytes) -> Self {
        Self {
            has_checksum: false,
            has_key: false,
            has_seq: false,
            protocol_type: GRE_PROTO_KEEPALIVE,
            checksum: None,
            key: None,
            sequence_number: None,
            payload: body,
        }
    }

    /// Return `true` for legacy `0x88B5` keepalives and VSF `0xCCE0` subtype `0x8000` keepalives.
    pub fn is_keepalive(&self) -> bool {
        if self.protocol_type == GRE_PROTO_KEEPALIVE {
            return true;
        }
        self.protocol_type == GRE_PROTO_VSF
            && self.payload.len() >= 4
            && (u16::from_be_bytes([self.payload[2], self.payload[3]]) & 0x8000) != 0
    }

    /// For `0x88B6` reduced-overhead and `0xCCE0` VSF subtype `0x0000` frames,
    /// split `(src_port, dst_port, inner_rtp_or_rtcp)`.
    pub fn split_reduced_overhead(&self) -> Option<(u16, u16, Bytes)> {
        if self.protocol_type == GRE_PROTO_REDUCED_OVERHEAD && self.payload.len() >= 4 {
            let src_port = u16::from_be_bytes([self.payload[0], self.payload[1]]);
            let dst_port = u16::from_be_bytes([self.payload[2], self.payload[3]]);
            return Some((src_port, dst_port, self.payload.slice(4..)));
        }
        if self.protocol_type == GRE_PROTO_VSF
            && self.payload.len() >= 8
            && self.payload[0..4] == [0, 0, 0, 0]
        {
            let src_port = u16::from_be_bytes([self.payload[4], self.payload[5]]);
            let dst_port = u16::from_be_bytes([self.payload[6], self.payload[7]]);
            return Some((src_port, dst_port, self.payload.slice(8..)));
        }
        None
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        let (has_checksum, has_key, has_seq) =
            cursor.msb_fields::<2, _, _, _, _>(Self::F.flags_and_version, |bc| {
                let c = bc.bit(Self::F.has_checksum)?;
                let _r0 = bc.bit(Self::F.resv0)?;
                let k = bc.bit(Self::F.has_key)?;
                let s = bc.bit(Self::F.has_seq)?;
                let _r1 = bc.u16_bits(Self::F.resv1, 9)?;
                let _ver = bc.try_map_bits(Self::F.version, 3, |raw| {
                    if raw != 0 {
                        Err(RistFormatError::InvalidGre("unsupported GRE version"))
                    } else {
                        Ok(0u8)
                    }
                })?;
                Ok::<_, RistFormatError>((c, k, s))
            })?;
        let protocol_type = cursor.u16_be(Self::F.protocol_type)?;
        let checksum = if has_checksum {
            let csum = cursor.u16_be(Self::F.checksum)?;
            let _ = cursor.u16_be(Self::F.checksum_resv)?;
            Some(csum)
        } else {
            None
        };
        let key = if has_key {
            Some(cursor.u32_be(Self::F.key)?)
        } else {
            None
        };
        let sequence_number = if has_seq {
            Some(cursor.u32_be(Self::F.sequence_number)?)
        } else {
            None
        };
        let len = cursor.remaining();
        let payload = cursor.bytes(Self::F.payload, len)?;
        Ok(Self {
            has_checksum,
            has_key,
            has_seq,
            protocol_type,
            checksum,
            key,
            sequence_number,
            payload,
        })
    }
}

impl WireInspect for GrePacket {
    type Error = RistFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for GrePacket {
    type Error = RistFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for GrePacket {
    type Error = RistFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> RistFormatResult<()> {
        let c = self.has_checksum || self.checksum.is_some();
        let k = self.has_key || self.key.is_some();
        let s = self.has_seq || self.sequence_number.is_some();
        let flags = (u16::from(c) << 15) | (u16::from(k) << 13) | (u16::from(s) << 12);
        writer.write_u16_be(flags);
        writer.write_u16_be(self.protocol_type);
        if c {
            writer.write_u16_be(self.checksum.unwrap_or(0));
            writer.write_u16_be(0);
        }
        if k {
            writer.write_u32_be(self.key.unwrap_or(0));
        }
        if s {
            writer.write_u32_be(self.sequence_number.unwrap_or(0));
        }
        writer.write_slice(&self.payload);
        Ok(())
    }
}
