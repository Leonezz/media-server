//! Extensible STUN Attribute TLV & `StunAttributeExt` trait.
//!
//! New STUN / ICE / TURN attributes only need to implement [`StunAttributeExt`]
//! without modifying `formats/stun` core types or requiring global registration.

pub mod rfc8445;
pub mod rfc8489;

use std::{
    fmt,
    io::{self, Cursor, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use byteorder::{BigEndian, ReadBytesExt, WriteBytesExt};
use utils::traits::{dynamic_sized_packet::DynamicSizedPacket, reader::ReadFrom, writer::WriteTo};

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

    fn to_raw_attr(&self, tx_id: &TransactionId) -> StunMessageResult<RawAttribute> {
        Ok(RawAttribute {
            attr_type: Self::ATTR_TYPE,
            value: self.encode_value(tx_id)?,
        })
    }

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

/// Raw RFC 8489 §14 STUN Attribute TLV.
///
/// `value` stores the unpadded payload bytes; `write_to` writes `value.len()` as
/// the 16-bit Length field and appends 0-3 zero bytes to align on a 4-byte boundary.
#[derive(Clone, PartialEq, Eq)]
pub struct RawAttribute {
    pub attr_type: u16,
    pub value: Vec<u8>,
}

impl RawAttribute {
    pub fn new(attr_type: u16, value: Vec<u8>) -> Self {
        Self { attr_type, value }
    }

    pub fn is_comprehension_required(&self) -> bool {
        self.attr_type <= 0x7FFF
    }
}

impl DynamicSizedPacket for RawAttribute {
    fn get_packet_bytes_count(&self) -> usize {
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

impl<R: Read> ReadFrom<R> for RawAttribute {
    type Error = StunMessageError;
    fn read_from(reader: &mut R) -> Result<Self, Self::Error> {
        let attr_type = reader.read_u16::<BigEndian>()?;
        let len = reader.read_u16::<BigEndian>()? as usize;
        let mut value = vec![0u8; len];
        reader.read_exact(&mut value)?;
        let pad = padded_len(len) - len;
        if pad > 0 {
            let mut pad_buf = [0u8; 3];
            reader.read_exact(&mut pad_buf[..pad])?;
        }
        Ok(Self { attr_type, value })
    }
}

impl<W: io::Write> WriteTo<W> for RawAttribute {
    type Error = StunMessageError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        let len = u16::try_from(self.value.len()).map_err(|_| {
            StunMessageError::InvalidAttribute(format!(
                "attribute value too large: {}",
                self.value.len()
            ))
        })?;
        writer.write_u16::<BigEndian>(self.attr_type)?;
        writer.write_u16::<BigEndian>(len)?;
        writer.write_all(&self.value)?;
        let pad = padded_len(self.value.len()) - self.value.len();
        if pad > 0 {
            writer.write_all(&[0u8; 3][..pad])?;
        }
        Ok(())
    }
}

/// Shared RFC 8489 §14.1 address encoder (plain, non-XOR).
pub fn encode_socket_addr(addr: SocketAddr) -> StunMessageResult<Vec<u8>> {
    let mut buf = Vec::with_capacity(20);
    buf.write_u8(0)?;
    match addr.ip() {
        IpAddr::V4(v4) => {
            buf.write_u8(FAMILY_IPV4)?;
            buf.write_u16::<BigEndian>(addr.port())?;
            buf.write_all(&v4.octets())?;
        }
        IpAddr::V6(v6) => {
            buf.write_u8(FAMILY_IPV6)?;
            buf.write_u16::<BigEndian>(addr.port())?;
            buf.write_all(&v6.octets())?;
        }
    }
    Ok(buf)
}

/// Shared RFC 8489 §14.1 address decoder (plain, non-XOR).
pub fn decode_socket_addr(value: &[u8]) -> StunMessageResult<SocketAddr> {
    if value.len() < 8 {
        return Err(StunMessageError::InvalidAttribute(
            "address attribute shorter than 8 bytes".to_string(),
        ));
    }
    let mut cur = Cursor::new(value);
    let _reserved = cur.read_u8()?;
    let family = cur.read_u8()?;
    let port = cur.read_u16::<BigEndian>()?;
    let ip = match family {
        FAMILY_IPV4 => {
            let mut octets = [0u8; 4];
            cur.read_exact(&mut octets)?;
            IpAddr::V4(Ipv4Addr::from(octets))
        }
        FAMILY_IPV6 => {
            if value.len() < 20 {
                return Err(StunMessageError::InvalidAttribute(
                    "IPv6 address attribute must be 20 bytes".to_string(),
                ));
            }
            let mut octets = [0u8; 16];
            cur.read_exact(&mut octets)?;
            IpAddr::V6(Ipv6Addr::from(octets))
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
    let mut buf = Vec::with_capacity(20);
    buf.write_u8(0)?;
    let x_port = addr.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    match addr.ip() {
        IpAddr::V4(v4) => {
            buf.write_u8(FAMILY_IPV4)?;
            buf.write_u16::<BigEndian>(x_port)?;
            let x_ip = u32::from(v4) ^ STUN_MAGIC_COOKIE;
            buf.write_u32::<BigEndian>(x_ip)?;
        }
        IpAddr::V6(v6) => {
            buf.write_u8(FAMILY_IPV6)?;
            buf.write_u16::<BigEndian>(x_port)?;
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..].copy_from_slice(tx_id.as_bytes());
            let octets = v6.octets();
            for i in 0..16 {
                buf.push(octets[i] ^ mask[i]);
            }
        }
    }
    Ok(buf)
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
    let mut cur = Cursor::new(value);
    let _reserved = cur.read_u8()?;
    let family = cur.read_u8()?;
    let x_port = cur.read_u16::<BigEndian>()?;
    let port = x_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    let ip = match family {
        FAMILY_IPV4 => {
            let x_ip = cur.read_u32::<BigEndian>()?;
            IpAddr::V4(Ipv4Addr::from(x_ip ^ STUN_MAGIC_COOKIE))
        }
        FAMILY_IPV6 => {
            if value.len() < 20 {
                return Err(StunMessageError::InvalidAttribute(
                    "IPv6 XOR address attribute must be 20 bytes".to_string(),
                ));
            }
            let mut raw = [0u8; 16];
            cur.read_exact(&mut raw)?;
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
