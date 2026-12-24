use core::time;

use wire_codec::WireSchema;

pub mod consts;
pub mod digest;
pub mod errors;
pub mod reader;
pub mod writer;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtmp_c0s0_packet", spec = media_standards::ADOBE_RTMP, syntax = "5.2.2")]
pub struct C0S0Packet {
    /// 1-byte RTMP protocol version identifier sent in C0/S0 (3 for standard RTMP).
    pub version: Version,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rtmp_c1s1_packet", spec = media_standards::ADOBE_RTMP, syntax = "5.2.3")]
pub struct C1S1Packet {
    /// Sender's initial timestamp in milliseconds, used as the epoch for its subsequent RTMP chunks.
    pub timestamp: time::Duration,
    /// Big-endian 32-bit field set to zero in the simple handshake (or version indicator in complex handshakes).
    pub zeros: u32,
    /// 1528-byte random payload distinguishing this peer's handshake from other connections.
    pub random_bytes: [u8; 1528],
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "rtmp_c2s2_packet", spec = media_standards::ADOBE_RTMP, syntax = "5.2.4")]
pub struct C2S2Packet {
    /// Big-endian 32-bit timestamp in milliseconds echoed from the peer's C1 or S1 packet.
    pub timestamp: time::Duration,
    /// Local time in milliseconds when the peer's C1 or S1 was read, measured against the sender's handshake epoch.
    pub timestamp2: time::Duration,
    /// 1528-byte echo of the peer's C1 or S1 random_bytes confirming handshake receipt.
    pub random_echo: [u8; 1528],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    V0 = 0,
    V1 = 1,
    V2 = 2,
    V3 = 3,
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
