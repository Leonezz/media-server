use core::time;
use std::borrow::Cow;

use wire_codec::{InspectLabel, InspectValues, ValueInfo, ValueTable, WireSchema};

pub mod consts;
pub mod digest;
pub mod errors;
pub mod reader;
pub mod writer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtmp_c0s0_packet", spec = media_standards::ADOBE_RTMP, syntax = "5.2.2")]
pub struct C0S0Packet {
    /// 1-byte RTMP protocol version identifier sent in C0/S0 (3 for standard RTMP).
    #[wire(values = Version)]
    pub version: Version,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rtmp_c1s1_packet", spec = media_standards::ADOBE_RTMP, syntax = "5.2.3")]
pub struct C1S1Packet {
    /// Sender's initial timestamp in milliseconds, used as the epoch for its subsequent RTMP chunks.
    #[wire(domain = Numeric, unit = "ms")]
    pub timestamp: time::Duration,
    /// Big-endian 32-bit field set to zero in the simple handshake (or version indicator in complex handshakes).
    #[wire(domain = Contextual)]
    pub zeros: u32,
    /// 1528-byte random payload distinguishing this peer's handshake from other connections.
    #[wire(domain = Bytes)]
    pub random_bytes: [u8; 1528],
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rtmp_c2s2_packet", spec = media_standards::ADOBE_RTMP, syntax = "5.2.4")]
pub struct C2S2Packet {
    /// Big-endian 32-bit timestamp in milliseconds echoed from the peer's C1 or S1 packet.
    #[wire(domain = Numeric, unit = "ms")]
    pub timestamp: time::Duration,
    /// Local time in milliseconds when the peer's C1 or S1 was read, measured against the sender's handshake epoch.
    #[wire(domain = Numeric, unit = "ms")]
    pub timestamp2: time::Duration,
    /// 1528-byte echo of the peer's C1 or S1 random_bytes confirming handshake receipt.
    #[wire(domain = Bytes)]
    pub random_echo: [u8; 1528],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V0 = 0,
    V1 = 1,
    V2 = 2,
    V3 = 3,
}

// A complete C0/S0 byte can be classified even when it cannot construct a Version.
wire_codec::value_table! {
    HandshakeVersions, "rtmp.handshake_version", media_standards::ADOBE_RTMP, "5.2.2",
    [
        (Exact(Version::V0 as u64), Deprecated, "V0", "Legacy proprietary version 0."),
        (Exact(Version::V1 as u64), Deprecated, "V1", "Legacy proprietary version 1."),
        (Exact(Version::V2 as u64), Deprecated, "V2", "Legacy proprietary version 2."),
        (Exact(Version::V3 as u64), Assigned, "V3", "Standard RTMP handshake version."),
        (Range(4, 31), Reserved, "Reserved", "Reserved for future RTMP versions."),
        (Range(32, 255), Forbidden, "Forbidden", "Disallowed to distinguish RTMP from text protocols."),
    ]
}

impl InspectValues for Version {
    const TABLE: &'static ValueTable = HandshakeVersions::TABLE;
}

impl InspectLabel for Version {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|info| Cow::Borrowed(info.label))
    }

    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(*self as u64)
    }
}

impl From<Version> for u8 {
    fn from(value: Version) -> Self {
        match value {
            Version::V0 => 0,
            Version::V1 => 1,
            Version::V2 => 2,
            Version::V3 => 3,
        }
    }
}

/// +-------------+                +-------------+
/// |    Client   | TCP/IP Network |    Server   |
/// +-------------+       |        +-------------+
///        |              |               |
///  Uninitialized        |         Uninitialized
///        |      C0      |               |
///        |------------->|        C0     |
///        |              |-------------->|
///        |      C1      |               |
///        |------------->|        S0     |
///        |              |<--------------|
///        |              |        S1     |
///  Version sent         |<--------------|
///        |      S0      |               |
///        |<-------------|               |
///        |      S1      |               |
///        |<-------------|         Version sent
///        |              |        C1     |
///        |              |-------------->|
///        |      C2      |               |
///        |------------->|        S2     |
///        |              |<--------------|
///     Ack sent          |            Ack Sent
///        |      S2      |               |
///        |<-------------|               |
///        |              |        C2     |
///        |              |-------------->|
///   Handshake Done      |          Handshake Done
///        |              |               |
///     Pictorial Representation of Handshake
#[derive(PartialEq, Eq)]
pub enum HandshakeClientState {
    Uninitialized,
    C0C1Rent,
    S0S1Recived,
    AckSent,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeServerState {
    Uninitialized,
    C0C1Recived,
    S0S1S2Sent,
    Done,
}

pub const RTMP_VERSION: Version = Version::V3;

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{SyntaxValue, ValueStatus, WireDecode, WireInspect};

    #[test]
    fn version_byte_preserves_deprecated_reserved_and_forbidden_ranges() {
        for (byte, expected, status) in [
            (0, Some(Version::V0), ValueStatus::Deprecated),
            (1, Some(Version::V1), ValueStatus::Deprecated),
            (2, Some(Version::V2), ValueStatus::Deprecated),
            (3, Some(Version::V3), ValueStatus::Assigned),
            (4, None, ValueStatus::Reserved),
            (31, None, ValueStatus::Reserved),
            (32, None, ValueStatus::Forbidden),
            (255, None, ValueStatus::Forbidden),
        ] {
            let report = C0S0Packet::inspect_slice(&[byte]);
            assert_eq!(report.parsed.ok().map(|p| p.version), expected);
            assert_eq!(
                C0S0Packet::decode_exact(&[byte][..])
                    .ok()
                    .map(|p| p.version),
                expected
            );
            let node = report.tree.find_by_path("version").unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(byte.into()));
            assert_eq!(node.value_info().unwrap().status, status);
            if let Some(version) = expected {
                assert_eq!(version.value_info(), node.value_info());
            }
        }
        assert!(Version::TABLE.lookup(256).is_none());
    }
}
