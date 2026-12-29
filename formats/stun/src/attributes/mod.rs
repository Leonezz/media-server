//! Extensible STUN Attribute TLV & `StunAttributeExt` trait.
//!
//! New STUN / ICE / TURN attributes only need to implement [`StunAttributeExt`]
//! without modifying `formats/stun` core types or requiring global registration.

pub mod rfc8445;
pub mod rfc8489;

/// TURN assignments in the shared STUN attribute registry (RFC 8656 and RFC 6062).
pub mod turn {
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
    pub const ATTR_CONNECTION_ID: u16 = 0x002A;
}

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use bytes::{Buf, BytesMut};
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

wire_codec::value_table! {
    AttributeType, "stun.attribute_type", media_standards::IANA_STUN_PARAMETERS, None,
    [
        (Exact(0x0000), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Exact(rfc8489::MappedAddress::ATTR_TYPE as u64), Assigned, "MAPPED-ADDRESS", "Client address as observed by the server."),
        (Exact(0x0002), Reserved, "Reserved", "Former RESPONSE-ADDRESS attribute."),
        (Exact(0x0003), Reserved, "Reserved", "Former CHANGE-REQUEST attribute."),
        (Exact(0x0004), Reserved, "Reserved", "Former SOURCE-ADDRESS attribute."),
        (Exact(0x0005), Reserved, "Reserved", "Former CHANGED-ADDRESS attribute."),
        (Exact(rfc8489::Username::ATTR_TYPE as u64), Assigned, "USERNAME", "Name used for the credential check."),
        (Exact(0x0007), Reserved, "Reserved", "Former PASSWORD attribute."),
        (Exact(rfc8489::MessageIntegrity::ATTR_TYPE as u64), Assigned, "MESSAGE-INTEGRITY", "HMAC-SHA1 message authentication code."),
        (Exact(rfc8489::ErrorCode::ATTR_TYPE as u64), Assigned, "ERROR-CODE", "Error response number and reason phrase."),
        (Exact(rfc8489::UnknownAttributes::ATTR_TYPE as u64), Assigned, "UNKNOWN-ATTRIBUTES", "Comprehension-required attributes the receiver did not recognize."),
        (Exact(0x000B), Reserved, "Reserved", "Former REFLECTED-FROM attribute."),
        (Exact(turn::ATTR_CHANNEL_NUMBER as u64), Assigned, "CHANNEL-NUMBER", "TURN channel bound to a peer."),
        (Exact(turn::ATTR_LIFETIME as u64), Assigned, "LIFETIME", "Duration of the TURN allocation in seconds."),
        (Range(0x000E, 0x000F), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Exact(0x0010), Reserved, "Reserved", "Former BANDWIDTH attribute."),
        (Exact(0x0011), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Exact(turn::ATTR_XOR_PEER_ADDRESS as u64), Assigned, "XOR-PEER-ADDRESS", "Encoded address of the remote TURN peer."),
        (Exact(turn::ATTR_DATA as u64), Assigned, "DATA", "Application datagram carried by a TURN indication."),
        (Exact(rfc8489::Realm::ATTR_TYPE as u64), Assigned, "REALM", "Authentication realm for long-term credentials."),
        (Exact(rfc8489::Nonce::ATTR_TYPE as u64), Assigned, "NONCE", "Server challenge for long-term authentication."),
        (Exact(turn::ATTR_XOR_RELAYED_ADDRESS as u64), Assigned, "XOR-RELAYED-ADDRESS", "Encoded address allocated by the relay."),
        (Exact(turn::ATTR_REQUESTED_ADDRESS_FAMILY as u64), Assigned, "REQUESTED-ADDRESS-FAMILY", "Address family sought for a relay allocation."),
        (Exact(turn::ATTR_EVEN_PORT as u64), Assigned, "EVEN-PORT", "Requests an even port and optionally reserves the next port."),
        (Exact(turn::ATTR_REQUESTED_TRANSPORT as u64), Assigned, "REQUESTED-TRANSPORT", "IP protocol requested for the relayed transport."),
        (Exact(turn::ATTR_DONT_FRAGMENT as u64), Assigned, "DONT-FRAGMENT", "Requests that the relay prevent IP fragmentation."),
        (Exact(0x001B), Assigned, "ACCESS-TOKEN", "Access token for third-party authorization."),
        (Exact(rfc8489::MessageIntegritySha256::ATTR_TYPE as u64), Assigned, "MESSAGE-INTEGRITY-SHA256", "HMAC-SHA256 message authentication code."),
        (Exact(rfc8489::PasswordAlgorithm::ATTR_TYPE as u64), Assigned, "PASSWORD-ALGORITHM", "Password derivation algorithm and parameters."),
        (Exact(rfc8489::Userhash::ATTR_TYPE as u64), Assigned, "USERHASH", "Hash of username and realm."),
        (Exact(0x001F), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(rfc8489::XorMappedAddress::ATTR_TYPE as u64), Assigned, "XOR-MAPPED-ADDRESS", "Encoded address observed by the server."),
        (Exact(0x0021), Reserved, "Reserved", "Former TIMER-VAL attribute."),
        (Exact(turn::ATTR_RESERVATION_TOKEN as u64), Assigned, "RESERVATION-TOKEN", "Identifies a previously reserved relay port."),
        (Exact(0x0023), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Exact(rfc8445::Priority::ATTR_TYPE as u64), Assigned, "PRIORITY", "Priority to use for an ICE peer-reflexive candidate."),
        (Exact(rfc8445::UseCandidate::ATTR_TYPE as u64), Assigned, "USE-CANDIDATE", "Nominates a candidate pair for ICE."),
        (Exact(0x0026), Assigned, "PADDING", "Adds bytes to adjust the STUN message size."),
        (Exact(0x0027), Assigned, "RESPONSE-PORT", "Directs the response to another port."),
        (Range(0x0028, 0x0029), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Exact(turn::ATTR_CONNECTION_ID as u64), Assigned, "CONNECTION-ID", "Identifies a TCP relay connection."),
        (Range(0x002B, 0x002F), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(0x0030), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Range(0x0031, 0x7FFF), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(turn::ATTR_ADDITIONAL_ADDRESS_FAMILY as u64), Assigned, "ADDITIONAL-ADDRESS-FAMILY", "Requests a second relayed address family."),
        (Exact(turn::ATTR_ADDRESS_ERROR_CODE as u64), Assigned, "ADDRESS-ERROR-CODE", "Reports a failure for a specific address family."),
        (Exact(0x8002), Assigned, "PASSWORD-ALGORITHMS", "Password algorithms supported by the server."),
        (Exact(rfc8489::AlternateDomain::ATTR_TYPE as u64), Assigned, "ALTERNATE-DOMAIN", "Domain of the alternate server."),
        (Exact(turn::ATTR_ICMP as u64), Assigned, "ICMP", "Reports an ICMP error received by the relay."),
        (Range(0x8005, 0x8021), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(rfc8489::Software::ATTR_TYPE as u64), Assigned, "SOFTWARE", "Description of the sending software."),
        (Exact(rfc8489::AlternateServer::ATTR_TYPE as u64), Assigned, "ALTERNATE-SERVER", "Server address for a redirection."),
        (Exact(0x8024), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Exact(0x8025), Assigned, "TRANSACTION_TRANSMIT_COUNTER", "Number of transaction transmissions at each endpoint."),
        (Exact(0x8026), Reserved, "Reserved", "Reserved STUN attribute code."),
        (Exact(0x8027), Assigned, "CACHE-TIMEOUT", "Advertises a cache lifetime for discovery results."),
        (Exact(rfc8489::Fingerprint::ATTR_TYPE as u64), Assigned, "FINGERPRINT", "CRC-based fingerprint of the STUN message."),
        (Exact(rfc8445::IceControlled::ATTR_TYPE as u64), Assigned, "ICE-CONTROLLED", "ICE controlled role and its tie-breaker."),
        (Exact(rfc8445::IceControlling::ATTR_TYPE as u64), Assigned, "ICE-CONTROLLING", "ICE controlling role and its tie-breaker."),
        (Exact(0x802B), Assigned, "RESPONSE-ORIGIN", "Address used to originate a discovery response."),
        (Exact(0x802C), Assigned, "OTHER-ADDRESS", "Alternate address for discovery tests."),
        (Exact(0x802D), Assigned, "ECN-CHECK STUN", "Explicit congestion notification check."),
        (Exact(0x802E), Assigned, "THIRD-PARTY-AUTHORIZATION", "Identifies the third-party authorization server."),
        (Exact(0x802F), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(0x8030), Assigned, "MOBILITY-TICKET", "Ticket for moving a TURN allocation."),
        (Range(0x8031, 0xBFFF), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(0xC000), Assigned, "CISCO-STUN-FLOWDATA", "Cisco flow data extension."),
        (Exact(0xC001), Assigned, "ENF-FLOW-DESCRIPTION", "ENF flow description extension."),
        (Exact(0xC002), Assigned, "ENF-NETWORK-STATUS", "ENF network status extension."),
        (Exact(0xC003), Assigned, "CISCO-WEBEX-FLOW-INFO", "Cisco Webex flow information extension."),
        (Range(0xC004, 0xC055), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(0xC056), Assigned, "CITRIX-TRANSACTION-ID", "Citrix transaction identifier extension."),
        (Exact(0xC057), Assigned, "GOOG-NETWORK-INFO", "Google network information extension."),
        (Exact(0xC058), Assigned, "GOOG-LAST-ICE-CHECK-RECEIVED", "Google last received ICE check extension."),
        (Exact(0xC059), Assigned, "GOOG-MISC-INFO", "Google miscellaneous information extension."),
        (Exact(0xC05A), Assigned, "GOOG-OBSOLETE-1", "Obsolete Google extension with a registered identifier."),
        (Exact(0xC05B), Assigned, "GOOG-CONNECTION-ID", "Google connection identifier extension."),
        (Exact(0xC05C), Assigned, "GOOG-DELTA", "Google delta extension."),
        (Exact(0xC05D), Assigned, "GOOG-DELTA-ACK", "Acknowledges a Google delta."),
        (Exact(0xC05E), Assigned, "GOOG-DELTA-SYNC-REQ", "Requests synchronization of Google deltas."),
        (Exact(0xC05F), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(0xC060), Assigned, "GOOG-MESSAGE-INTEGRITY-32", "Google 32-bit message integrity extension."),
        (Range(0xC061, 0xC06F), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
        (Exact(0xC070), Assigned, "META-DTLS-IN-STUN", "Meta DTLS encapsulation extension."),
        (Exact(0xC071), Assigned, "META-DTLS-IN-STUN-ACKNOWLEDGEMENT", "Acknowledges the Meta DTLS encapsulation extension."),
        (Range(0xC072, 0xFFFF), Unassigned, "Unassigned", "No STUN attribute is registered for this code space."),
    ]
}

/// Raw STUN Attribute TLV.
///
/// `value` stores the unpadded payload bytes; [`WireEncode`] writes `value.len()` as
/// the 16-bit Length field and appends 0-3 zero bytes to align on a 4-byte boundary.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stun_raw_attribute", spec = media_standards::RFC8489, syntax = "14")]
#[wire_transient(
    length,
    domain = Numeric,
    unit = "bytes",
    doc = "Byte length of the unpadded attribute value, excluding the 4-byte TLV header and alignment padding."
)]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Up to three bytes align the next attribute to a four-byte boundary."
)]
pub struct RawAttribute {
    /// 16-bit attribute type code (0x0000-0x7FFF comprehension-required, 0x8000-0xFFFF comprehension-optional).
    #[wire(values = AttributeType, hex)]
    pub attr_type: u16,
    /// Unpadded bytes retained until the caller selects an attribute decoder by type.
    #[wire(domain = Opaque)]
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
