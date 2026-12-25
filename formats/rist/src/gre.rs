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

/// GRE-over-UDP encapsulation packet for RIST Main Profile.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "rist_gre_packet",
    spec = media_standards::VSF_TR_06_2,
    reference(spec = media_standards::RFC2784, role = informative),
    reference(spec = media_standards::RFC2890, role = informative)
)]
#[wire_scope(
    flags_and_version,
    doc = "GRE header flag bits, reserved bits, and 3-bit version."
)]
#[wire_scope(
    vsf_header,
    doc = "VSF extension type and subtype words for protocol type 0xCCE0."
)]
#[wire_scope(
    reduced_overhead,
    doc = "Reduced-overhead inner UDP source and destination ports."
)]
#[wire_transient(resv0, doc = "Reserved bit following the checksum-present flag.")]
#[wire_transient(resv1, doc = "Nine reserved header bits preceding the version field.")]
#[wire_transient(version, doc = "Three-bit GRE version number (0 for standard GRE).")]
#[wire_transient(
    checksum_resv,
    doc = "Reserved 16-bit word following the GRE checksum."
)]
pub struct GrePacket {
    /// Indicates whether the optional checksum word is present.
    pub has_checksum: bool,
    /// Indicates whether the optional 32-bit key field is present.
    pub has_key: bool,
    /// Indicates whether the optional 32-bit sequence number field is present.
    pub has_seq: bool,
    /// EtherType identifying the encapsulated payload or RIST extension.
    #[wire(hex)]
    pub protocol_type: u16,
    /// Optional ones-complement checksum over the GRE header and payload.
    #[wire(hex)]
    pub checksum: Option<u16>,
    /// Optional 32-bit GRE tunnel key.
    #[wire(hex)]
    pub key: Option<u32>,
    /// Optional 32-bit GRE packet sequence number.
    pub sequence_number: Option<u32>,
    /// VSF protocol type word present when `protocol_type` is `0xCCE0`.
    #[wire(hex)]
    pub vsf_type: Option<u16>,
    /// VSF protocol subtype word present when `protocol_type` is `0xCCE0`.
    #[wire(hex)]
    pub vsf_subtype: Option<u16>,
    /// Reduced-overhead inner UDP source port.
    pub src_port: Option<u16>,
    /// Reduced-overhead inner UDP destination port.
    pub dst_port: Option<u16>,
    /// Encapsulated packet payload bytes following the GRE and subheaders.
    pub payload: Bytes,
}

impl GrePacket {
    pub fn reduced_overhead(src_port: u16, dst_port: u16, body: &[u8]) -> Self {
        Self {
            has_checksum: false,
            has_key: false,
            has_seq: false,
            protocol_type: GRE_PROTO_REDUCED_OVERHEAD,
            checksum: None,
            key: None,
            sequence_number: None,
            vsf_type: None,
            vsf_subtype: None,
            src_port: Some(src_port),
            dst_port: Some(dst_port),
            payload: Bytes::copy_from_slice(body),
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
            vsf_type: None,
            vsf_subtype: None,
            src_port: None,
            dst_port: None,
            payload: body,
        }
    }

    /// Return `true` for legacy `0x88B5` keepalives and VSF `0xCCE0` subtype `0x8000` keepalives.
    pub fn is_keepalive(&self) -> bool {
        if self.protocol_type == GRE_PROTO_KEEPALIVE {
            return true;
        }
        self.protocol_type == GRE_PROTO_VSF && self.vsf_subtype.is_some_and(|st| (st & 0x8000) != 0)
    }

    /// For `0x88B6` reduced-overhead and `0xCCE0` VSF subtype `0x0000` frames,
    /// return `(src_port, dst_port, inner_rtp_or_rtcp)`.
    pub fn split_reduced_overhead(&self) -> Option<(u16, u16, Bytes)> {
        if let (Some(src_port), Some(dst_port)) = (self.src_port, self.dst_port) {
            return Some((src_port, dst_port, self.payload.clone()));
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
        let (vsf_type, vsf_subtype, src_port, dst_port) = match protocol_type {
            GRE_PROTO_REDUCED_OVERHEAD => {
                if cursor.remaining() < 4 {
                    return Err(RistFormatError::InvalidGre(
                        "reduced-overhead GRE packet missing port header",
                    ));
                }
                let (s, d) = cursor.scope(Self::F.reduced_overhead, |c| {
                    Ok::<_, RistFormatError>((
                        c.u16_be(Self::F.src_port)?,
                        c.u16_be(Self::F.dst_port)?,
                    ))
                })?;
                (None, None, Some(s), Some(d))
            }
            GRE_PROTO_VSF => {
                if cursor.remaining() < 4 {
                    return Err(RistFormatError::InvalidGre(
                        "VSF GRE packet missing subheader",
                    ));
                }
                let (vt, vs) = cursor.scope(Self::F.vsf_header, |c| {
                    Ok::<_, RistFormatError>((
                        c.u16_be(Self::F.vsf_type)?,
                        c.u16_be(Self::F.vsf_subtype)?,
                    ))
                })?;
                if vt == 0 && vs == 0 {
                    if cursor.remaining() < 4 {
                        return Err(RistFormatError::InvalidGre(
                            "VSF reduced-overhead GRE packet missing port header",
                        ));
                    }
                    let (s, d) = cursor.scope(Self::F.reduced_overhead, |c| {
                        Ok::<_, RistFormatError>((
                            c.u16_be(Self::F.src_port)?,
                            c.u16_be(Self::F.dst_port)?,
                        ))
                    })?;
                    (Some(vt), Some(vs), Some(s), Some(d))
                } else {
                    (Some(vt), Some(vs), None, None)
                }
            }
            _ => (None, None, None, None),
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
            vsf_type,
            vsf_subtype,
            src_port,
            dst_port,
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
        writer.transaction(|w| {
            let c = self.has_checksum || self.checksum.is_some();
            let k = self.has_key || self.key.is_some();
            let s = self.has_seq || self.sequence_number.is_some();
            let flags = (u16::from(c) << 15) | (u16::from(k) << 13) | (u16::from(s) << 12);
            w.write_u16_be(flags);
            w.write_u16_be(self.protocol_type);
            if c {
                w.write_u16_be(self.checksum.unwrap_or(0));
                w.write_u16_be(0);
            }
            if k {
                w.write_u32_be(self.key.unwrap_or(0));
            }
            if s {
                w.write_u32_be(self.sequence_number.unwrap_or(0));
            }
            match self.protocol_type {
                GRE_PROTO_REDUCED_OVERHEAD => {
                    let (Some(src), Some(dst)) = (self.src_port, self.dst_port) else {
                        return Err(RistFormatError::InvalidGre(
                            "reduced-overhead GRE packet requires src_port and dst_port",
                        ));
                    };
                    w.write_u16_be(src);
                    w.write_u16_be(dst);
                }
                GRE_PROTO_VSF => {
                    let (Some(vt), Some(vs)) = (self.vsf_type, self.vsf_subtype) else {
                        return Err(RistFormatError::InvalidGre(
                            "VSF GRE packet requires vsf_type and vsf_subtype",
                        ));
                    };
                    w.write_u16_be(vt);
                    w.write_u16_be(vs);
                    if vt == 0 && vs == 0 {
                        let (Some(src), Some(dst)) = (self.src_port, self.dst_port) else {
                            return Err(RistFormatError::InvalidGre(
                                "VSF reduced-overhead GRE packet requires src_port and dst_port",
                            ));
                        };
                        w.write_u16_be(src);
                        w.write_u16_be(dst);
                    }
                }
                _ => {}
            }
            w.write_slice(&self.payload);
            Ok(())
        })
    }
}
