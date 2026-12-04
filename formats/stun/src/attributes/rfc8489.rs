//! RFC 8489 STUN Attributes implementing [`StunAttributeExt`].

use std::{io::Cursor, net::SocketAddr};

use byteorder::{BigEndian, ReadBytesExt, WriteBytesExt};

use crate::{
    attributes::{
        StunAttributeExt, decode_socket_addr, decode_xor_socket_addr, encode_socket_addr,
        encode_xor_socket_addr,
    },
    error_codes::default_reason_phrase,
    errors::{StunMessageError, StunMessageResult},
    header::TransactionId,
};

pub const FINGERPRINT_XOR_MASK: u32 = 0x5354_554E;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedAddress(pub SocketAddr);

impl StunAttributeExt for MappedAddress {
    const ATTR_TYPE: u16 = 0x0001;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(decode_socket_addr(value)?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        encode_socket_addr(self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Username(pub String);

impl StunAttributeExt for Username {
    const ATTR_TYPE: u16 = 0x0006;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(String::from_utf8(value.to_vec())?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageIntegrity(pub [u8; 20]);

impl StunAttributeExt for MessageIntegrity {
    const ATTR_TYPE: u16 = 0x0008;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        let arr: [u8; 20] = value.try_into().map_err(|_| {
            StunMessageError::InvalidAttribute(format!(
                "MESSAGE-INTEGRITY must be 20 bytes, got {}",
                value.len()
            ))
        })?;
        Ok(Self(arr))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageIntegritySha256(pub Vec<u8>);

impl StunAttributeExt for MessageIntegritySha256 {
    const ATTR_TYPE: u16 = 0x001C;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() < 16 || value.len() > 32 || !value.len().is_multiple_of(4) {
            return Err(StunMessageError::InvalidAttribute(format!(
                "MESSAGE-INTEGRITY-SHA256 invalid length: {}",
                value.len()
            )));
        }
        Ok(Self(value.to_vec()))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorCode {
    pub code: u16,
    pub reason: String,
}

impl ErrorCode {
    pub fn new(code: u16) -> Self {
        Self {
            code,
            reason: default_reason_phrase(code).to_string(),
        }
    }

    pub fn with_reason(code: u16, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

impl StunAttributeExt for ErrorCode {
    const ATTR_TYPE: u16 = 0x0009;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() < 4 {
            return Err(StunMessageError::InvalidAttribute(
                "ERROR-CODE shorter than 4 bytes".to_string(),
            ));
        }
        let class = (value[2] & 0x07) as u16;
        let number = value[3] as u16;
        let code = class * 100 + number;
        let reason = String::from_utf8(value[4..].to_vec())?;
        Ok(Self { code, reason })
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        let mut buf = Vec::with_capacity(4 + self.reason.len());
        buf.write_u16::<BigEndian>(0)?;
        buf.write_u8(((self.code / 100) as u8) & 0x07)?;
        buf.write_u8((self.code % 100) as u8)?;
        buf.extend_from_slice(self.reason.as_bytes());
        Ok(buf)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownAttributes(pub Vec<u16>);

impl StunAttributeExt for UnknownAttributes {
    const ATTR_TYPE: u16 = 0x000A;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if !value.len().is_multiple_of(2) {
            return Err(StunMessageError::InvalidAttribute(
                "UNKNOWN-ATTRIBUTES length must be even".to_string(),
            ));
        }
        let mut cur = Cursor::new(value);
        let mut attrs = Vec::with_capacity(value.len() / 2);
        for _ in 0..(value.len() / 2) {
            attrs.push(cur.read_u16::<BigEndian>()?);
        }
        Ok(Self(attrs))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        let mut buf = Vec::with_capacity(self.0.len() * 2);
        for &a in &self.0 {
            buf.write_u16::<BigEndian>(a)?;
        }
        Ok(buf)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Realm(pub String);

impl StunAttributeExt for Realm {
    const ATTR_TYPE: u16 = 0x0014;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(String::from_utf8(value.to_vec())?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nonce(pub String);

impl StunAttributeExt for Nonce {
    const ATTR_TYPE: u16 = 0x0015;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(String::from_utf8(value.to_vec())?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Userhash(pub [u8; 32]);

impl StunAttributeExt for Userhash {
    const ATTR_TYPE: u16 = 0x001E;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        let arr: [u8; 32] = value.try_into().map_err(|_| {
            StunMessageError::InvalidAttribute(format!(
                "USERHASH must be 32 bytes, got {}",
                value.len()
            ))
        })?;
        Ok(Self(arr))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_vec())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XorMappedAddress(pub SocketAddr);

impl StunAttributeExt for XorMappedAddress {
    const ATTR_TYPE: u16 = 0x0020;
    fn decode_value(value: &[u8], tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(decode_xor_socket_addr(value, tx_id)?))
    }
    fn encode_value(&self, tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        encode_xor_socket_addr(self.0, tx_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Software(pub String);

impl StunAttributeExt for Software {
    const ATTR_TYPE: u16 = 0x8022;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(String::from_utf8(value.to_vec())?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlternateServer(pub SocketAddr);

impl StunAttributeExt for AlternateServer {
    const ATTR_TYPE: u16 = 0x8023;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(decode_socket_addr(value)?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        encode_socket_addr(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint(pub u32);

impl StunAttributeExt for Fingerprint {
    const ATTR_TYPE: u16 = 0x8028;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 4 {
            return Err(StunMessageError::InvalidAttribute(
                "FINGERPRINT must be 4 bytes".to_string(),
            ));
        }
        Ok(Self(Cursor::new(value).read_u32::<BigEndian>()?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_be_bytes().to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlternateDomain(pub String);

impl StunAttributeExt for AlternateDomain {
    const ATTR_TYPE: u16 = 0x8003;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(String::from_utf8(value.to_vec())?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.as_bytes().to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswordAlgorithm {
    pub algorithm: u16,
    pub parameters: Vec<u8>,
}

impl StunAttributeExt for PasswordAlgorithm {
    const ATTR_TYPE: u16 = 0x001D;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() < 4 {
            return Err(StunMessageError::InvalidAttribute(
                "PASSWORD-ALGORITHM shorter than 4 bytes".to_string(),
            ));
        }
        let mut cur = Cursor::new(value);
        let algorithm = cur.read_u16::<BigEndian>()?;
        let param_len = cur.read_u16::<BigEndian>()? as usize;
        if value.len() < 4 + param_len {
            return Err(StunMessageError::InvalidAttribute(
                "PASSWORD-ALGORITHM truncated parameters".to_string(),
            ));
        }
        Ok(Self {
            algorithm,
            parameters: value[4..4 + param_len].to_vec(),
        })
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        let mut buf = Vec::with_capacity(4 + self.parameters.len());
        buf.write_u16::<BigEndian>(self.algorithm)?;
        buf.write_u16::<BigEndian>(self.parameters.len() as u16)?;
        buf.extend_from_slice(&self.parameters);
        Ok(buf)
    }
}
