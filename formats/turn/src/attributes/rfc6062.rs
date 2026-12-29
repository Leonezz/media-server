//! RFC 6062 Traversal Using Relays around NAT (TURN) Extensions for TCP Allocations.

use stun_formats::{
    attributes::StunAttributeExt,
    errors::{StunMessageError, StunMessageResult},
    header::TransactionId,
};
use wire_codec::{ByteCursor, StructSchema, WireInspect, WireSchema};

pub use stun_formats::attributes::turn::ATTR_CONNECTION_ID;

/// TURN `CONNECTION-ID` attribute (0x002A) identifying a peer TCP data connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(
    name = "turn_connection_id",
    spec = media_standards::RFC6062,
    syntax = "6.2.1"
)]
pub struct ConnectionId {
    /// 32-bit unsigned identifier assigned by the server to a peer TCP connection.
    #[wire(domain = Identifier)]
    pub id: u32,
}

impl ConnectionId {
    pub const fn new(id: u32) -> Self {
        Self { id }
    }

    pub const fn value(self) -> u32 {
        self.id
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> StunMessageResult<Self> {
        let id = cursor.u32_be(Self::F.id)?;
        if cursor.has_remaining() {
            return Err(StunMessageError::InvalidAttribute(format!(
                "CONNECTION-ID expects 4 bytes, got {} trailing",
                cursor.remaining()
            )));
        }
        Ok(Self { id })
    }
}

impl WireInspect for ConnectionId {
    type Error = StunMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire(cursor)
    }
}

impl StunAttributeExt for ConnectionId {
    const ATTR_TYPE: u16 = ATTR_CONNECTION_ID;

    fn decode_value(value: &[u8], _tx_id: &TransactionId) -> StunMessageResult<Self> {
        let mut reader = wire_codec::ByteReader::from_slice(value);
        Self::decode_wire(&mut reader)
    }

    fn encode_value(&self, _tx_id: &TransactionId) -> StunMessageResult<Vec<u8>> {
        Ok(self.id.to_be_bytes().to_vec())
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    #[test]
    fn connection_id_roundtrip_and_inspect_spans() {
        let tx = TransactionId::new_random();
        let original = ConnectionId::new(0xDEADBEEF);
        let encoded = original.encode_value(&tx).unwrap();
        assert_eq!(encoded, [0xDE, 0xAD, 0xBE, 0xEF]);

        let decoded = ConnectionId::decode_value(&encoded, &tx).unwrap();
        assert_eq!(decoded, original);

        let report = ConnectionId::inspect_bytes(Bytes::from(encoded.clone()));
        assert_eq!(report.parsed.unwrap(), original);
        assert_eq!(
            report.tree.find_by_path("id").unwrap().span.byte_range(),
            0..4
        );

        let short = ConnectionId::inspect_bytes(Bytes::copy_from_slice(&encoded[..3]));
        let inspect_err = short.parsed.unwrap_err();
        let decode_err = ConnectionId::decode_value(&encoded[..3], &tx).unwrap_err();
        assert!(matches!(
            inspect_err,
            StunMessageError::Wire(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
        assert!(matches!(
            decode_err,
            StunMessageError::Wire(wire_codec::WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(
            short.tree.find_by_path("id").unwrap().status,
            wire_codec::NodeStatus::Truncated
        );

        assert!(ConnectionId::decode_value(&[1, 2, 3, 4, 5], &tx).is_err());
    }
}
