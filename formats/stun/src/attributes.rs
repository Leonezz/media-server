//! RFC 8489 STUN Attributes & RFC 8445 ICE Attributes.

use std::{
    io::{self, Cursor, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use byteorder::{BigEndian, ReadBytesExt, WriteBytesExt};

use crate::{
    errors::{STUNMessageError, StunResult},
    header::STUN_MAGIC_COOKIE,
};

pub const ATTR_USERNAME: u16 = 0x0006;
pub const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_PRIORITY: u16 = 0x0024;
pub const ATTR_USE_CANDIDATE: u16 = 0x0025;
pub const ATTR_FINGERPRINT: u16 = 0x8028;
pub const ATTR_ICE_CONTROLLED: u16 = 0x8029;
pub const ATTR_ICE_CONTROLLING: u16 = 0x802A;

pub const FINGERPRINT_XOR_MASK: u32 = 0x5354_554E;

const FAMILY_IPV4: u8 = 0x01;
const FAMILY_IPV6: u8 = 0x02;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StunAttribute {
    Username(String),
    MessageIntegrity([u8; 20]),
    ErrorCode { code: u16, reason: String },
    XorMappedAddress(SocketAddr),
    Priority(u32),
    UseCandidate,
    Fingerprint(u32),
    IceControlled(u64),
    IceControlling(u64),
    Unknown { attr_type: u16, value: Vec<u8> },
}

impl StunAttribute {
    pub fn attr_type(&self) -> u16 {
        match self {
            Self::Username(_) => ATTR_USERNAME,
            Self::MessageIntegrity(_) => ATTR_MESSAGE_INTEGRITY,
            Self::ErrorCode { .. } => ATTR_ERROR_CODE,
            Self::XorMappedAddress(_) => ATTR_XOR_MAPPED_ADDRESS,
            Self::Priority(_) => ATTR_PRIORITY,
            Self::UseCandidate => ATTR_USE_CANDIDATE,
            Self::Fingerprint(_) => ATTR_FINGERPRINT,
            Self::IceControlled(_) => ATTR_ICE_CONTROLLED,
            Self::IceControlling(_) => ATTR_ICE_CONTROLLING,
            Self::Unknown { attr_type, .. } => *attr_type,
        }
    }

    pub fn encode_value(&self, transaction_id: &[u8; 12]) -> StunResult<Vec<u8>> {
        let mut buf = Vec::new();
        match self {
            Self::Username(s) => buf.extend_from_slice(s.as_bytes()),
            Self::MessageIntegrity(hmac) => buf.extend_from_slice(hmac),
            Self::ErrorCode { code, reason } => {
                let class = (*code / 100) as u8;
                let number = (*code % 100) as u8;
                buf.write_u16::<BigEndian>(0)?;
                buf.write_u8(class & 0x07)?;
                buf.write_u8(number)?;
                buf.extend_from_slice(reason.as_bytes());
            }
            Self::XorMappedAddress(addr) => {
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
                        mask[4..].copy_from_slice(transaction_id);
                        let octets = v6.octets();
                        for i in 0..16 {
                            buf.push(octets[i] ^ mask[i]);
                        }
                    }
                }
            }
            Self::Priority(p) => buf.write_u32::<BigEndian>(*p)?,
            Self::UseCandidate => {}
            Self::Fingerprint(crc) => buf.write_u32::<BigEndian>(*crc)?,
            Self::IceControlled(tie) | Self::IceControlling(tie) => {
                buf.write_u64::<BigEndian>(*tie)?;
            }
            Self::Unknown { value, .. } => buf.extend_from_slice(value),
        }
        Ok(buf)
    }

    pub fn write_tlv<W: io::Write>(
        &self,
        writer: &mut W,
        transaction_id: &[u8; 12],
    ) -> StunResult<usize> {
        let value = self.encode_value(transaction_id)?;
        let len = u16::try_from(value.len()).map_err(|_| {
            STUNMessageError::InvalidAttribute(format!("attribute too large: {}", value.len()))
        })?;
        writer.write_u16::<BigEndian>(self.attr_type())?;
        writer.write_u16::<BigEndian>(len)?;
        writer.write_all(&value)?;
        let pad = (4 - (value.len() % 4)) % 4;
        if pad > 0 {
            writer.write_all(&[0u8; 3][..pad])?;
        }
        Ok(4 + value.len() + pad)
    }

    pub fn read_tlv<R: Read>(
        reader: &mut R,
        transaction_id: &[u8; 12],
    ) -> StunResult<(Self, usize)> {
        let attr_type = reader.read_u16::<BigEndian>()?;
        let length = reader.read_u16::<BigEndian>()? as usize;
        let mut value = vec![0u8; length];
        reader.read_exact(&mut value)?;
        let pad = (4 - (length % 4)) % 4;
        if pad > 0 {
            let mut pad_buf = [0u8; 3];
            reader.read_exact(&mut pad_buf[..pad])?;
        }
        let consumed = 4 + length + pad;

        let attr = match attr_type {
            ATTR_USERNAME => Self::Username(String::from_utf8(value)?),
            ATTR_MESSAGE_INTEGRITY => {
                if value.len() != 20 {
                    return Err(STUNMessageError::InvalidAttribute(format!(
                        "MESSAGE-INTEGRITY must be 20 bytes, got {}",
                        value.len()
                    )));
                }
                let mut arr = [0u8; 20];
                arr.copy_from_slice(&value);
                Self::MessageIntegrity(arr)
            }
            ATTR_ERROR_CODE => {
                if value.len() < 4 {
                    return Err(STUNMessageError::InvalidAttribute(
                        "ERROR-CODE shorter than 4 bytes".to_string(),
                    ));
                }
                let class = (value[2] & 0x07) as u16;
                let number = value[3] as u16;
                let code = class * 100 + number;
                let reason = String::from_utf8(value[4..].to_vec())?;
                Self::ErrorCode { code, reason }
            }
            ATTR_XOR_MAPPED_ADDRESS => {
                if value.len() < 8 {
                    return Err(STUNMessageError::InvalidAttribute(
                        "XOR-MAPPED-ADDRESS too short".to_string(),
                    ));
                }
                let mut cur = Cursor::new(&value);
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
                            return Err(STUNMessageError::InvalidAttribute(
                                "IPv6 XOR-MAPPED-ADDRESS must be 20 bytes".to_string(),
                            ));
                        }
                        let mut raw_ip = [0u8; 16];
                        cur.read_exact(&mut raw_ip)?;
                        let mut mask = [0u8; 16];
                        mask[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                        mask[4..].copy_from_slice(transaction_id);
                        for i in 0..16 {
                            raw_ip[i] ^= mask[i];
                        }
                        IpAddr::V6(Ipv6Addr::from(raw_ip))
                    }
                    other => {
                        return Err(STUNMessageError::InvalidAttribute(format!(
                            "unknown address family: {}",
                            other
                        )));
                    }
                };
                Self::XorMappedAddress(SocketAddr::new(ip, port))
            }
            ATTR_PRIORITY => {
                if value.len() != 4 {
                    return Err(STUNMessageError::InvalidAttribute(
                        "PRIORITY must be 4 bytes".to_string(),
                    ));
                }
                Self::Priority(Cursor::new(&value).read_u32::<BigEndian>()?)
            }
            ATTR_USE_CANDIDATE => Self::UseCandidate,
            ATTR_FINGERPRINT => {
                if value.len() != 4 {
                    return Err(STUNMessageError::InvalidAttribute(
                        "FINGERPRINT must be 4 bytes".to_string(),
                    ));
                }
                Self::Fingerprint(Cursor::new(&value).read_u32::<BigEndian>()?)
            }
            ATTR_ICE_CONTROLLED => {
                if value.len() != 8 {
                    return Err(STUNMessageError::InvalidAttribute(
                        "ICE-CONTROLLED must be 8 bytes".to_string(),
                    ));
                }
                Self::IceControlled(Cursor::new(&value).read_u64::<BigEndian>()?)
            }
            ATTR_ICE_CONTROLLING => {
                if value.len() != 8 {
                    return Err(STUNMessageError::InvalidAttribute(
                        "ICE-CONTROLLING must be 8 bytes".to_string(),
                    ));
                }
                Self::IceControlling(Cursor::new(&value).read_u64::<BigEndian>()?)
            }
            _ => Self::Unknown { attr_type, value },
        };

        Ok((attr, consumed))
    }
}
