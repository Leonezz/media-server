//! @see: RFC 8866 SDP: Session Description Protocol
use std::{
    fmt::{self, Write as _},
    net::IpAddr,
    str::FromStr,
};

use iana_formats::media_types::MediaTopLevelType;
use tokio_util::bytes::Buf;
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
pub enum SDPNetType {
    #[default]
    IN,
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
pub enum SDPAddrType {
    #[default]
    IP4,
    IP6,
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
    pub user_name: String,
    pub session_id: u64,
    pub session_version: u64,
    pub net_type: SDPNetType,
    pub addr_type: SDPAddrType,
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
#[wire_transient(address)]
#[wire_transient(ttl)]
#[wire_transient(range)]
pub struct SDPConnectionInformation {
    pub net_type: SDPNetType,
    pub addr_type: SDPAddrType,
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
pub enum SDPBandwidthType {
    AS, // AS
    CT, // CT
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
    pub bw_type: SDPBandwidthType,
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
pub enum SDPMediaType {
    #[default]
    Audio, // audio
    Video,       // video
    Text,        // text
    Application, // application
    Message,     // message
    Image,       // image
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
pub enum SDPMediaProtocol {
    #[default]
    UDP, // udp
    RtpAvp,   // RTP/AVP
    RtpSAvp,  // RTP/SAVP
    RtpSAvpF, // RTP/SAVPF
    Other(String),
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
            other => Self::Other(other.to_owned()),
        }
    }
}

#[derive(Debug, Default, Clone, WireSchema)]
#[wire(name = "sdp_media_line", spec = media_standards::RFC8866, syntax = "5.14")]
pub struct SDPMediaLine {
    pub media_type: SDPMediaType,
    pub port: SDPRangedPort,
    pub protocol: SDPMediaProtocol,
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
    pub media_line: SDPMediaLine,
    pub media_title: Option<SDPSessionInformation>,
    pub connection_information: Vec<SDPConnectionInformation>,
    pub bandwidth: Vec<SDPBandWidthInformation>,
    pub encryption_key: Option<SDPEncryptionKeys>,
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

/// An advertised payload and its parameters from a single m= section.
#[derive(Debug, Clone, Copy)]
pub struct RtpPayload<'a> {
    pub map: &'a RtpMap,
    pub fmtp: Option<&'a FormatParameters>,
}

impl SDPMediaDescription {
    /// Associate attributes by payload type, preserving m= order. Dynamic
    /// payloads lacking a mapping cannot be used. Equal repeats are harmless.
    pub fn rtp_payloads(&self) -> Result<Vec<RtpPayload<'_>>, SDPError> {
        let mut seen = [false; 128];
        let mut out = Vec::new();
        for pt in self
            .media_line
            .format
            .iter()
            .filter_map(|f| f.parse::<u8>().ok())
        {
            if pt >= 128 || std::mem::replace(&mut seen[pt as usize], true) {
                continue;
            }
            let mut map: Option<&RtpMap> = None;
            let mut fmtp: Option<&FormatParameters> = None;
            for attr in &self.attributes {
                match attr {
                    SDPAttribute::RtpMap(m) if m.payload_type == pt => {
                        if map.is_some_and(|prev| {
                            prev.clock_rate != m.clock_rate
                                || prev.encoding_params != m.encoding_params
                                || !prev.encoding_name.eq_ignore_ascii_case(&m.encoding_name)
                        }) {
                            return Err(SDPError::ConflictingPayload {
                                attribute: "rtpmap",
                                payload_type: pt,
                            });
                        }
                        map = Some(m);
                    }
                    SDPAttribute::Fmtp(f) if f.fmt == pt => {
                        if fmtp.is_some_and(|prev| prev.params != f.params) {
                            return Err(SDPError::ConflictingPayload {
                                attribute: "fmtp",
                                payload_type: pt,
                            });
                        }
                        fmtp = Some(f);
                    }
                    _ => {}
                }
            }
            if let Some(map) = map {
                out.push(RtpPayload { map, fmtp });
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
#[wire_transient(start_time)]
#[wire_transient(stop_time)]
#[wire_transient(repeat_times)]
#[wire_transient(time_zones)]
pub struct Sdp {
    pub version: SDPVersion,
    pub origin: SDPOrigin,
    pub session_name: SDPSessionName,
    pub session_information: Option<SDPSessionInformation>,
    pub uri: Option<SDPUri>,
    pub email_address: Vec<SDPEmail>,
    pub phone_number: Vec<SDPPhoneNumber>,
    pub connection_information: Option<SDPConnectionInformation>,
    pub bandwidth_information: Vec<SDPBandWidthInformation>,
    pub time_information: Vec<SDPTimeInformation>,

    pub encryption_keys: Option<SDPEncryptionKeys>,
    pub attributes: Vec<SDPAttribute>,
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
