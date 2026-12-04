//! RFC 8656 TURN STUN Attributes.

use std::{
    fmt,
    io::{Read, Write},
    net::SocketAddr,
};

use byteorder::{BigEndian, ReadBytesExt, WriteBytesExt};
use iana_formats::{
    address_family::{AddressFamily, AddressFamilyStatic, IPv4, IPv6},
    protocol_numbers::Protocol,
};
use stun_formats::{
    attributes::{StunAttributeExt, decode_xor_socket_addr, encode_xor_socket_addr},
    errors::{StunMessageError, StunMessageResult},
    header::TransactionId,
};

pub const ATTR_CHANNEL_NUMBER: u16 = 0x000C;
pub const ATTR_LIFETIME: u16 = 0x000D;
pub const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
pub const ATTR_DATA: u16 = 0x0013;
pub const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub const ATTR_REQUESTED_ADDRESS_FAMILY: u16 = 0x0017;
pub const ATTR_EVEN_PORT: u16 = 0x0018;
pub const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
pub const ATTR_DONT_FRAGMENT: u16 = 0x001A;
pub const ATTR_RESERVATION_TOKEN: u16 = 0x0022;
pub const ATTR_ADDITIONAL_ADDRESS_FAMILY: u16 = 0x8000;
pub const ATTR_ADDRESS_ERROR_CODE: u16 = 0x8001;
pub const ATTR_ICMP: u16 = 0x8004;

/// `CHANNEL-NUMBER` (0x000C, RFC 8656 Section 18.1)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelNumber(pub u16);

impl ChannelNumber {
    pub const MIN: u16 = 0x4000;
    pub const MAX: u16 = 0x4FFF;

    pub fn new(channel_number: u16) -> Option<Self> {
        if (Self::MIN..=Self::MAX).contains(&channel_number) {
            Some(Self(channel_number))
        } else {
            None
        }
    }

    pub const fn channel_number(&self) -> u16 {
        self.0
    }
}

impl StunAttributeExt for ChannelNumber {
    const ATTR_TYPE: u16 = ATTR_CHANNEL_NUMBER;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 4 {
            return Err(StunMessageError::InvalidAttribute(format!(
                "CHANNEL-NUMBER expects 4 bytes, got {}",
                value.len()
            )));
        }
        let mut cursor = value;
        let num = cursor.read_u16::<BigEndian>()?;
        if !(Self::MIN..=Self::MAX).contains(&num) {
            return Err(StunMessageError::InvalidAttribute(format!(
                "channel number 0x{:04x} out of valid range 0x4000..=0x4FFF",
                num
            )));
        }
        Ok(Self(num))
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        let mut val = Vec::with_capacity(4);
        val.write_u16::<BigEndian>(self.0)?;
        val.write_u16::<BigEndian>(0)?;
        Ok(val)
    }
}

/// `LIFETIME` (0x000D, RFC 8656 Section 18.2)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lifetime(pub u32);

impl Lifetime {
    pub const fn new(seconds: u32) -> Self {
        Self(seconds)
    }

    pub const fn lifetime(&self) -> u32 {
        self.0
    }
}

impl StunAttributeExt for Lifetime {
    const ATTR_TYPE: u16 = ATTR_LIFETIME;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 4 {
            return Err(StunMessageError::InvalidAttribute(format!(
                "LIFETIME expects 4 bytes, got {}",
                value.len()
            )));
        }
        let mut cursor = value;
        Ok(Self(cursor.read_u32::<BigEndian>()?))
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_be_bytes().to_vec())
    }
}

/// `XOR-PEER-ADDRESS` (0x0012, RFC 8656 Section 18.3)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XorPeerAddress(pub SocketAddr);

impl XorPeerAddress {
    pub const fn new(addr: SocketAddr) -> Self {
        Self(addr)
    }

    pub const fn address(&self) -> SocketAddr {
        self.0
    }
}

impl StunAttributeExt for XorPeerAddress {
    const ATTR_TYPE: u16 = ATTR_XOR_PEER_ADDRESS;

    fn decode_value(value: &[u8], tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(decode_xor_socket_addr(value, tx_id)?))
    }

    fn encode_value(&self, tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        encode_xor_socket_addr(self.0, tx_id)
    }
}

/// `DATA` (0x0013, RFC 8656 Section 18.4)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Data(pub Vec<u8>);

impl Data {
    pub fn new(data: Vec<u8>) -> Self {
        Self(data)
    }

    pub fn data(&self) -> &[u8] {
        &self.0
    }
}

impl StunAttributeExt for Data {
    const ATTR_TYPE: u16 = ATTR_DATA;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(value.to_vec()))
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.clone())
    }
}

/// `XOR-RELAYED-ADDRESS` (0x0016, RFC 8656 Section 18.5)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XorRelayedAddress(pub SocketAddr);

impl XorRelayedAddress {
    pub const fn new(addr: SocketAddr) -> Self {
        Self(addr)
    }

    pub const fn address(&self) -> SocketAddr {
        self.0
    }
}

impl StunAttributeExt for XorRelayedAddress {
    const ATTR_TYPE: u16 = ATTR_XOR_RELAYED_ADDRESS;

    fn decode_value(value: &[u8], tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(decode_xor_socket_addr(value, tx_id)?))
    }

    fn encode_value(&self, tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        encode_xor_socket_addr(self.0, tx_id)
    }
}

fn decode_address_family(name: &str, bytes: &[u8]) -> StunMessageResult<AddressFamily> {
    if bytes.len() != 4 {
        return Err(StunMessageError::InvalidAttribute(format!(
            "{} expects 4 bytes, got {}",
            name,
            bytes.len()
        )));
    }
    match bytes[0] {
        0x01 => Ok(IPv4::ADDRESS_FAMILY),
        0x02 => Ok(IPv6::ADDRESS_FAMILY),
        other => Err(StunMessageError::InvalidAttribute(format!(
            "invalid address family 0x{:02x} in {}",
            other, name
        ))),
    }
}

/// `REQUESTED-ADDRESS-FAMILY` (0x0017, RFC 8656 Section 18.6)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestedAddressFamily(pub AddressFamily);

impl RequestedAddressFamily {
    pub const fn new(family: AddressFamily) -> Self {
        Self(family)
    }

    pub const fn family(&self) -> AddressFamily {
        self.0
    }
}

impl StunAttributeExt for RequestedAddressFamily {
    const ATTR_TYPE: u16 = ATTR_REQUESTED_ADDRESS_FAMILY;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(decode_address_family(
            "REQUESTED-ADDRESS-FAMILY",
            value,
        )?))
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(vec![self.0.inner() as u8, 0, 0, 0])
    }
}

/// `EVEN-PORT` (0x0018, RFC 8656 Section 18.7)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvenPort {
    pub reserve_next_higher_port: bool,
}

impl EvenPort {
    pub const fn new(reserve_next_higher_port: bool) -> Self {
        Self {
            reserve_next_higher_port,
        }
    }

    pub const fn reserve_next_higher_port(&self) -> bool {
        self.reserve_next_higher_port
    }
}

impl StunAttributeExt for EvenPort {
    const ATTR_TYPE: u16 = ATTR_EVEN_PORT;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 1 {
            return Err(StunMessageError::InvalidAttribute(format!(
                "EVEN-PORT expects 1 byte, got {}",
                value.len()
            )));
        }
        Ok(Self {
            reserve_next_higher_port: (value[0] & 0x80) != 0,
        })
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        let byte = if self.reserve_next_higher_port {
            0x80
        } else {
            0x00
        };
        Ok(vec![byte])
    }
}

/// `REQUESTED-TRANSPORT` (0x0019, RFC 8656 Section 18.8)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestedTransport(pub Protocol);

impl RequestedTransport {
    pub const fn new(protocol: Protocol) -> Self {
        Self(protocol)
    }

    pub const fn protocol(&self) -> Protocol {
        self.0
    }
}

impl StunAttributeExt for RequestedTransport {
    const ATTR_TYPE: u16 = ATTR_REQUESTED_TRANSPORT;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 4 {
            return Err(StunMessageError::InvalidAttribute(format!(
                "REQUESTED-TRANSPORT expects 4 bytes, got {}",
                value.len()
            )));
        }
        let protocol = Protocol::new(value[0]).ok_or_else(|| {
            StunMessageError::InvalidAttribute(format!("unknown protocol number: {}", value[0]))
        })?;
        Ok(Self(protocol))
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(vec![self.0.inner(), 0, 0, 0])
    }
}

/// `DONT-FRAGMENT` (0x001A, RFC 8656 Section 18.9)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DontFragment;

impl StunAttributeExt for DontFragment {
    const ATTR_TYPE: u16 = ATTR_DONT_FRAGMENT;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if !value.is_empty() {
            return Err(StunMessageError::InvalidAttribute(format!(
                "DONT-FRAGMENT expects 0 bytes, got {}",
                value.len()
            )));
        }
        Ok(Self)
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(Vec::new())
    }
}

/// `RESERVATION-TOKEN` (0x0022, RFC 8656 Section 18.10)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReservationToken(pub [u8; 8]);

impl fmt::Display for ReservationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0 {
            write!(f, "{:02x}", byte)?;
        }
        Ok(())
    }
}

impl ReservationToken {
    pub const fn new(token: [u8; 8]) -> Self {
        Self(token)
    }

    pub fn generate() -> Self {
        let mut bytes = [0u8; 8];
        utils::random::random_fill(&mut bytes);
        Self(bytes)
    }

    pub const fn token(&self) -> &[u8; 8] {
        &self.0
    }
}

impl StunAttributeExt for ReservationToken {
    const ATTR_TYPE: u16 = ATTR_RESERVATION_TOKEN;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        let token: [u8; 8] = value.try_into().map_err(|_| {
            StunMessageError::InvalidAttribute(format!(
                "RESERVATION-TOKEN expects 8 bytes, got {}",
                value.len()
            ))
        })?;
        Ok(Self(token))
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.0.to_vec())
    }
}

/// `ADDITIONAL-ADDRESS-FAMILY` (0x8000, RFC 8656 Section 18.11)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdditionalAddressFamily(pub AddressFamily);

impl AdditionalAddressFamily {
    pub const fn new(family: AddressFamily) -> Self {
        Self(family)
    }

    pub const fn family(&self) -> AddressFamily {
        self.0
    }
}

impl StunAttributeExt for AdditionalAddressFamily {
    const ATTR_TYPE: u16 = ATTR_ADDITIONAL_ADDRESS_FAMILY;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        Ok(Self(decode_address_family(
            "ADDITIONAL-ADDRESS-FAMILY",
            value,
        )?))
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(vec![self.0.inner() as u8, 0, 0, 0])
    }
}

/// `ADDRESS-ERROR-CODE` (0x8001, RFC 8656 Section 18.12)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressErrorCode {
    pub family: AddressFamily,
    pub code: u16,
    pub reason_phrase: String,
}

impl AddressErrorCode {
    pub fn new(family: AddressFamily, code: u16, reason_phrase: impl Into<String>) -> Self {
        Self {
            family,
            code,
            reason_phrase: reason_phrase.into(),
        }
    }
}

impl StunAttributeExt for AddressErrorCode {
    const ATTR_TYPE: u16 = ATTR_ADDRESS_ERROR_CODE;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() < 4 {
            return Err(StunMessageError::InvalidAttribute(format!(
                "ADDRESS-ERROR-CODE expects >= 4 bytes, got {}",
                value.len()
            )));
        }
        let mut cursor = value;
        let family_byte = cursor.read_u8()?;
        let family = match family_byte {
            0x01 => IPv4::ADDRESS_FAMILY,
            0x02 => IPv6::ADDRESS_FAMILY,
            other => {
                return Err(StunMessageError::InvalidAttribute(format!(
                    "invalid address family 0x{:02x} in ADDRESS-ERROR-CODE",
                    other
                )));
            }
        };
        let class_bits = cursor.read_u16::<BigEndian>()?;
        let class = class_bits & 0x07;
        let number = cursor.read_u8()? as u16;
        let mut reason_phrase = String::new();
        cursor.read_to_string(&mut reason_phrase)?;
        Ok(Self {
            family,
            code: class * 100 + number,
            reason_phrase,
        })
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        let class = (self.code / 100) & 0x07;
        let number = (self.code % 100) as u8;
        let mut val = Vec::with_capacity(4 + self.reason_phrase.len());
        val.write_u8(self.family.inner() as u8)?;
        val.write_u16::<BigEndian>(class)?;
        val.write_u8(number)?;
        val.write_all(self.reason_phrase.as_bytes())?;
        Ok(val)
    }
}

/// `ICMP` (0x8004, RFC 8656 Section 18.13)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Icmp {
    pub icmp_type: u8,
    pub icmp_code: u8,
    pub error_data: u32,
}

impl Icmp {
    pub const fn new(icmp_type: u8, icmp_code: u8, error_data: u32) -> Self {
        Self {
            icmp_type,
            icmp_code,
            error_data,
        }
    }
}

impl StunAttributeExt for Icmp {
    const ATTR_TYPE: u16 = ATTR_ICMP;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        if value.len() != 8 {
            return Err(StunMessageError::InvalidAttribute(format!(
                "ICMP expects 8 bytes, got {}",
                value.len()
            )));
        }
        let mut cursor = value;
        let _reserved = cursor.read_u16::<BigEndian>()?;
        let icmp_type = cursor.read_u8()?;
        let icmp_code = cursor.read_u8()?;
        let error_data = cursor.read_u32::<BigEndian>()?;
        Ok(Self {
            icmp_type,
            icmp_code,
            error_data,
        })
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        let mut val = Vec::with_capacity(8);
        val.write_u16::<BigEndian>(0)?;
        val.write_u8(self.icmp_type)?;
        val.write_u8(self.icmp_code)?;
        val.write_u32::<BigEndian>(self.error_data)?;
        Ok(val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use stun_formats::{builder::MessageBuilder, message::Message as StunMessage};
    use utils::traits::{reader::ReadFrom, writer::WriteTo};

    use crate::{channel_data::ChannelData, message::Message as TurnMessage, methods};

    #[test]
    fn test_turn_allocate_attributes_roundtrip() {
        let tid = TransactionId::new_random();
        let peer: SocketAddr = "198.51.100.7:54321".parse().unwrap();
        let relayed: SocketAddr = "203.0.113.10:49152".parse().unwrap();

        let msg = MessageBuilder::new()
            .method(methods::ALLOCATE)
            .request()
            .transaction_id(tid)
            .attr(&RequestedTransport::new(Protocol::UDP))
            .unwrap()
            .attr(&Lifetime::new(600))
            .unwrap()
            .attr(&EvenPort::new(true))
            .unwrap()
            .attr(&DontFragment)
            .unwrap()
            .attr(&RequestedAddressFamily::new(AddressFamily::IPV4))
            .unwrap()
            .attr(&XorPeerAddress::new(peer))
            .unwrap()
            .attr(&XorRelayedAddress::new(relayed))
            .unwrap()
            .attr(&ChannelNumber::new(0x4001).unwrap())
            .unwrap()
            .attr(&ReservationToken::new([1, 2, 3, 4, 5, 6, 7, 8]))
            .unwrap()
            .attr(&Data::new(b"hello turn".to_vec()))
            .unwrap()
            .attr(&AddressErrorCode::new(
                AddressFamily::IPV6,
                crate::error_codes::ADDRESS_FAMILY_NOT_SUPPORTED,
                "Address Family not Supported",
            ))
            .unwrap()
            .attr(&Icmp::new(3, 1, 0x0102_0304))
            .unwrap()
            .build()
            .unwrap();

        let mut wire = Vec::new();
        TurnMessage::Stun(msg).write_to(&mut wire).unwrap();

        let decoded = TurnMessage::read_from(&mut Cursor::new(&wire)).unwrap();
        let TurnMessage::Stun(parsed) = decoded else {
            panic!("expected STUN message");
        };

        assert_eq!(parsed.message_method(), methods::ALLOCATE);
        assert_eq!(
            parsed.get_attr::<RequestedTransport>().unwrap().unwrap(),
            RequestedTransport::new(Protocol::UDP)
        );
        assert_eq!(
            parsed.get_attr::<Lifetime>().unwrap().unwrap(),
            Lifetime::new(600)
        );
        assert_eq!(
            parsed.get_attr::<EvenPort>().unwrap().unwrap(),
            EvenPort::new(true)
        );
        assert_eq!(
            parsed.get_attr::<DontFragment>().unwrap().unwrap(),
            DontFragment
        );
        assert_eq!(
            parsed.get_attr::<XorPeerAddress>().unwrap().unwrap(),
            XorPeerAddress::new(peer)
        );
        assert_eq!(
            parsed.get_attr::<XorRelayedAddress>().unwrap().unwrap(),
            XorRelayedAddress::new(relayed)
        );
        assert_eq!(
            parsed.get_attr::<ChannelNumber>().unwrap().unwrap(),
            ChannelNumber(0x4001)
        );
        assert_eq!(
            parsed.get_attr::<ReservationToken>().unwrap().unwrap(),
            ReservationToken([1, 2, 3, 4, 5, 6, 7, 8])
        );
        assert_eq!(
            parsed.get_attr::<Data>().unwrap().unwrap(),
            Data(b"hello turn".to_vec())
        );
        assert_eq!(
            parsed.get_attr::<AddressErrorCode>().unwrap().unwrap(),
            AddressErrorCode::new(AddressFamily::IPV6, 440, "Address Family not Supported")
        );
        assert_eq!(
            parsed.get_attr::<Icmp>().unwrap().unwrap(),
            Icmp::new(3, 1, 0x0102_0304)
        );
    }

    #[test]
    fn test_channel_data_roundtrip() {
        let cd = ChannelData::new(0x4002, b"rtp-payload".to_vec());
        let mut wire = Vec::new();
        TurnMessage::ChannelData(cd.clone())
            .write_to(&mut wire)
            .unwrap();

        let decoded = TurnMessage::read_from(&mut Cursor::new(&wire)).unwrap();
        let TurnMessage::ChannelData(parsed) = decoded else {
            panic!("expected ChannelData");
        };
        assert_eq!(parsed, cd);
        let _ = StunMessage::read_from(&mut Cursor::new(&wire)).unwrap_err();
    }
}
