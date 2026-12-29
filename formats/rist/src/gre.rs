//! VSF TR-06-2 GRE-over-UDP packet syntax (`0x88B5` keepalive, `0x88B6` reduced-overhead RTP/RTCP, `0xCCE0` VSF).

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::errors::{RistFormatError, RistFormatResult};

pub const GRE_PROTO_KEEPALIVE: u16 = 0x88B5;
pub const GRE_PROTO_REDUCED_OVERHEAD: u16 = 0x88B6;
pub const GRE_PROTO_VSF: u16 = 0xCCE0;
pub const GRE_PROTO_IPV4: u16 = 0x0800;
pub const VSF_TYPE_RIST: u16 = 0x0000;
pub const VSF_RIST_SUBTYPE_REDUCED_OVERHEAD: u16 = 0x0000;
pub const VSF_RIST_SUBTYPE_KEEPALIVE: u16 = 0x8000;
pub const VSF_RIST_SUBTYPE_FUTURE_NONCE_ANNOUNCEMENT: u16 = 0x8001;
pub const DEFAULT_KEEPALIVE_BODY: &[u8; 8] = &[0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x25, 0x20];

/// TR-06-2:2023 §5.1 RIST versions understood by this receiver.
/// RV=3 and RV=4 use the 2022 packet format but retain their wire codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum RistVersion {
    Tr2020 = 0b000,
    Tr2021 = 0b001,
    Tr2022 = 0b010,
    Compatible3 = 0b011,
    Compatible4 = 0b100,
}

impl TryFrom<u8> for RistVersion {
    type Error = RistFormatError;

    fn try_from(raw: u8) -> RistFormatResult<Self> {
        match raw {
            0b000 => Ok(Self::Tr2020),
            0b001 => Ok(Self::Tr2021),
            0b010 => Ok(Self::Tr2022),
            0b011 => Ok(Self::Compatible3),
            0b100 => Ok(Self::Compatible4),
            _ => Err(RistFormatError::InvalidGre("unsupported RIST version")),
        }
    }
}

impl From<RistVersion> for u8 {
    fn from(version: RistVersion) -> Self {
        version as u8
    }
}

/// TR-06-2:2023 §5.2 assigns the high bit to the control range. Only
/// the complete VSF type/subtype pair identifies the packet format.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PayloadKind {
    ReducedOverhead,
    KeepAlive,
    FutureNonceAnnouncement,
    Other,
}

impl PayloadKind {
    fn classify(protocol: u16, vsf_type: Option<u16>, vsf_subtype: Option<u16>) -> Self {
        match (protocol, vsf_type, vsf_subtype) {
            (GRE_PROTO_REDUCED_OVERHEAD, None, None)
            | (GRE_PROTO_VSF, Some(VSF_TYPE_RIST), Some(VSF_RIST_SUBTYPE_REDUCED_OVERHEAD)) => {
                Self::ReducedOverhead
            }
            (GRE_PROTO_KEEPALIVE, None, None)
            | (GRE_PROTO_VSF, Some(VSF_TYPE_RIST), Some(VSF_RIST_SUBTYPE_KEEPALIVE)) => {
                Self::KeepAlive
            }
            (
                GRE_PROTO_VSF,
                Some(VSF_TYPE_RIST),
                Some(VSF_RIST_SUBTYPE_FUTURE_NONCE_ANNOUNCEMENT),
            ) => Self::FutureNonceAnnouncement,
            _ => Self::Other,
        }
    }
}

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
    doc = "GRE flags, RIST profile bits, reserved bits and three-bit GRE version."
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
#[wire_transient(
    resv1,
    semantics = "5.1",
    doc = "Five reserved GRE bits preceding H and RV."
)]
#[wire_transient(version, doc = "GRE version zero, distinct from the RIST version.")]
#[wire_transient(
    checksum_resv,
    doc = "Reserved 16-bit word following the GRE checksum."
)]
#[wire_transient(
    has_checksum,
    doc = "Indicates whether the optional checksum word is present."
)]
#[wire_transient(
    has_key,
    doc = "Indicates whether the optional 32-bit key field is present."
)]
#[wire_transient(
    has_seq,
    doc = "Indicates whether the optional 32-bit sequence number field is present."
)]
pub struct GrePacket {
    /// Raw H flag selecting 128-bit (0) or 256-bit (1) keys for PSK with nonzero RV.
    #[wire(
        domain = Code, semantics = "5.1",
        note = "With RV zero or outside PSK mode, send zero and ignore the received bit."
    )]
    pub h: bool,
    /// Three-bit RIST version (RV) carried in GRE bits 10–12.
    #[wire(
        domain = Code, semantics = "5.1", constraint = "5.2",
        note = "Senders using the VSF EtherType must not set RV to zero or one."
    )]
    pub rv: RistVersion,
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
    /// Legacy reduced-overhead encapsulation for peers predating the VSF EtherType.
    pub fn reduced_overhead(src_port: u16, dst_port: u16, body: &[u8]) -> Self {
        Self {
            h: false,
            rv: RistVersion::Tr2020,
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

    /// Legacy Keep-Alive encapsulation for peers predating the VSF EtherType.
    pub fn keepalive(body: Bytes) -> Self {
        Self {
            h: false,
            rv: RistVersion::Tr2020,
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

    fn payload_kind(&self) -> PayloadKind {
        PayloadKind::classify(self.protocol_type, self.vsf_type, self.vsf_subtype)
    }

    /// Recognize the two Keep-Alive encapsulations in TR-06-2:2023 §5.6.3.
    pub fn is_keepalive(&self) -> bool {
        self.payload_kind() == PayloadKind::KeepAlive
    }

    /// Extract the inner UDP payload only for the two §5.3.2 encapsulations.
    pub fn split_reduced_overhead(&self) -> Option<(u16, u16, Bytes)> {
        if self.payload_kind() != PayloadKind::ReducedOverhead {
            return None;
        }
        Some((self.src_port?, self.dst_port?, self.payload.clone()))
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> RistFormatResult<Self> {
        let (has_checksum, has_key, has_seq, h, rv) =
            cursor.msb_fields::<2, _, _, _, _>(Self::F.flags_and_version, |bc| {
                let c = bc.bit(Self::F.has_checksum)?;
                let _r0 = bc.bit(Self::F.resv0)?;
                let k = bc.bit(Self::F.has_key)?;
                let s = bc.bit(Self::F.has_seq)?;
                let _r1 = bc.u8_bits(Self::F.resv1, 5)?;
                let h = bc.bit(Self::F.h)?;
                let rv = bc.try_map_bits(Self::F.rv, 3, |raw| RistVersion::try_from(raw as u8))?;
                let _ver = bc.try_map_bits(Self::F.version, 3, |raw| {
                    if raw != 0 {
                        Err(RistFormatError::InvalidGre("unsupported GRE version"))
                    } else {
                        Ok(0u8)
                    }
                })?;
                Ok::<_, RistFormatError>((c, k, s, h, rv))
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
        let (vsf_type, vsf_subtype) = if protocol_type == GRE_PROTO_VSF {
            if cursor.remaining() < 4 {
                return Err(RistFormatError::InvalidGre(
                    "VSF GRE packet missing subheader",
                ));
            }
            cursor.scope(Self::F.vsf_header, |c| {
                Ok::<_, RistFormatError>((
                    Some(c.u16_be(Self::F.vsf_type)?),
                    Some(c.u16_be(Self::F.vsf_subtype)?),
                ))
            })?
        } else {
            (None, None)
        };
        let kind = PayloadKind::classify(protocol_type, vsf_type, vsf_subtype);
        let (src_port, dst_port) = if kind == PayloadKind::ReducedOverhead {
            if cursor.remaining() < 4 {
                return Err(RistFormatError::InvalidGre(
                    "reduced-overhead GRE packet missing port header",
                ));
            }
            cursor.scope(Self::F.reduced_overhead, |c| {
                Ok::<_, RistFormatError>((
                    Some(c.u16_be(Self::F.src_port)?),
                    Some(c.u16_be(Self::F.dst_port)?),
                ))
            })?
        } else {
            (None, None)
        };
        let len = cursor.remaining();
        let payload = cursor.bytes(Self::F.payload, len)?;
        Ok(Self {
            h,
            rv,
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

    /// Transmit without PSK. Preserve the observed RV and reject combinations
    /// that a sender cannot emit instead of silently rewriting a captured header.
    fn encode(&self, writer: &mut ByteWriter<'_>) -> RistFormatResult<()> {
        writer.transaction(|w| {
            if self.h {
                return Err(RistFormatError::InvalidGre("H must be zero without PSK"));
            }
            if self.protocol_type == GRE_PROTO_VSF
                && matches!(self.rv, RistVersion::Tr2020 | RistVersion::Tr2021)
            {
                return Err(RistFormatError::InvalidGre(
                    "VSF encapsulation requires RIST version 2 or later",
                ));
            }
            let flags = (u16::from(self.checksum.is_some()) << 15)
                | (u16::from(self.key.is_some()) << 13)
                | (u16::from(self.sequence_number.is_some()) << 12)
                | (u16::from(u8::from(self.rv)) << 3);
            w.write_u16_be(flags);
            w.write_u16_be(self.protocol_type);
            if let Some(value) = self.checksum {
                w.write_u16_be(value);
                w.write_u16_be(0);
            }
            if let Some(value) = self.key {
                w.write_u32_be(value);
            }
            if let Some(value) = self.sequence_number {
                w.write_u32_be(value);
            }
            if self.protocol_type == GRE_PROTO_VSF {
                let (Some(vt), Some(vs)) = (self.vsf_type, self.vsf_subtype) else {
                    return Err(RistFormatError::InvalidGre(
                        "VSF GRE packet requires vsf_type and vsf_subtype",
                    ));
                };
                w.write_u16_be(vt);
                w.write_u16_be(vs);
            } else if self.vsf_type.is_some() || self.vsf_subtype.is_some() {
                return Err(RistFormatError::InvalidGre("unexpected VSF subheader"));
            }
            if self.payload_kind() == PayloadKind::ReducedOverhead {
                let (Some(src), Some(dst)) = (self.src_port, self.dst_port) else {
                    return Err(RistFormatError::InvalidGre(
                        "reduced-overhead GRE packet requires src_port and dst_port",
                    ));
                };
                w.write_u16_be(src);
                w.write_u16_be(dst);
            } else if self.src_port.is_some() || self.dst_port.is_some() {
                return Err(RistFormatError::InvalidGre(
                    "unexpected reduced-overhead ports",
                ));
            }
            w.write_slice(&self.payload);
            Ok(())
        })
    }
}
