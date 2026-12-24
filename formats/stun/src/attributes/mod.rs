//! Extensible STUN Attribute TLV & `StunAttributeExt` trait.
//!
//! New STUN / ICE / TURN attributes only need to implement [`StunAttributeExt`]
//! without modifying `formats/stun` core types or requiring global registration.

pub mod rfc8445;
pub mod rfc8489;

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use tokio_util::bytes::{Buf, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{StunMessageError, StunMessageResult},
    header::{STUN_MAGIC_COOKIE, TransactionId},
};

pub const STUN_ATTRIBUTE_PADDING: usize = 4;

const FAMILY_IPV4: u8 = 0x01;
const FAMILY_IPV6: u8 = 0x02;

#[inline]
pub const fn padded_len(len: usize) -> usize {
    let rem = len % STUN_ATTRIBUTE_PADDING;
    if rem == 0 {
        len
    } else {
        len + (STUN_ATTRIBUTE_PADDING - rem)
    }
}

/// Single-layer extension trait for all STUN, ICE, and TURN attributes.
pub trait StunAttributeExt: Sized {
    const ATTR_TYPE: u16;

    fn decode_value(value: &[u8], tx_id: &TransactionId) -> StunMessageResult<Self>;
    fn encode_value(&self, tx_id: &TransactionId) -> StunMessageResult<Vec<u8>>;

    fn from_raw_attr(raw: &RawAttribute, tx_id: &TransactionId) -> StunMessageResult<Self> {
        if raw.attr_type != Self::ATTR_TYPE {
            return Err(StunMessageError::InvalidAttribute(format!(
                "expected attr type 0x{:04x}, got 0x{:04x}",
                Self::ATTR_TYPE,
                raw.attr_type
            )));
        }
        Self::decode_value(&raw.value, tx_id)
    }
}

/// Raw STUN Attribute TLV.
///
/// `value` stores the unpadded payload bytes; [`WireEncode`] writes `value.len()` as
/// the 16-bit Length field and appends 0-3 zero bytes to align on a 4-byte boundary.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stun_raw_attribute", spec = media_standards::RFC8489, syntax = "14")]
#[wire_transient(
    length,
    unit = "bytes",
    doc = "Byte length of the unpadded attribute value, excluding the 4-byte TLV header and alignment padding."
)]
#[wire_transient(
    padding,
    doc = "Up to three bytes align the next attribute to a four-byte boundary. YAMS preserves them for any subsequent integrity or fingerprint check."
)]
pub struct RawAttribute {
    /// 16-bit attribute type code (0x0000-0x7FFF comprehension-required, 0x8000-0xFFFF comprehension-optional).
    #[wire(hex)]
    pub attr_type: u16,
    /// Unpadded attribute payload bytes whose length is given by the TLV length field.
    pub value: Vec<u8>,
    // Padding is covered by MESSAGE-INTEGRITY and FINGERPRINT. Preserve all
    // received octets across framing, even when the sender did not zero them.
    #[wire(skip)]
    pub(crate) wire_padding: [u8; 3],
}

impl RawAttribute {
    pub(crate) fn encode_typed<A: StunAttributeExt>(
        attr: &A,
        tx_id: &TransactionId,
    ) -> StunMessageResult<Self> {
        Ok(Self {
            attr_type: A::ATTR_TYPE,
            value: attr.encode_value(tx_id)?,
            wire_padding: [0; 3],
        })
    }

    /// Account for the TLV header and padding before adding an attribute to a message.
    pub(crate) fn extend_body_len(current: u16, value_len: usize) -> StunMessageResult<u16> {
        let len = u16::try_from(value_len).map_err(|_| StunMessageError::MessageTooLong)?;
        let padded = len
            .checked_next_multiple_of(STUN_ATTRIBUTE_PADDING as u16)
            .ok_or(StunMessageError::MessageTooLong)?;
        current
            .checked_add(4)
            .and_then(|n| n.checked_add(padded))
            .ok_or(StunMessageError::MessageTooLong)
    }

    pub fn is_comprehension_required(&self) -> bool {
        self.attr_type <= 0x7FFF
    }

    #[inline]
    pub fn wire_len(&self) -> usize {
        4 + padded_len(self.value.len())
    }
}

impl fmt::Debug for RawAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RawAttribute(type=0x{:04x}, len={})",
            self.attr_type,
            self.value.len()
        )
    }
}

impl fmt::Display for RawAttribute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:04x}(len={})", self.attr_type, self.value.len())
    }
}

impl WireInspect for RawAttribute {
    type Error = StunMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let attr_type = c.u16_be(f.attr_type)?;
        let len = c.u16_be(f.length)? as usize;
        let value = c.bytes(f.value, len)?.to_vec();
        let pad = padded_len(len) - len;
        let mut wire_padding = [0; 3];
        if pad > 0 {
            wire_padding[..pad].copy_from_slice(&c.bytes(f.padding, pad)?);
        }
        Ok(Self {
            attr_type,
            value,
            wire_padding,
        })
    }
}

impl WireDecode for RawAttribute {
    type Error = StunMessageError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for RawAttribute {
    type Error = StunMessageError;

    fn encoded_size_hint(&self) -> usize {
        self.wire_len()
    }

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let len = u16::try_from(self.value.len()).map_err(|_| {
            StunMessageError::InvalidAttribute(format!(
                "attribute value too large: {}",
                self.value.len()
            ))
        })?;
        writer.write_u16_be(self.attr_type);
        writer.write_u16_be(len);
        writer.write_slice(&self.value);
        writer.write_slice(&self.wire_padding[..padded_len(self.value.len()) - self.value.len()]);
        Ok(())
    }
}

/// Shared RFC 8489 §14.1 address encoder (plain, non-XOR).
pub fn encode_socket_addr(addr: SocketAddr) -> StunMessageResult<Vec<u8>> {
    let mut buf = BytesMut::with_capacity(20);
    let mut writer = ByteWriter::new(&mut buf);
    writer.write_u8(0);
    match addr.ip() {
        IpAddr::V4(v4) => {
            writer.write_u8(FAMILY_IPV4);
            writer.write_u16_be(addr.port());
            writer.write_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            writer.write_u8(FAMILY_IPV6);
            writer.write_u16_be(addr.port());
            writer.write_slice(&v6.octets());
        }
    }
    Ok(buf.to_vec())
}

/// Shared RFC 8489 §14.1 address decoder (plain, non-XOR).
pub fn decode_socket_addr(value: &[u8]) -> StunMessageResult<SocketAddr> {
    if value.len() < 8 {
        return Err(StunMessageError::InvalidAttribute(
            "address attribute shorter than 8 bytes".to_string(),
        ));
    }
    let mut reader = ByteReader::from_slice(value);
    let _reserved = reader.read_u8()?;
    let family = reader.read_u8()?;
    let port = reader.read_u16_be()?;
    let ip = match family {
        FAMILY_IPV4 => IpAddr::V4(Ipv4Addr::from(reader.read_array::<4>()?)),
        FAMILY_IPV6 => {
            if value.len() < 20 {
                return Err(StunMessageError::InvalidAttribute(
                    "IPv6 address attribute must be 20 bytes".to_string(),
                ));
            }
            IpAddr::V6(Ipv6Addr::from(reader.read_array::<16>()?))
        }
        other => {
            return Err(StunMessageError::InvalidAttribute(format!(
                "unknown address family: 0x{:02x}",
                other
            )));
        }
    };
    Ok(SocketAddr::new(ip, port))
}

/// Shared RFC 8489 §14.2 XOR-encoded address helper (reused by TURN XOR-PEER / XOR-RELAYED).
pub fn encode_xor_socket_addr(
    addr: SocketAddr,
    tx_id: &TransactionId,
) -> StunMessageResult<Vec<u8>> {
    let mut buf = BytesMut::with_capacity(20);
    let mut writer = ByteWriter::new(&mut buf);
    writer.write_u8(0);
    let x_port = addr.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    match addr.ip() {
        IpAddr::V4(v4) => {
            writer.write_u8(FAMILY_IPV4);
            writer.write_u16_be(x_port);
            writer.write_u32_be(u32::from(v4) ^ STUN_MAGIC_COOKIE);
        }
        IpAddr::V6(v6) => {
            writer.write_u8(FAMILY_IPV6);
            writer.write_u16_be(x_port);
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(tx_id.as_bytes());
            let octets = v6.octets();
            for i in 0..16 {
                writer.write_u8(octets[i] ^ mask[i]);
            }
        }
    }
    Ok(buf.to_vec())
}

/// Shared RFC 8489 §14.2 XOR-decoded address helper (reused by TURN XOR-PEER / XOR-RELAYED).
pub fn decode_xor_socket_addr(
    value: &[u8],
    tx_id: &TransactionId,
) -> StunMessageResult<SocketAddr> {
    if value.len() < 8 {
        return Err(StunMessageError::InvalidAttribute(
            "XOR address attribute shorter than 8 bytes".to_string(),
        ));
    }
    let mut reader = ByteReader::from_slice(value);
    let _reserved = reader.read_u8()?;
    let family = reader.read_u8()?;
    let x_port = reader.read_u16_be()?;
    let port = x_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    let ip = match family {
        FAMILY_IPV4 => {
            let x_ip = reader.read_u32_be()?;
            IpAddr::V4(Ipv4Addr::from(x_ip ^ STUN_MAGIC_COOKIE))
        }
        FAMILY_IPV6 => {
            if value.len() < 20 {
                return Err(StunMessageError::InvalidAttribute(
                    "IPv6 XOR address attribute must be 20 bytes".to_string(),
                ));
            }
            let mut raw = reader.read_array::<16>()?;
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(tx_id.as_bytes());
            for i in 0..16 {
                raw[i] ^= mask[i];
            }
            IpAddr::V6(Ipv6Addr::from(raw))
        }
        other => {
            return Err(StunMessageError::InvalidAttribute(format!(
                "unknown address family: 0x{:02x}",
                other
            )));
        }
    };
    Ok(SocketAddr::new(ip, port))
}
