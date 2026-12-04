//! RFC 8445 ICE STUN Attributes implementing [`StunAttributeExt`].

use std::io::Cursor;

use byteorder::{BigEndian, ReadBytesExt};

use crate::{
    attributes::StunAttributeExt,
    errors::{StunMessageError, StunMessageResult},
    header::TransactionId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Priority(pub u32);

impl StunAttributeExt for Priority {
    const ATTR_TYPE: u16 = 0x0024;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 4 {
            return Err(StunMessageError::InvalidAttribute(
                "PRIORITY must be 4 bytes".to_string(),
            ));
        }
        Ok(Self(Cursor::new(value).read_u32::<BigEndian>()?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_be_bytes().to_vec())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UseCandidate;

impl StunAttributeExt for UseCandidate {
    const ATTR_TYPE: u16 = 0x0025;
    fn decode_value(_value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self)
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IceControlled(pub u64);

impl StunAttributeExt for IceControlled {
    const ATTR_TYPE: u16 = 0x8029;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 8 {
            return Err(StunMessageError::InvalidAttribute(
                "ICE-CONTROLLED must be 8 bytes".to_string(),
            ));
        }
        Ok(Self(Cursor::new(value).read_u64::<BigEndian>()?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_be_bytes().to_vec())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IceControlling(pub u64);

impl StunAttributeExt for IceControlling {
    const ATTR_TYPE: u16 = 0x802A;
    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 8 {
            return Err(StunMessageError::InvalidAttribute(
                "ICE-CONTROLLING must be 8 bytes".to_string(),
            ));
        }
        Ok(Self(Cursor::new(value).read_u64::<BigEndian>()?))
    }
    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_be_bytes().to_vec())
    }
}
