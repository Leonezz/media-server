//! IANA Real-Time Transport Protocol (RTP) Parameters Registry
//! (`https://www.iana.org/assignments/rtp-parameters/rtp-parameters.xhtml`).

use std::{fmt, ops::RangeInclusive};

use wire_codec::{SpecRef, ValueInfo, ValueKey, ValueStatus};

use crate::{
    errors::{IanaFormatError, IanaFormatResult},
    media_types::MediaTopLevelType,
};

/// Lowest dynamic RTP payload type defined by RFC 3551 §6 (`96`).
pub const DYNAMIC_PAYLOAD_TYPE_MIN: u8 = 96;
/// Highest dynamic RTP payload type defined by RFC 3551 §6 (`127`).
pub const DYNAMIC_PAYLOAD_TYPE_MAX: u8 = 127;
/// Dynamic RTP payload type range (`96..=127`, RFC 3551 §6).
pub const DYNAMIC_PAYLOAD_TYPE_RANGE: RangeInclusive<u8> =
    DYNAMIC_PAYLOAD_TYPE_MIN..=DYNAMIC_PAYLOAD_TYPE_MAX;
/// RTP payload types reserved for RTCP conflict avoidance (`72..=76`, RFC 3551 §6 / RFC 5761 §4).
pub const RTCP_CONFLICT_AVOIDANCE_PT_RANGE: RangeInclusive<u8> = 72..=76;
/// Second-octet value range identifying RTCP packets on an `rtcp-mux` port (`192..=223`, RFC 5761 §4).
pub const RFC5761_RTCP_DEMUX_RANGE: RangeInclusive<u8> = 192..=223;

#[inline]
pub const fn is_dynamic_payload_type(pt: u8) -> bool {
    pt >= DYNAMIC_PAYLOAD_TYPE_MIN && pt <= DYNAMIC_PAYLOAD_TYPE_MAX
}

#[inline]
pub const fn is_rfc5761_rtcp_packet_type(byte1: u8) -> bool {
    byte1 >= *RFC5761_RTCP_DEMUX_RANGE.start() && byte1 <= *RFC5761_RTCP_DEMUX_RANGE.end()
}

/// RFC 5761 §4 excludes PT 64–95: with M set their second octet
/// falls in the RTCP demultiplexing range.
#[inline]
pub const fn is_rfc5761_mux_payload_type(pt: u8) -> bool {
    const RTP_MARKER: u8 = 1 << 7;
    pt <= DYNAMIC_PAYLOAD_TYPE_MAX && !is_rfc5761_rtcp_packet_type(pt | RTP_MARKER)
}

/// Entry from IANA `RTP Payload types (PT) for standard audio and video encodings - Closed`
/// (RFC 3551 §6 Tables 4 & 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticRtpPayloadTypeInfo {
    pub pt: u8,
    pub encoding_name: &'static str,
    /// `Some(Audio)` / `Some(Video)` for single-medium encodings; `None` for combined audio/video (e.g. `MP2T`).
    pub media_type: Option<MediaTopLevelType>,
    pub clock_rate: u32,
    pub channels: Option<u8>,
    pub refs: &'static [SpecRef],
}

pub const REGISTERED_STATIC_RTP_PAYLOAD_TYPES: &[StaticRtpPayloadTypeInfo] = &[
    StaticRtpPayloadTypeInfo {
        pt: 0,
        encoding_name: "PCMU",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 3,
        encoding_name: "GSM",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 4,
        encoding_name: "G723",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 5,
        encoding_name: "DVI4",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 6,
        encoding_name: "DVI4",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 16_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 7,
        encoding_name: "LPC",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 8,
        encoding_name: "PCMA",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 9,
        encoding_name: "G722",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 10,
        encoding_name: "L16",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 44_100,
        channels: Some(2),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 11,
        encoding_name: "L16",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 44_100,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 12,
        encoding_name: "QCELP",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 13,
        encoding_name: "CN",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4", RFC3389),
    },
    StaticRtpPayloadTypeInfo {
        pt: 14,
        encoding_name: crate::media_types::SUBTYPE_MPA,
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 4", RFC2250),
    },
    StaticRtpPayloadTypeInfo {
        pt: 15,
        encoding_name: "G728",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 16,
        encoding_name: "DVI4",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 11_025,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 17,
        encoding_name: "DVI4",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 22_050,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 18,
        encoding_name: "G729",
        media_type: Some(MediaTopLevelType::Audio),
        clock_rate: 8_000,
        channels: Some(1),
        refs: refs!(RFC3551 => "Table 4"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 25,
        encoding_name: "CelB",
        media_type: Some(MediaTopLevelType::Video),
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 5", RFC2029),
    },
    StaticRtpPayloadTypeInfo {
        pt: 26,
        encoding_name: "JPEG",
        media_type: Some(MediaTopLevelType::Video),
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 5", RFC2435),
    },
    StaticRtpPayloadTypeInfo {
        pt: 28,
        encoding_name: "nv",
        media_type: Some(MediaTopLevelType::Video),
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 5"),
    },
    StaticRtpPayloadTypeInfo {
        pt: 31,
        encoding_name: "H261",
        media_type: Some(MediaTopLevelType::Video),
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 5", RFC4587),
    },
    StaticRtpPayloadTypeInfo {
        pt: 32,
        encoding_name: "MPV",
        media_type: Some(MediaTopLevelType::Video),
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 5", RFC2250),
    },
    StaticRtpPayloadTypeInfo {
        pt: 33,
        encoding_name: "MP2T",
        media_type: None,
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 5", RFC2250),
    },
    StaticRtpPayloadTypeInfo {
        pt: 34,
        encoding_name: "H263",
        media_type: Some(MediaTopLevelType::Video),
        clock_rate: 90_000,
        channels: None,
        refs: refs!(RFC3551 => "Table 5", RFC2190),
    },
];

pub fn from_static_payload_type(pt: u8) -> Option<&'static StaticRtpPayloadTypeInfo> {
    REGISTERED_STATIC_RTP_PAYLOAD_TYPES
        .iter()
        .find(|item| item.pt == pt)
}

/// IANA `RTCP Control Packet types (PT)` registry
/// (`https://www.iana.org/assignments/rtp-parameters/rtp-parameters.xhtml#rtp-parameters-4`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct RtcpPacketType(u8);

impl RtcpPacketType {
    pub const SR: Self = Self(RTCP_PT_SR);
    pub const RR: Self = Self(RTCP_PT_RR);
    pub const SDES: Self = Self(RTCP_PT_SDES);
    pub const BYE: Self = Self(RTCP_PT_BYE);
    pub const APP: Self = Self(RTCP_PT_APP);
    pub const RTPFB: Self = Self(RTCP_PT_RTPFB);
    pub const PSFB: Self = Self(RTCP_PT_PSFB);
    pub const XR: Self = Self(RTCP_PT_XR);

    pub fn new(value: u8) -> IanaFormatResult<Self> {
        if from_rtcp_packet_type_number(value).is_some() {
            Ok(Self(value))
        } else {
            Err(IanaFormatError::UnknownRtcpPacketType(value))
        }
    }

    pub const fn inner(self) -> u8 {
        self.0
    }
}

impl fmt::Display for RtcpPacketType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(info) = from_rtcp_packet_type_number(self.0) {
            write!(f, "{}({})", info.abbrev, info.value)
        } else {
            write!(f, "unknown({})", self.0)
        }
    }
}

impl fmt::Debug for RtcpPacketType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(info) = from_rtcp_packet_type_number(self.0) {
            f.debug_struct("RtcpPacketType")
                .field("value", &info.value)
                .field("abbrev", &info.abbrev)
                .field("name", &info.name)
                .field("refs", &info.refs)
                .finish()
        } else {
            write!(f, "unknown({})", self.0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtcpPacketTypeInfo {
    pub value: u8,
    pub abbrev: &'static str,
    pub name: &'static str,
    pub refs: &'static [SpecRef],
}

/// RFC 3550 §6.4.1: Sender Report (`200`).
pub const RTCP_PT_SR: u8 = 200;
/// RFC 3550 §6.4.2: Receiver Report (`201`).
pub const RTCP_PT_RR: u8 = 201;
/// RFC 3550 §6.5: Source Description (`202`).
pub const RTCP_PT_SDES: u8 = 202;
/// RFC 3550 §6.6: Goodbye (`203`).
pub const RTCP_PT_BYE: u8 = 203;
/// RFC 3550 §6.7: Application-Defined (`204`).
pub const RTCP_PT_APP: u8 = 204;
/// RFC 4585 §6.1: Generic RTP Feedback (`205`).
pub const RTCP_PT_RTPFB: u8 = 205;
/// RFC 4585 §6.1: Payload-Specific Feedback (`206`).
pub const RTCP_PT_PSFB: u8 = 206;
/// RFC 3611: RTCP Extended Report (`207`).
pub const RTCP_PT_XR: u8 = 207;

pub const REGISTERED_RTCP_PACKET_TYPES: &[RtcpPacketTypeInfo] = &[
    RtcpPacketTypeInfo {
        value: 192,
        abbrev: "FIR",
        name: "Full INTRA-frame Request (Historic)",
        refs: refs!(RFC2032),
    },
    RtcpPacketTypeInfo {
        value: 193,
        abbrev: "NACK",
        name: "Negative Acknowledgement (Historic)",
        refs: refs!(RFC2032),
    },
    RtcpPacketTypeInfo {
        value: 194,
        abbrev: "SMPTETC",
        name: "SMPTE time-code mapping",
        refs: refs!(RFC5484),
    },
    RtcpPacketTypeInfo {
        value: 195,
        abbrev: "IJ",
        name: "Extended inter-arrival jitter report",
        refs: refs!(RFC5450),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_SR,
        abbrev: "SR",
        name: "Sender Report",
        refs: refs!(RFC3550 => "6.4.1"),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_RR,
        abbrev: "RR",
        name: "Receiver Report",
        refs: refs!(RFC3550 => "6.4.2"),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_SDES,
        abbrev: "SDES",
        name: "Source Description",
        refs: refs!(RFC3550 => "6.5"),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_BYE,
        abbrev: "BYE",
        name: "Goodbye",
        refs: refs!(RFC3550 => "6.6"),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_APP,
        abbrev: "APP",
        name: "Application-Defined",
        refs: refs!(RFC3550 => "6.7"),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_RTPFB,
        abbrev: "RTPFB",
        name: "Generic RTP Feedback",
        refs: refs!(RFC4585 => "6.1"),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_PSFB,
        abbrev: "PSFB",
        name: "Payload-specific Feedback",
        refs: refs!(RFC4585 => "6.1"),
    },
    RtcpPacketTypeInfo {
        value: RTCP_PT_XR,
        abbrev: "XR",
        name: "Extended Report",
        refs: refs!(RFC3611),
    },
    RtcpPacketTypeInfo {
        value: 208,
        abbrev: "AVB",
        name: "AVB RTCP Packet",
        refs: refs!(IEEE_1733_2011),
    },
    RtcpPacketTypeInfo {
        value: 209,
        abbrev: "RSI",
        name: "Receiver Summary Information",
        refs: refs!(RFC5760),
    },
    RtcpPacketTypeInfo {
        value: 210,
        abbrev: "TOKEN",
        name: "Port Mapping",
        refs: refs!(RFC6284),
    },
    RtcpPacketTypeInfo {
        value: 211,
        abbrev: "IDMS",
        name: "IDMS Settings",
        refs: refs!(RFC7272),
    },
    RtcpPacketTypeInfo {
        value: 212,
        abbrev: "RGRS",
        name: "Reporting Group Reporting Sources",
        refs: refs!(RFC8861),
    },
    RtcpPacketTypeInfo {
        value: 213,
        abbrev: "SNM",
        name: "Splicing Notification Message",
        refs: refs!(RFC8286),
    },
];

pub fn from_rtcp_packet_type_number(value: u8) -> Option<&'static RtcpPacketTypeInfo> {
    REGISTERED_RTCP_PACKET_TYPES
        .iter()
        .find(|item| item.value == value)
}

/// IANA `RTP Compact Header Extensions` and `RTP SDES Compact Header Extensions` sub-registries
/// (`https://www.iana.org/assignments/rtp-parameters/rtp-parameters.xhtml#rtp-parameters-10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeaderExtensionInfo {
    pub uri: &'static str,
    pub description: &'static str,
    pub refs: &'static [SpecRef],
}

/// RFC 6464: Client-to-Mixer Audio Level Indication (`urn:ietf:params:rtp-hdrext:ssrc-audio-level`).
pub const RTP_HDREXT_SSRC_AUDIO_LEVEL: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";
/// RFC 6465: Mixer-to-Client Audio Level Indication (`urn:ietf:params:rtp-hdrext:csrc-audio-level`).
pub const RTP_HDREXT_CSRC_AUDIO_LEVEL: &str = "urn:ietf:params:rtp-hdrext:csrc-audio-level";
/// RFC 5450: Transmission Time Offsets (`urn:ietf:params:rtp-hdrext:toffset`).
pub const RTP_HDREXT_TOFFSET: &str = "urn:ietf:params:rtp-hdrext:toffset";
/// RFC 9626: Video Frame Marking (`urn:ietf:params:rtp-hdrext:video-frame-marking`).
pub const RTP_HDREXT_VIDEO_FRAME_MARKING: &str = "urn:ietf:params:rtp-hdrext:video-frame-marking";
/// RFC 8843 §15: Media Identification (`mid`) SDES RTP Header Extension (`urn:ietf:params:rtp-hdrext:sdes:mid`).
pub const RTP_HDREXT_SDES_MID: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";
/// RFC 8852 §4.1: `RtpStreamId` (`rid`) SDES RTP Header Extension (`urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id`).
pub const RTP_HDREXT_SDES_RTP_STREAM_ID: &str = "urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id";
/// RFC 8852 §4.2: `RepairedRtpStreamId` SDES RTP Header Extension (`urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id`).
pub const RTP_HDREXT_SDES_REPAIRED_RTP_STREAM_ID: &str =
    "urn:ietf:params:rtp-hdrext:sdes:repaired-rtp-stream-id";

pub const REGISTERED_RTP_HEADER_EXTENSIONS: &[RtpHeaderExtensionInfo] = &[
    RtpHeaderExtensionInfo {
        uri: RTP_HDREXT_TOFFSET,
        description: "Transmission Time offsets",
        refs: refs!(RFC5450),
    },
    RtpHeaderExtensionInfo {
        uri: RTP_HDREXT_SSRC_AUDIO_LEVEL,
        description: "Client-to-Mixer Audio Level Indication",
        refs: refs!(RFC6464),
    },
    RtpHeaderExtensionInfo {
        uri: RTP_HDREXT_CSRC_AUDIO_LEVEL,
        description: "Mixer-to-Client Audio Level Indication",
        refs: refs!(RFC6465),
    },
    RtpHeaderExtensionInfo {
        uri: RTP_HDREXT_VIDEO_FRAME_MARKING,
        description: "Video Frame Marking",
        refs: refs!(RFC9626),
    },
    RtpHeaderExtensionInfo {
        uri: RTP_HDREXT_SDES_MID,
        description: "Media Identification (mid)",
        refs: refs!(RFC8843),
    },
    RtpHeaderExtensionInfo {
        uri: RTP_HDREXT_SDES_RTP_STREAM_ID,
        description: "RTP Stream Identifier (rid)",
        refs: refs!(RFC8852),
    },
    RtpHeaderExtensionInfo {
        uri: RTP_HDREXT_SDES_REPAIRED_RTP_STREAM_ID,
        description: "Repaired RTP Stream Identifier",
        refs: refs!(RFC8852),
    },
];

const fn payload_range(
    key: ValueKey,
    status: ValueStatus,
    label: &'static str,
    summary: &'static str,
) -> ValueInfo {
    const PROFILE: &[SpecRef] = refs!(RFC3551 => "6");
    ValueInfo {
        key,
        label,
        summary: Some(summary),
        status,
        refs: PROFILE,
    }
}

// Only static assignments appear in from_static_payload_type(). These other
// RTP/AVP code points have no fixed encoding, clock rate or channel count.
const OTHER_PAYLOAD_TYPES: &[ValueInfo] = &[
    payload_range(
        ValueKey::Range(1, 2),
        ValueStatus::Reserved,
        "Reserved",
        "Reserved audio payload types.",
    ),
    payload_range(
        ValueKey::Exact(19),
        ValueStatus::Reserved,
        "Reserved",
        "Reserved audio payload type.",
    ),
    payload_range(
        ValueKey::Range(20, 23),
        ValueStatus::Unassigned,
        "Unassigned",
        "No static audio assignment.",
    ),
    payload_range(
        ValueKey::Exact(24),
        ValueStatus::Unassigned,
        "Unassigned",
        "No static video assignment.",
    ),
    payload_range(
        ValueKey::Exact(27),
        ValueStatus::Unassigned,
        "Unassigned",
        "No static video assignment.",
    ),
    payload_range(
        ValueKey::Range(29, 30),
        ValueStatus::Unassigned,
        "Unassigned",
        "No static video assignment.",
    ),
    payload_range(
        ValueKey::Range(35, 71),
        ValueStatus::Unassigned,
        "Unassigned",
        "No static assignment.",
    ),
    payload_range(
        ValueKey::Range(72, 76),
        ValueStatus::Reserved,
        "Reserved",
        "Avoids conflicts with RTCP packet types.",
    ),
    payload_range(
        ValueKey::Range(77, 95),
        ValueStatus::Unassigned,
        "Unassigned",
        "No static assignment.",
    ),
    payload_range(
        ValueKey::Range(
            DYNAMIC_PAYLOAD_TYPE_MIN as u64,
            DYNAMIC_PAYLOAD_TYPE_MAX as u64,
        ),
        ValueStatus::Dynamic,
        "Dynamic",
        "Interpret using the payload type binding for this session.",
    ),
];

inspect_registry!(
    StaticRtpPayloadTypeInfo,
    "rtp.avp.payload_type",
    IANA_RTP_PARAMETERS,
    REGISTERED_STATIC_RTP_PAYLOAD_TYPES,
    |row| ValueInfo {
        key: ValueKey::Exact(row.pt as u64),
        label: row.encoding_name,
        summary: None,
        status: ValueStatus::Assigned,
        refs: row.refs,
    },
    OTHER_PAYLOAD_TYPES
);

inspect_registry!(
    RtcpPacketType,
    "rtcp.packet_type",
    IANA_RTP_PARAMETERS,
    REGISTERED_RTCP_PACKET_TYPES,
    |row| ValueInfo {
        key: ValueKey::Exact(row.value as u64),
        label: row.abbrev,
        summary: Some(row.name),
        status: ValueStatus::Assigned,
        refs: row.refs,
    }
);

inspect_registry!(
    RtpHeaderExtensionInfo,
    "rtp.header_extension_uri",
    IANA_RTP_PARAMETERS,
    REGISTERED_RTP_HEADER_EXTENSIONS,
    |row| ValueInfo {
        key: ValueKey::Text(row.uri),
        label: row.description,
        summary: None,
        status: ValueStatus::Assigned,
        refs: row.refs,
    }
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_static_pt_and_rtcp_registries() {
        assert_eq!(
            from_static_payload_type(0).map(|i| i.encoding_name),
            Some("PCMU")
        );
        assert_eq!(
            from_static_payload_type(33).map(|i| i.encoding_name),
            Some("MP2T")
        );
        assert!(!is_dynamic_payload_type(95));
        assert!(is_dynamic_payload_type(96));
        assert!(is_dynamic_payload_type(127));
        assert!(!is_dynamic_payload_type(128));

        assert!(!is_rfc5761_rtcp_packet_type(191));
        assert!(is_rfc5761_rtcp_packet_type(192));
        assert!(is_rfc5761_rtcp_packet_type(200));
        assert!(is_rfc5761_rtcp_packet_type(223));
        assert!(!is_rfc5761_rtcp_packet_type(224));
        for pt in u8::MIN..=u8::MAX {
            assert_eq!(
                is_rfc5761_mux_payload_type(pt),
                matches!(pt, 0..=63 | 96..=127)
            );
        }

        assert_eq!(RtcpPacketType::new(200).unwrap(), RtcpPacketType::SR);
        assert_eq!(RtcpPacketType::new(205).unwrap(), RtcpPacketType::RTPFB);
        assert!(RtcpPacketType::new(250).is_err());
    }
}
