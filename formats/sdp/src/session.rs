//! @see: RFC 8866 SDP: Session Description Protocol
use std::{
    fmt::{self, Write as _},
    net::IpAddr,
    str::FromStr,
};

use bytes::Buf;
use iana_formats::media_types::MediaTopLevelType;
use url::Url;
use wire_codec::{
    ByteReader, ByteWriter, InspectLabel, StructSchema, TextCursor, TextInspect, TextInspectWith,
    WireDecode, WireEncode, WireSchema,
};

use crate::{
    CRLF,
    attributes::{
        SDPAttribute,
        extension::{NoopSdpExtensionInspector, SdpAttributeExtension, SdpExtensionInspector},
        fmtp::FormatParameters,
        rtpmap::RtpMap,
    },
    errors::SDPError,
    reader::SessionDescriptionReader,
};

/// 5.1. Protocol Version ("v=")
/// v=0
pub type SDPVersion = u32;

/// 5.2. Origin ("o=")
/// o=<username> <sess-id> <sess-version> <nettype> <addrtype> <unicast-address>
#[derive(Debug, Default, Clone, InspectLabel)]
#[inspect(table = "sdp.net_type", spec = media_standards::RFC8866, clause = "8.2.6")]
pub enum SDPNetType {
    /// Internet network type.
    #[default]
    #[inspect(value = "IN")]
    IN,
    #[inspect(none)]
    Other(String),
}

impl From<SDPNetType> for String {
    fn from(value: SDPNetType) -> Self {
        format!("{}", value)
    }
}

impl From<&str> for SDPNetType {
    fn from(value: &str) -> Self {
        match value {
            "IN" => Self::IN,
            other => Self::Other(other.into()),
        }
    }
}

impl fmt::Display for SDPNetType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::IN => "IN",
                Self::Other(str) => str,
            }
        )
    }
}

#[derive(Debug, Default, Clone, InspectLabel)]
#[inspect(table = "sdp.addr_type", spec = media_standards::RFC8866, clause = "8.2.7")]
pub enum SDPAddrType {
    /// IPv4 address family.
    #[default]
    #[inspect(value = "IP4")]
    IP4,
    /// IPv6 address family.
    #[inspect(value = "IP6")]
    IP6,
    #[inspect(none)]
    Other(String),
}

impl From<SDPAddrType> for String {
    fn from(value: SDPAddrType) -> Self {
        format!("{}", value)
    }
}

impl From<&str> for SDPAddrType {
    fn from(value: &str) -> Self {
        match value {
            "IP4" => Self::IP4,
            "IP6" => Self::IP6,
            other => Self::Other(other.into()),
        }
    }
}

impl fmt::Display for SDPAddrType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::IP4 => "IP4",
                Self::IP6 => "IP6",
                Self::Other(str) => str,
            }
        )
    }
}

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "sdp_origin", spec = media_standards::RFC8866, syntax = "5.2")]
pub struct SDPOrigin {
    /// Originator username token on the creating host, or "-" when user IDs are unsupported.
    #[wire(domain = Identifier)]
    pub user_name: String,
    /// Numeric session identifier used with the other origin fields to uniquely identify the session.
    #[wire(domain = Identifier)]
    pub session_id: u64,
    /// Monotonic version number for this session description, incremented on session updates.
    #[wire(domain = Numeric)]
    pub session_version: u64,
    /// Network type of the originating host address (typically "IN" for Internet).
    #[wire(values = SDPNetType)]
    pub net_type: SDPNetType,
    /// Address type interpreting the unicast address field (typically "IP4" or "IP6").
    #[wire(values = SDPAddrType)]
    pub addr_type: SDPAddrType,
    /// Unicast IP address or FQDN of the host that created the session description.
    #[wire(domain = Identifier)]
    pub unicast_address: String,
}

impl fmt::Display for SDPOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "o={} {} {} {} {} {}{}",
            self.user_name,
            self.session_id,
            self.session_version,
            self.net_type,
            self.addr_type,
            self.unicast_address,
            CRLF
        )
    }
}

/// 5.3. Session Name ("s=")
/// s=<session name>
pub type SDPSessionName = String;

/// 5.4. Session Information ("i=")
/// i=<session information>
pub type SDPSessionInformation = String;

/// 5.5. URI ("u=")
/// u=<uri>
pub type SDPUri = Url;

/// 5.6. Email Address and Phone Number ("e=" and "p=")
/// e=<email-address>
/// p=<phone-number>
pub type SDPEmail = String;
pub type SDPPhoneNumber = String;

/// 5.7. Connection Information ("c=")
/// c=<nettype> <addrtype> <connection-address>
#[derive(Debug, Default, Clone)]
pub struct SDPAddress {
    pub address: String,
    pub ttl: Option<u64>,
    pub range: Option<u64>,
}

impl fmt::Display for SDPAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.address)?;
        if let Some(ttl) = self.ttl {
            write!(f, "/{}", ttl)?;
        }
        if let Some(range) = self.range {
            write!(f, "/{}", range)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "sdp_connection", spec = media_standards::RFC8866, syntax = "5.7")]
#[wire_transient(
    address,
    domain = Identifier,
    doc = "Base unicast or multicast IP address or FQDN before any slash-delimited multicast parameters."
)]
#[wire_transient(
    ttl,
    domain = Numeric,
    doc = "IPv4 multicast time-to-live from 0 to 255, written after the first slash and omitted for IPv6."
)]
#[wire_transient(
    range,
    domain = Numeric,
    doc = "Optional count of contiguous multicast addresses (after TTL for IPv4, or after the first slash for IPv6)."
)]
pub struct SDPConnectionInformation {
    /// Network type for the connection address (typically "IN" for Internet).
    #[wire(values = SDPNetType)]
    pub net_type: SDPNetType,
    /// Address type interpreting the connection address (typically "IP4" or "IP6").
    #[wire(values = SDPAddrType)]
    pub addr_type: SDPAddrType,
    /// Destination address with optional multicast TTL (IPv4 only) and contiguous address count.
    #[wire(domain = Structure)]
    pub connection_address: SDPAddress,
}

impl SDPConnectionInformation {
    pub fn unicast(ip: IpAddr) -> Self {
        Self {
            net_type: SDPNetType::IN,
            addr_type: if ip.is_ipv4() {
                SDPAddrType::IP4
            } else {
                SDPAddrType::IP6
            },
            connection_address: SDPAddress {
                address: ip.to_string(),
                ttl: None,
                range: None,
            },
        }
    }
}

impl fmt::Display for SDPConnectionInformation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "c={} {} {}{}",
            self.net_type, self.addr_type, self.connection_address, CRLF
        )
    }
}

#[derive(Debug, Clone, InspectLabel)]
#[inspect(table = "sdp.bw_type", spec = media_standards::RFC8866, clause = "5.8")]
pub enum SDPBandwidthType {
    /// Application-specific maximum bandwidth.
    #[inspect(value = "AS")]
    AS,
    /// Total bandwidth of the conference.
    #[inspect(value = "CT")]
    CT,
    #[inspect(none)]
    Other(String),
}

impl FromStr for SDPBandwidthType {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "AS" => Ok(Self::AS),
            "CT" => Ok(Self::CT),
            _ => Ok(Self::Other(s.to_owned())),
        }
    }
}

impl fmt::Display for SDPBandwidthType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::AS => "AS",
                Self::CT => "CT",
                Self::Other(str) => str,
            }
        )
    }
}

/// 5.8. Bandwidth Information ("b=")
/// b=<bwtype>:<bandwidth>
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "sdp_bandwidth", spec = media_standards::RFC8866, syntax = "5.8")]
pub struct SDPBandWidthInformation {
    /// Bandwidth modifier specifying how the limit is interpreted (e.g., CT for conference total or AS for application-specific).
    #[wire(values = SDPBandwidthType)]
    pub bw_type: SDPBandwidthType,
    /// Numeric bandwidth limit whose unit is determined by bw_type (kilobits per second for CT and AS).
    #[wire(domain = Numeric)]
    pub bandwidth: u64,
}

impl fmt::Display for SDPBandWidthInformation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "b={}:{}{}", self.bw_type, self.bandwidth, CRLF)
    }
}

/// 5.9. Time Active ("t=")
/// t=<start-time> <stop-time>
/// 5.10. Repeat Times ("r=")
/// r=<repeat interval> <active duration> <offsets from start-time>
#[derive(Debug, Clone)]
pub struct SDPRepeatTime {
    // in seconds
    pub interval: i64,
    // in seconds
    pub duration: i64,
    // in seconds
    pub offsets: Vec<i64>,
    pub time_zone_adjustment: Vec<SDPTimeZoneAdjustment>,
}

impl fmt::Display for SDPRepeatTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "r={} {}", self.interval, self.duration)?;
        self.offsets
            .iter()
            .try_for_each(|item| write!(f, " {}", item))?;
        write!(f, "{}", CRLF)?;
        if !self.time_zone_adjustment.is_empty() {
            write!(f, "z={}", self.time_zone_adjustment[0])?;
            self.time_zone_adjustment[1..]
                .iter()
                .try_for_each(|item| write!(f, " {}", item))?;
            write!(f, "{}", CRLF)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SDPTimeInformation {
    pub start_time: u64,
    pub stop_time: u64,
    pub repeat_times: Vec<SDPRepeatTime>,
}

impl SDPTimeInformation {
    pub fn permanent() -> Self {
        Self {
            start_time: 0,
            stop_time: 0,
            repeat_times: Vec::new(),
        }
    }
}

impl fmt::Display for SDPTimeInformation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "t={} {}", self.start_time, self.stop_time)?;
        write!(f, "{}", CRLF)?;
        if !self.repeat_times.is_empty() {
            self.repeat_times
                .iter()
                .try_for_each(|item| write!(f, "{}", item))?;
        }
        Ok(())
    }
}

/// 5.11. Time Zone Adjustment ("z=")
/// z=<adjustment time> <offset> <adjustment time> <offset> ....
#[derive(Debug, Clone)]
pub struct SDPTimeZoneAdjustment {
    pub adjustment_time: i64,
    // in seconds
    pub offset: i64,
}

impl fmt::Display for SDPTimeZoneAdjustment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.adjustment_time, self.offset)
    }
}

/// 5.12. Encryption Keys ("k=")
/// k=<method>
/// k=<method>:<encryption key>
/// obsolete
#[derive(Debug, Clone)]
pub struct SDPEncryptionKeys {
    pub method: String,
    pub key: Option<String>,
}

impl fmt::Display for SDPEncryptionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "k={}", self.method)?;
        if let Some(key) = &self.key {
            write!(f, ":{}{}", key, CRLF)?;
        } else {
            write!(f, "{}", CRLF)?;
        }
        Ok(())
    }
}

/// 5.14. Media Descriptions ("m=")
/// m=<media> <port> <proto> <fmt> ...
#[derive(Debug, Default, PartialEq, Eq, Clone, InspectLabel)]
#[inspect(table = "sdp.media_type", spec = media_standards::RFC8866, clause = "5.14")]
pub enum SDPMediaType {
    /// Audio stream.
    #[default]
    #[inspect(value = "audio")]
    Audio,
    /// Video stream.
    #[inspect(value = "video")]
    Video,
    /// Text stream.
    #[inspect(value = "text")]
    Text,
    /// Application data.
    #[inspect(value = "application")]
    Application,
    /// Messaging stream.
    #[inspect(value = "message")]
    Message,
    /// Image media.
    #[inspect(value = "image")]
    Image,
    #[inspect(none)]
    Other(String),
}

impl fmt::Display for SDPMediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Audio => MediaTopLevelType::Audio.as_str(),
            Self::Video => MediaTopLevelType::Video.as_str(),
            Self::Text => MediaTopLevelType::Text.as_str(),
            Self::Application => MediaTopLevelType::Application.as_str(),
            Self::Message => MediaTopLevelType::Message.as_str(),
            Self::Image => MediaTopLevelType::Image.as_str(),
            Self::Other(s) => s.as_str(),
        })
    }
}

impl From<&str> for SDPMediaType {
    fn from(value: &str) -> Self {
        match MediaTopLevelType::parse_str(value) {
            Some(MediaTopLevelType::Audio) => Self::Audio,
            Some(MediaTopLevelType::Video) => Self::Video,
            Some(MediaTopLevelType::Text) => Self::Text,
            Some(MediaTopLevelType::Application) => Self::Application,
            Some(MediaTopLevelType::Message) => Self::Message,
            Some(MediaTopLevelType::Image) => Self::Image,
            _ => Self::Other(value.to_owned()),
        }
    }
}

impl From<MediaTopLevelType> for SDPMediaType {
    fn from(top: MediaTopLevelType) -> Self {
        match top {
            MediaTopLevelType::Audio => Self::Audio,
            MediaTopLevelType::Video => Self::Video,
            MediaTopLevelType::Text => Self::Text,
            MediaTopLevelType::Application => Self::Application,
            MediaTopLevelType::Message => Self::Message,
            MediaTopLevelType::Image => Self::Image,
            other => Self::Other(other.as_str().to_owned()),
        }
    }
}

impl TryFrom<&SDPMediaType> for MediaTopLevelType {
    type Error = iana_formats::errors::IanaFormatError;

    fn try_from(media: &SDPMediaType) -> Result<Self, Self::Error> {
        match media {
            SDPMediaType::Audio => Ok(Self::Audio),
            SDPMediaType::Video => Ok(Self::Video),
            SDPMediaType::Text => Ok(Self::Text),
            SDPMediaType::Application => Ok(Self::Application),
            SDPMediaType::Message => Ok(Self::Message),
            SDPMediaType::Image => Ok(Self::Image),
            SDPMediaType::Other(other) => other.parse(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct SDPRangedPort {
    pub port: u16,
    pub range: Option<u16>,
}

impl From<u16> for SDPRangedPort {
    fn from(value: u16) -> Self {
        SDPRangedPort {
            port: value,
            range: None,
        }
    }
}

impl fmt::Display for SDPRangedPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.port)?;
        if let Some(range) = self.range {
            write!(f, "/{}", range)?;
        }
        Ok(())
    }
}

impl std::str::FromStr for SDPRangedPort {
    type Err = SDPError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if !value.contains('/') {
            return Ok(Self {
                port: value
                    .parse()
                    .map_err(|err| SDPError::integer("port", err))?,
                range: None,
            });
        }

        let fields: Vec<&str> = value.split('/').collect();
        if fields.len() != 2 {
            return Err(SDPError::SyntaxError("invalid ranged port"));
        }

        Ok(Self {
            port: fields[0]
                .parse()
                .map_err(|err| SDPError::integer("port", err))?,
            range: Some(
                fields[1]
                    .parse()
                    .map_err(|err| SDPError::integer("port_range", err))?,
            ),
        })
    }
}

impl TryFrom<&str> for SDPRangedPort {
    type Error = SDPError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl InspectLabel for SDPRangedPort {}

#[derive(Debug, Default, Clone, InspectLabel)]
#[inspect(table = "sdp.protocol", spec = media_standards::RFC8866, clause = "5.14")]
pub enum SDPMediaProtocol {
    /// Media carried directly over UDP.
    #[default]
    #[inspect(value = "udp")]
    UDP,
    /// RTP audio/video profile.
    #[inspect(value = "RTP/AVP")]
    RtpAvp,
    /// Secure RTP audio/video profile.
    #[inspect(value = "RTP/SAVP")]
    RtpSAvp,
    /// Secure RTP profile with RTCP feedback.
    #[inspect(value = "RTP/SAVPF")]
    RtpSAvpF,
    /// SCTP over DTLS over UDP.
    #[inspect(value = "UDP/DTLS/SCTP", spec = media_standards::RFC8841, clause = "4.2")]
    UdpDtlsSctp,
    /// Legacy spelling, outside the UDP/TCP tokens registered by RFC 8841.
    #[inspect(none)]
    DtlsSctp,
    #[inspect(none)]
    Other(String),
}

impl SDPMediaProtocol {
    pub fn is_savp(&self) -> bool {
        matches!(self, Self::RtpSAvp | Self::RtpSAvpF)
    }
}

impl fmt::Display for SDPMediaProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::UDP => "udp",
                Self::RtpAvp => "RTP/AVP",
                Self::RtpSAvp => "RTP/SAVP",
                Self::RtpSAvpF => "RTP/SAVPF",
                Self::UdpDtlsSctp => "UDP/DTLS/SCTP",
                Self::DtlsSctp => "DTLS/SCTP",
                Self::Other(str) => str,
            }
        )
    }
}

impl From<&str> for SDPMediaProtocol {
    fn from(value: &str) -> Self {
        match value {
            "udp" => Self::UDP,
            "RTP/AVP" => Self::RtpAvp,
            "RTP/SAVP" => Self::RtpSAvp,
            "RTP/SAVPF" => Self::RtpSAvpF,
            "UDP/DTLS/SCTP" => Self::UdpDtlsSctp,
            "DTLS/SCTP" => Self::DtlsSctp,
            other => Self::Other(other.to_owned()),
        }
    }
}

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "sdp_media_line", spec = media_standards::RFC8866, syntax = "5.14")]
pub struct SDPMediaLine {
    /// Top-level media type for this section (such as audio, video, text, or application).
    #[wire(values = SDPMediaType)]
    pub media_type: SDPMediaType,
    /// Transport port followed by an optional slash and port count. Zero normally rejects or disables this media section.
    #[wire(domain = Structure)]
    pub port: SDPRangedPort,
    /// Transport protocol profile for this media stream (such as udp, RTP/AVP, or RTP/SAVPF).
    #[wire(values = SDPMediaProtocol)]
    pub protocol: SDPMediaProtocol,
    /// Ordered media format identifiers indexed by position (RTP payload types in preference order for RTP profiles).
    #[wire(domain = Negotiated)]
    pub format: Vec<String>,
}

impl fmt::Display for SDPMediaLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "m={} {} {}", self.media_type, self.port, self.protocol)?;
        self.format
            .iter()
            .try_for_each(|item| write!(f, " {}", item))?;
        write!(f, "{}", CRLF)
    }
}

pub trait SDPAttrManager {
    fn attrs(&self) -> &[SDPAttribute];
    fn attrs_mut(&mut self) -> &mut Vec<SDPAttribute>;
    fn get_extension_attr<T>(&self) -> Option<T>
    where
        T: SdpAttributeExtension,
    {
        self.attrs().iter().find_map(|item| {
            if !T::match_attribute(item) {
                return None;
            }
            if let Ok(res) = T::try_from_attr(item) {
                return Some(res);
            }
            None
        })
    }
    fn get_all_extension_attr<T>(&self) -> Vec<T>
    where
        T: SdpAttributeExtension,
    {
        self.attrs()
            .iter()
            .flat_map(|item| {
                if !T::match_attribute(item) {
                    return vec![];
                }
                if let Ok(res) = T::try_from_attr(item) {
                    return vec![res];
                }
                vec![]
            })
            .collect()
    }
    fn set_extension_attr<T>(&mut self, attr: T)
    where
        T: SdpAttributeExtension,
    {
        self.attrs_mut().push(attr.into_attr());
    }
}

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "sdp_media", spec = media_standards::RFC8866, syntax = "5.14")]
pub struct SDPMediaDescription {
    /// Media header line ("m=") declaring the media type, port, transport protocol, and supported formats.
    #[wire(domain = Structure)]
    pub media_line: SDPMediaLine,
    /// Optional media-level title ("i=") providing human-readable information about this media stream.
    #[wire(domain = Text)]
    pub media_title: Option<SDPSessionInformation>,
    /// Media-level connection lines ("c=") indexed by appearance, overriding the session-level connection address.
    #[wire(domain = Structure)]
    pub connection_information: Vec<SDPConnectionInformation>,
    /// Media-level bandwidth lines ("b=") indexed by appearance, scoped to this media description.
    #[wire(domain = Structure)]
    pub bandwidth: Vec<SDPBandWidthInformation>,
    /// Optional obsolete media-level encryption key line ("k=") carrying a method and optional key.
    #[wire(domain = Structure)]
    pub encryption_key: Option<SDPEncryptionKeys>,
    /// Media-level attribute lines ("a=") indexed by appearance, scoping property, codec, and extension parameters to this media section.
    #[wire(domain = Structure)]
    pub attributes: Vec<SDPAttribute>,
}

impl SDPAttrManager for SDPMediaDescription {
    fn attrs(&self) -> &[SDPAttribute] {
        &self.attributes
    }

    fn attrs_mut(&mut self) -> &mut Vec<SDPAttribute> {
        &mut self.attributes
    }
}

/// Where the selected encoding and RTP clock came from. A static profile
/// supplies a mapping only when this media section has no explicit one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpMapSource {
    /// Zero-based index among all media-level attributes, including extensions.
    Attribute(usize),
    /// The applicable RTP profile supplied the mapping. No attribute exists.
    Static,
}

/// Positions in one media description, before filtering or ranking.
/// The caller owns the description identity and original media-section index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPayloadSource {
    /// Zero-based index in the original m= format list.
    pub format_index: usize,
    pub rtpmap: RtpMapSource,
    /// Index of the selected fmtp among all media-level attributes, if used.
    pub fmtp_index: Option<usize>,
}

/// An advertised payload and its parameters from a single m= section.
#[derive(Debug, Clone, Copy)]
pub struct RtpPayload<'a> {
    pub map: &'a RtpMap,
    pub fmtp: Option<&'a FormatParameters>,
    pub source: RtpPayloadSource,
}

impl SDPMediaDescription {
    /// Associate attributes by payload type, preserving m= order. Dynamic
    /// payloads lacking a mapping cannot be used. Equal repeats are harmless.
    pub fn rtp_payloads(&self) -> Result<Vec<RtpPayload<'_>>, SDPError> {
        self.rtp_payloads_with_static(&[])
    }

    /// The caller chooses the static mappings permitted by its RTP profile.
    /// Explicit declarations always win. Check all listed PTs for conflicts
    /// before exposing any candidate, including those without a usable map.
    pub fn rtp_payloads_with_static<'a>(
        &'a self,
        defaults: &'a [RtpMap],
    ) -> Result<Vec<RtpPayload<'a>>, SDPError> {
        let mut seen = [false; 128];
        let mut out = Vec::new();
        for (format_index, format) in self.media_line.format.iter().enumerate() {
            let Ok(pt) = format.parse::<u8>() else {
                continue;
            };
            if pt >= 128 || std::mem::replace(&mut seen[pt as usize], true) {
                continue;
            }
            let mut map: Option<(RtpMapSource, &RtpMap)> = None;
            let mut fmtp: Option<(usize, &FormatParameters)> = None;
            for (index, attr) in self.attributes.iter().enumerate() {
                match attr {
                    SDPAttribute::RtpMap(m) if m.payload_type == pt => {
                        if map.is_some_and(|(_, prev)| {
                            prev.clock_rate != m.clock_rate
                                || prev.encoding_params != m.encoding_params
                                || !prev.encoding_name.eq_ignore_ascii_case(&m.encoding_name)
                        }) {
                            return Err(SDPError::ConflictingPayload {
                                attribute: "rtpmap",
                                payload_type: pt,
                            });
                        }
                        map = Some((RtpMapSource::Attribute(index), m));
                    }
                    SDPAttribute::Fmtp(f) if f.fmt == pt => {
                        if fmtp.is_some_and(|(_, prev)| prev.params != f.params) {
                            return Err(SDPError::ConflictingPayload {
                                attribute: "fmtp",
                                payload_type: pt,
                            });
                        }
                        fmtp = Some((index, f));
                    }
                    _ => {}
                }
            }
            if let Some((rtpmap, map)) = map.or_else(|| {
                defaults
                    .iter()
                    .find(|m| m.payload_type == pt)
                    .map(|m| (RtpMapSource::Static, m))
            }) {
                out.push(RtpPayload {
                    map,
                    fmtp: fmtp.map(|(_, f)| f),
                    source: RtpPayloadSource {
                        format_index,
                        rtpmap,
                        fmtp_index: fmtp.map(|(index, _)| index),
                    },
                });
            }
        }
        Ok(out)
    }
}

impl fmt::Display for SDPMediaDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.media_line)?;
        if let Some(title) = &self.media_title {
            write!(f, "i={}{}", title, CRLF)?;
        }
        self.connection_information
            .iter()
            .try_for_each(|item| write!(f, "{}", item))?;
        self.bandwidth
            .iter()
            .try_for_each(|item| write!(f, "{}", item))?;
        if let Some(key) = &self.encryption_key {
            write!(f, "{}", key)?;
        }
        self.attributes
            .iter()
            .try_for_each(|item| write!(f, "a={}{}", item, CRLF))?;
        Ok(())
    }
}

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "sdp", spec = media_standards::RFC8866, syntax = "5")]
#[wire_transient(
    start_time,
    domain = Numeric,
    doc = "Session start time as an NTP timestamp in seconds from a t= line (0 for an unbounded start)."
)]
#[wire_transient(
    stop_time,
    domain = Numeric,
    doc = "Session stop time as an NTP timestamp in seconds from a t= line (0 for an unbounded end)."
)]
#[wire_transient(
    repeat_times,
    domain = Structure,
    doc = "Repeat schedule line (r=) indexed per active time entry, specifying interval, duration, and offsets."
)]
#[wire_transient(
    time_zones,
    domain = Structure,
    doc = "Time-zone adjustment line (z=) indexed to its preceding repeat entry, listing adjustment-time and offset pairs."
)]
pub struct Sdp {
    /// SDP protocol version number from the mandatory "v=" line (0 for current SDP).
    #[wire(domain = Fixed)]
    pub version: SDPVersion,
    /// Mandatory session-level origin line ("o=") identifying the creator, session ID, version, and host address.
    #[wire(domain = Structure)]
    pub origin: SDPOrigin,
    /// Mandatory session-level textual name ("s="), or a single space or "-" when no name is given.
    #[wire(domain = Text)]
    pub session_name: SDPSessionName,
    /// Optional session-level human-readable description ("i=") for the entire session.
    #[wire(domain = Text)]
    pub session_information: Option<SDPSessionInformation>,
    /// Optional session-level URI ("u=") referencing additional information about the session.
    #[wire(domain = Text)]
    pub uri: Option<SDPUri>,
    /// Session-level contact email lines ("e=") indexed by appearance.
    #[wire(domain = Text)]
    pub email_address: Vec<SDPEmail>,
    /// Session-level contact phone lines ("p=") indexed by appearance.
    #[wire(domain = Text)]
    pub phone_number: Vec<SDPPhoneNumber>,
    /// Optional session-level connection line ("c=") inherited by media descriptions without their own "c=" line.
    #[wire(domain = Structure)]
    pub connection_information: Option<SDPConnectionInformation>,
    /// Session-level bandwidth lines ("b=") indexed by appearance, applying across the session.
    #[wire(domain = Structure)]
    pub bandwidth_information: Vec<SDPBandWidthInformation>,
    /// Session-level active time blocks ("t=") indexed by appearance, with any associated repeat and time-zone lines.
    #[wire(domain = Structure)]
    pub time_information: Vec<SDPTimeInformation>,

    /// Optional obsolete session-level encryption key line ("k=") carrying a method and optional key.
    #[wire(domain = Structure)]
    pub encryption_keys: Option<SDPEncryptionKeys>,
    /// Session-level attribute lines ("a=") indexed by appearance, applying to the session or as defaults for media sections.
    #[wire(domain = Structure)]
    pub attributes: Vec<SDPAttribute>,
    /// Media description sections ("m=") indexed by appearance, each defining one media stream and its overrides.
    #[wire(domain = Structure)]
    pub media_description: Vec<SDPMediaDescription>,
}

impl SDPAttrManager for Sdp {
    fn attrs(&self) -> &[SDPAttribute] {
        &self.attributes
    }

    fn attrs_mut(&mut self) -> &mut Vec<SDPAttribute> {
        &mut self.attributes
    }
}

impl Sdp {
    pub fn reader() -> SessionDescriptionReader {
        SessionDescriptionReader::new()
    }

    pub fn parse(text: &str) -> Result<Self, SDPError> {
        Self::reader().read_from(text)
    }
}

impl TextInspectWith<&dyn SdpExtensionInspector> for Sdp {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text_with<'a, C: TextCursor<'a>>(
        cursor: &mut C,
        ctx: &dyn SdpExtensionInspector,
    ) -> Result<Self, Self::Error> {
        Self::reader().read_from_cursor(cursor, ctx)
    }
}

impl TextInspect for Sdp {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_text_with(cursor, &NoopSdpExtensionInspector)
    }
}

impl WireDecode for Sdp {
    type Error = SDPError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let text = reader.read_utf8(reader.remaining())?;
        Self::parse(&text)
    }
}

impl WireEncode for Sdp {
    type Error = SDPError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write!(writer, "{self}")?;
        Ok(())
    }
}

impl fmt::Display for Sdp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v={}{}", self.version, CRLF)?;
        write!(f, "{}", self.origin)?;
        write!(f, "s={}{}", self.session_name, CRLF)?;
        if let Some(info) = &self.session_information {
            write!(f, "i={}{}", info, CRLF)?;
        }
        if let Some(u) = &self.uri {
            write!(f, "u={}{}", u, CRLF)?;
        }
        self.email_address
            .iter()
            .try_for_each(|item| write!(f, "e={}{}", item, CRLF))?;
        self.phone_number
            .iter()
            .try_for_each(|item| write!(f, "p={}{}", item, CRLF))?;
        if let Some(conn) = &self.connection_information {
            write!(f, "{}", conn)?;
        }
        self.bandwidth_information
            .iter()
            .try_for_each(|item| write!(f, "{}", item))?;
        self.time_information
            .iter()
            .try_for_each(|item| write!(f, "{}", item))?;

        if let Some(key) = &self.encryption_keys {
            write!(f, "{}", key)?;
        }

        self.attributes
            .iter()
            .try_for_each(|item| write!(f, "a={}{}", item, CRLF))?;
        self.media_description
            .iter()
            .try_for_each(|item| write!(f, "{}", item))?;
        Ok(())
    }
}
