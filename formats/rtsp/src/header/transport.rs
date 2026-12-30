use std::{fmt, str::FromStr};

use num::Integer;

use crate::{
    consts::{methods::method_names, version::RtspVersion},
    errors::RtspMessageError,
};

// Both the abbreviated default-UDP form and an explicit lower transport
// occur on the wire. Lookup must not depend on the normalized Display form.
wire_codec::value_table! {
    TransportProfile, "rtsp.transport.profile", media_standards::RFC7826, "18.54",
    [
        (Text("RTP/AVP"), Assigned, "RTP/AVP", "Audio/video profile over the default UDP transport."),
        (Text("RTP/AVP/TCP"), Assigned, "RTP/AVP/TCP", "Audio/video profile over TCP."),
        (Text("RTP/AVP/UDP"), Assigned, "RTP/AVP/UDP", "Audio/video profile over UDP."),
        (Text("RTP/AVPF"), Assigned, "RTP/AVPF", "Feedback profile over the default UDP transport."),
        (Text("RTP/AVPF/TCP"), Assigned, "RTP/AVPF/TCP", "Feedback profile over TCP."),
        (Text("RTP/AVPF/UDP"), Assigned, "RTP/AVPF/UDP", "Feedback profile over UDP."),
        (Text("RTP/SAVP"), Assigned, "RTP/SAVP", "Secure profile over the default UDP transport."),
        (Text("RTP/SAVP/TCP"), Assigned, "RTP/SAVP/TCP", "Secure profile over TCP."),
        (Text("RTP/SAVP/UDP"), Assigned, "RTP/SAVP/UDP", "Secure profile over UDP."),
        (Text("RTP/SAVPF"), Assigned, "RTP/SAVPF", "Secure feedback profile over the default UDP transport."),
        (Text("RTP/SAVPF/TCP"), Assigned, "RTP/SAVPF/TCP", "Secure feedback profile over TCP."),
        (Text("RTP/SAVPF/UDP"), Assigned, "RTP/SAVPF/UDP", "Secure feedback profile over UDP."),
    ]
}

#[derive(Clone, Copy)]
pub enum TransportProtocol {
    RtpAvpUdp,
    RtpAvpTcp,
    RtpAvpfUdp,
    RtpAvpfTcp,
    RtpSavpUdp,
    RtpSavpTcp,
    RtpSavpfUdp,
    RtpSavpfTcp,
}

impl TransportProtocol {
    pub fn is_udp(&self) -> bool {
        matches!(
            self,
            Self::RtpAvpUdp | Self::RtpAvpfUdp | Self::RtpSavpUdp | Self::RtpSavpfUdp
        )
    }

    pub fn is_tcp(&self) -> bool {
        matches!(
            self,
            Self::RtpAvpTcp | Self::RtpAvpfTcp | Self::RtpSavpTcp | Self::RtpSavpfTcp
        )
    }

    pub fn is_savp(&self) -> bool {
        matches!(
            self,
            Self::RtpSavpUdp | Self::RtpSavpTcp | Self::RtpSavpfUdp | Self::RtpSavpfTcp
        )
    }
}

impl fmt::Display for TransportProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RtpAvpUdp => write!(f, "RTP/AVP/UDP"),
            Self::RtpAvpTcp => write!(f, "RTP/AVP/TCP"),
            Self::RtpAvpfUdp => write!(f, "RTP/AVPF/UDP"),
            Self::RtpAvpfTcp => write!(f, "RTP/AVPF/TCP"),
            Self::RtpSavpUdp => write!(f, "RTP/SAVP/UDP"),
            Self::RtpSavpTcp => write!(f, "RTP/SAVP/TCP"),
            Self::RtpSavpfUdp => write!(f, "RTP/SAVPF/UDP"),
            Self::RtpSavpfTcp => write!(f, "RTP/SAVPF/TCP"),
        }
    }
}

impl fmt::Debug for TransportProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

wire_codec::value_table! {
    TransportModeV1, "rtsp.transport.mode.v1", media_standards::RFC2326, "12.39",
    [
        (Text(method_names::PLAY), Assigned, method_names::PLAY, "Stream delivery to the client."),
        (Text(method_names::RECORD), Assigned, method_names::RECORD, "RTSP 1.0 recording on the server."),
    ]
}

// RTSP 1.0 uses case-sensitive Method tokens. RTSP 2.0 defines a quoted
// mode list whose only assigned mode is the ABNF literal "PLAY".
wire_codec::value_table! {
    TransportModeV2, "rtsp.transport.mode.v2", media_standards::RFC7826, "18.54",
    ascii_case_insensitive,
    [
        (Text(method_names::PLAY), Assigned, method_names::PLAY, "Stream delivery to the client."),
    ]
}

#[derive(Clone)]
pub enum TransportMode {
    Play,
    Record,
    Other(String),
}

impl fmt::Display for TransportMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Play => f.write_str(method_names::PLAY),
            Self::Record => f.write_str(method_names::RECORD),
            Self::Other(str) => write!(f, "{}", str),
        }
    }
}

impl fmt::Debug for TransportMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

#[derive(Clone, Copy, wire_codec::InspectLabel)]
#[inspect(table = "rtsp.transport.cast", spec = media_standards::RFC7826, clause = "18.54")]
pub enum TransportCast {
    /// Deliver to one destination.
    #[inspect(value = "unicast")]
    Unicast,
    /// Deliver to a multicast group.
    #[inspect(value = "multicast")]
    Multicast,
}

impl fmt::Display for TransportCast {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unicast => write!(f, "unicast"),
            Self::Multicast => write!(f, "multicast"),
        }
    }
}

impl fmt::Debug for TransportCast {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

#[derive(Clone)]
pub enum Addr {
    Port(u16),
    Host(String),
    HostPort((String, u16)),
}

impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Port(port) => write!(f, "{}", port),
            Self::Host(host) => write!(f, "{}", host),
            Self::HostPort((host, port)) => write!(f, "{}:{}", host, port),
        }
    }
}

impl fmt::Debug for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

fn parse_number_range<T: FromStr + Integer + Copy>(s: &str) -> Result<(T, T), T::Err> {
    if !s.contains('-') {
        let port: T = s.parse::<T>()?;
        return Ok((port, port));
    }

    let (first, second) = s.split_once('-').unwrap();
    Ok((first.parse()?, second.parse()?))
}

impl FromStr for Addr {
    type Err = RtspMessageError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if !s.contains(':') {
            return Ok(Self::Host(s.to_owned()));
        }

        let (first, second) = s.split_once(':').unwrap();
        let port = second
            .parse::<u16>()
            .map_err(|err| RtspMessageError::InvalidInteger {
                field: "transport.port",
                source: err,
            })?;
        if first.is_empty() {
            return Ok(Self::Port(port));
        }

        Ok(Self::HostPort((first.to_owned(), port)))
    }
}

#[derive(Clone, Copy, wire_codec::InspectLabel)]
#[inspect(table = "rtsp.transport.setup", spec = media_standards::RFC7826, clause = "18.54")]
pub enum Setup {
    /// Initiate the connection.
    #[inspect(value = "active")]
    Active,
    /// Accept a connection from the peer.
    #[inspect(value = "passive")]
    Passive,
    /// Allow the peer to choose the active or passive role.
    #[inspect(value = "actpass")]
    Actpass,
}

impl fmt::Display for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active => write!(f, "active"),
            Self::Passive => write!(f, "passive"),
            Self::Actpass => write!(f, "actpass"),
        }
    }
}

impl fmt::Debug for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

#[derive(Clone, Copy, wire_codec::InspectLabel)]
#[inspect(table = "rtsp.transport.connection", spec = media_standards::RFC7826, clause = "18.54")]
pub enum Connection {
    /// Establish a new connection.
    #[inspect(value = "new")]
    New,
    /// Reuse an existing connection.
    #[inspect(value = "existing")]
    Existing,
}

impl fmt::Display for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::New => write!(f, "new"),
            Self::Existing => write!(f, "existing"),
        }
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

/// RFC 2326 §12.39. A single port and an explicit equal pair have
/// different semantics. Only SETUP knows the version and mux agreement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportPorts {
    Single(u16),
    Pair(u16, u16),
}

impl wire_codec::InspectLabel for TransportPorts {}

impl TransportPorts {
    fn parse(raw: &str, field: &'static str) -> Result<Self, RtspMessageError> {
        let parse = |s: &str| {
            s.parse()
                .map_err(|source| RtspMessageError::InvalidInteger { field, source })
        };
        match raw.split_once('-') {
            Some((first, second)) => Ok(Self::Pair(parse(first)?, parse(second)?)),
            None => Ok(Self::Single(parse(raw)?)),
        }
    }

    /// Encode the ports actually bound after negotiation.
    pub fn selected((rtp, rtcp): (u16, u16)) -> Self {
        if rtp == rtcp {
            Self::Single(rtp)
        } else {
            Self::Pair(rtp, rtcp)
        }
    }

    pub fn rtp(self) -> u16 {
        match self {
            Self::Single(rtp) | Self::Pair(rtp, _) => rtp,
        }
    }

    /// Explicit control port or the RTP port selected by RTCP-mux.
    pub fn rtcp(self, mux: bool) -> Option<u16> {
        match self {
            Self::Single(rtp) if mux => Some(rtp),
            Self::Single(_) => None,
            Self::Pair(_, rtcp) => Some(rtcp),
        }
    }
}

impl fmt::Display for TransportPorts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Single(port) => write!(f, "{port}"),
            Self::Pair(rtp, rtcp) => write!(f, "{rtp}-{rtcp}"),
        }
    }
}

/// RTSP `Transport` header supporting both RTSP 1.0 and RTSP 2.0 parameters.
#[derive(Debug, Default, Clone, wire_codec::WireSchema)]
#[wire(
    name = "rtsp_transport_header",
    spec = media_standards::RFC7826,
    syntax = "18.54",
    reference(spec = media_standards::RFC2326, clause = "12.39", role = syntax)
)]
#[wire_opaque(
    extension,
    doc = "Unrecognized transport parameter. Its value is not exposed to diagnostics."
)]
pub struct TransportHeader {
    /// Unknown parameters retain their wire ranges and preclude implicit port selection.
    #[wire(skip)]
    pub extensions: Vec<std::ops::Range<usize>>,
    /// Transport protocol, profile, and lower-layer transport (e.g. RTP/AVP/UDP or RTP/AVP/TCP).
    #[wire(values = TransportProfile)]
    pub profile: Option<TransportProtocol>,
    /// Delivery transmission mode (`unicast` or `multicast`).
    #[wire(values = TransportCast)]
    pub cast: Option<TransportCast>,
    /// Interleaved binary channel number or range (`ch1[-ch2]`, 0..=255) for TCP multiplexing.
    #[wire(
        domain = Negotiated,
        semantics = "14",
        reference(spec = media_standards::RFC2326, clause = "10.12", role = semantics)
    )]
    pub interleaved: Option<(u8, u8)>,
    /// Multicast IP Time-To-Live hop count limit (0..=255).
    #[wire(domain = Numeric, unit = "hops")]
    pub ttl: Option<u8>,
    /// Number of multicast transport layers (0..=255).
    #[wire(domain = Numeric)]
    pub layers: Option<u8>,
    /// RTP Synchronization Source (SSRC) 32-bit hexadecimal identifier(s).
    #[wire(
        domain = Identifier,
        rename = "ssrc",
        reference(spec = media_standards::RFC3550, clause = "5.1", role = semantics)
    )]
    pub ssrc_list: Vec<u32>,
    /// Permitted stream operation mode(s) (`PLAY` in RTSP 1.0/2.0; `RECORD` in RTSP 1.0).
    #[wire(contextual_values = TransportModeV2, fallback_values = TransportModeV1, syntax = "20.2.3")]
    pub mode: Vec<TransportMode>,
    /// Destination address/port specification(s) for media delivery.
    #[wire(
        domain = Structure,
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        note = "RTSP 2.0 parameter replacing RTSP 1.0 destination, client_port, and port."
    )]
    pub dest_addr: Vec<Addr>,
    /// Source address/port specification(s) for media delivery.
    #[wire(
        domain = Structure,
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        note = "RTSP 2.0 parameter replacing RTSP 1.0 source and server_port."
    )]
    pub src_addr: Vec<Addr>,
    /// Connection-oriented transport setup role (`active`, `passive`, or `actpass`).
    #[wire(
        values = Setup,
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        reference(spec = media_standards::RFC4145, clause = "4", role = semantics)
    )]
    pub setup: Option<Setup>,
    /// Connection-oriented transport reuse policy (`new` or `existing`).
    #[wire(
        values = Connection,
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        reference(spec = media_standards::RFC4145, clause = "4", role = semantics)
    )]
    pub connection: Option<Connection>,
    /// Signals multiplexing of RTP and RTCP packets on a single port (`RTCP-mux`).
    #[wire(
        domain = Flag,
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        reference(spec = media_standards::RFC5761, role = semantics)
    )]
    pub rtcp_mux: bool,
    /// Base64-encoded Multimedia Internet KEYing (MIKEY) parameter for SRTP key management.
    #[wire(domain = Opaque, direct_only, spec = media_standards::RFC7826, syntax = "18.54")]
    pub mikey: Option<String>,

    /// Client unicast RTP/RTCP port or port range.
    #[wire(
        domain = Structure,
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 parameter; replaced by dest_addr/src_addr in RTSP 2.0."
    )]
    pub client_port: Option<TransportPorts>,
    /// Server unicast RTP/RTCP port or port range.
    #[wire(
        domain = Structure,
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 parameter; replaced by src_addr/dest_addr in RTSP 2.0."
    )]
    pub server_port: Option<TransportPorts>,
    /// Multicast RTP/RTCP port or port range.
    #[wire(
        domain = Structure,
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 multicast parameter; replaced by dest_addr in RTSP 2.0."
    )]
    pub port: Option<(u16, u16)>,
    /// Requests appending recorded data to an existing resource when `mode=RECORD`.
    #[wire(
        domain = Flag,
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 parameter valid only with mode=RECORD."
    )]
    pub append: bool,
    /// Destination host address for media stream delivery.
    #[wire(
        domain = Identifier,
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 parameter; replaced by dest_addr in RTSP 2.0."
    )]
    pub destination: Option<String>,
}

impl fmt::Display for TransportHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut result = Vec::new();
        if let Some(profile) = &self.profile {
            result.push(format!("{}", profile));
        }
        if let Some(cast) = &self.cast {
            result.push(format!("{}", cast));
        }
        if let Some(interleaved) = &self.interleaved {
            result.push(format!("interleaved={}-{}", interleaved.0, interleaved.1));
        }
        if let Some(ttl) = &self.ttl {
            result.push(format!("ttl={}", ttl));
        }
        if let Some(layers) = &self.layers {
            result.push(format!("layers={}", layers));
        }
        if !self.ssrc_list.is_empty() {
            result.push(format!(
                "ssrc={}",
                self.ssrc_list
                    .iter()
                    .map(|ssrc| format!("{ssrc:08X}"))
                    .collect::<Vec<String>>()
                    .join("/")
            ));
        }
        if !self.mode.is_empty() {
            result.push(format!(
                "mode=\"{}\"",
                self.mode
                    .iter()
                    .map(|mode| mode.to_string())
                    .collect::<Vec<String>>()
                    .join(",")
            ));
        }
        if !self.dest_addr.is_empty() {
            result.push(format!(
                "dest_addr={}",
                self.dest_addr
                    .iter()
                    .map(|addr| addr.to_string())
                    .collect::<Vec<String>>()
                    .join("/")
            ));
        }
        if !self.src_addr.is_empty() {
            result.push(format!(
                "src_addr={}",
                self.src_addr
                    .iter()
                    .map(|addr| addr.to_string())
                    .collect::<Vec<String>>()
                    .join("/")
            ));
        }
        if let Some(setup) = &self.setup {
            result.push(format!("setup={}", setup));
        }
        if let Some(connection) = &self.connection {
            result.push(format!("connection={}", connection));
        }
        if self.rtcp_mux {
            result.push("RTCP-mux".to_string());
        }
        if let Some(mikey) = &self.mikey {
            result.push(format!("MIKEY={}", mikey));
        }
        for (key, ports) in [
            ("client_port", self.client_port),
            ("server_port", self.server_port),
        ] {
            if let Some(ports) = ports {
                result.push(format!("{key}={ports}"));
            }
        }
        if let Some(port) = &self.port {
            result.push(format!("port={}-{}", port.0, port.1));
        }
        if self.append {
            result.push("append".to_string());
        }
        if let Some(destination) = &self.destination {
            result.push(format!("destination={}", destination));
        }
        write!(f, "{}", result.join(";"))
    }
}

impl wire_codec::InspectLabel for TransportProtocol {}
impl wire_codec::InspectLabel for TransportMode {}
impl wire_codec::InspectLabel for Addr {}

impl wire_codec::TextInspect for TransportHeader {
    type Error = RtspMessageError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        Self::decode_header(cursor, None)
    }
}

impl wire_codec::TextInspectWith<&RtspVersion> for TransportHeader {
    type Error = RtspMessageError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text_with<'a, C: wire_codec::TextCursor<'a>>(
        cursor: &mut C,
        version: &RtspVersion,
    ) -> Result<Self, Self::Error> {
        Self::decode_header(cursor, Some(version))
    }
}

impl TransportHeader {
    fn read_modes<'a, C: wire_codec::TextCursor<'a>>(
        &mut self,
        cursor: &mut C,
        value: &'a str,
        version: Option<&RtspVersion>,
    ) -> Result<(), RtspMessageError> {
        // Quotation marks delimit the entire list, never an individual mode.
        // RTSP 1.0 peers also send a bare Method (RFC 2326 §12.39).
        let field = Self::F.mode;
        let quoted = value.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
        let list = quoted.unwrap_or(value);
        if list.contains('"') || (quoted.is_none() && matches!(version, Some(RtspVersion::V2))) {
            return cursor.try_map_str(field.unresolved(), value, |_| {
                Err(RtspMessageError::InvalidRtspMessageFormat(
                    "invalid transport mode quoting",
                ))
            });
        }
        let selected = version.map_or(field.unresolved(), |v| v.select(field));
        let parse = |raw: &str| {
            if !super::is_token(raw) {
                return Err(RtspMessageError::InvalidRtspMessageFormat(
                    "invalid transport mode token",
                ));
            }
            // Preserve the legacy parser's tolerance of lowercase mode=record.
            // Only the value table selected above declares an assignment.
            Ok(if raw.eq_ignore_ascii_case(method_names::PLAY) {
                TransportMode::Play
            } else if !matches!(version, Some(RtspVersion::V2))
                && raw.eq_ignore_ascii_case(method_names::RECORD)
            {
                TransportMode::Record
            } else {
                TransportMode::Other(raw.to_owned())
            })
        };
        let indexed = list.contains(',') || !self.mode.is_empty();
        for part in list.split(',') {
            let token = part.trim_matches([' ', '\t']);
            let mode = if indexed {
                cursor.try_map_str_indexed(selected, self.mode.len() as u32, token, parse)?
            } else {
                cursor.try_map_str(selected, token, parse)?
            };
            self.mode.push(mode);
        }
        Ok(())
    }

    fn decode_header<'a, C: wire_codec::TextCursor<'a>>(
        cursor: &mut C,
        version: Option<&RtspVersion>,
    ) -> Result<Self, RtspMessageError> {
        let f = &Self::F;
        let mut result = Self::default();
        for param in cursor.remaining_str().split(';') {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            let (k, v) = param
                .split_once('=')
                .map(|(k, v)| (k.trim(), v.trim()))
                .unwrap_or((param, &param[param.len()..]));
            match k {
                "RTP/AVP" | "RTP/AVP/UDP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpAvpUdp)
                    })?);
                }
                "RTP/AVP/TCP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpAvpTcp)
                    })?);
                }
                "RTP/AVPF" | "RTP/AVPF/UDP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpAvpfUdp)
                    })?);
                }
                "RTP/AVPF/TCP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpAvpfTcp)
                    })?);
                }
                "RTP/SAVP" | "RTP/SAVP/UDP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpSavpUdp)
                    })?);
                }
                "RTP/SAVP/TCP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpSavpTcp)
                    })?);
                }
                "RTP/SAVPF" | "RTP/SAVPF/UDP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpSavpfUdp)
                    })?);
                }
                "RTP/SAVPF/TCP" => {
                    result.profile = Some(cursor.try_map_str(f.profile, k, |_| {
                        Ok::<_, RtspMessageError>(TransportProtocol::RtpSavpfTcp)
                    })?);
                }
                "unicast" => {
                    result.cast = Some(cursor.try_map_str(f.cast, k, |_| {
                        Ok::<_, RtspMessageError>(TransportCast::Unicast)
                    })?);
                }
                "multicast" => {
                    result.cast = Some(cursor.try_map_str(f.cast, k, |_| {
                        Ok::<_, RtspMessageError>(TransportCast::Multicast)
                    })?);
                }
                "layers" => {
                    result.layers =
                        Some(cursor.parse_uint_str::<u8, _, _>(f.layers, v, |err| {
                            RtspMessageError::InvalidInteger {
                                field: "transport.layers",
                                source: err,
                            }
                        })?);
                }
                "dest_addr" => {
                    for addr in v.split('/') {
                        result
                            .dest_addr
                            .push(cursor.try_map_str(f.dest_addr, addr, |a| a.parse())?);
                    }
                }
                "src_addr" => {
                    for addr in v.split('/') {
                        result
                            .src_addr
                            .push(cursor.try_map_str(f.src_addr, addr, |a| a.parse())?);
                    }
                }
                key if key.eq_ignore_ascii_case("mode") => result.read_modes(cursor, v, version)?,
                "interleaved" => {
                    cursor.try_map_str(f.interleaved, v, |raw| {
                        result.interleaved =
                            Some(parse_number_range::<u8>(raw).map_err(|err| {
                                RtspMessageError::InvalidInteger {
                                    field: "transport.interleaved",
                                    source: err,
                                }
                            })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                "MIKEY" => {
                    result.mikey = Some(cursor.try_map_str(f.mikey, v, |raw| {
                        Ok::<_, RtspMessageError>(raw.to_owned())
                    })?);
                }
                "ttl" => {
                    result.ttl = Some(cursor.parse_uint_str::<u8, _, _>(f.ttl, v, |err| {
                        RtspMessageError::InvalidInteger {
                            field: "transport.ttl",
                            source: err,
                        }
                    })?);
                }
                "ssrc" => {
                    for ssrc in v.split('/') {
                        result
                            .ssrc_list
                            .push(cursor.try_map_str(f.ssrc_list, ssrc, |raw| {
                                let token =
                                    raw.trim().trim_start_matches("0x").trim_start_matches("0X");
                                let parsed = if token.len() <= 8 {
                                    u32::from_str_radix(token, 16)
                                } else {
                                    token.parse::<u32>()
                                };
                                parsed.map_err(|err| RtspMessageError::InvalidInteger {
                                    field: "transport.ssrc",
                                    source: err,
                                })
                            })?);
                    }
                }
                key if key.eq_ignore_ascii_case("RTCP-mux") => {
                    result.rtcp_mux = cursor.try_map_str(f.rtcp_mux, param, |raw| {
                        if result.rtcp_mux || raw.contains('=') {
                            return Err(RtspMessageError::InvalidRtspMessageFormat(
                                "RTCP-mux must be a single valueless flag",
                            ));
                        }
                        Ok(true)
                    })?;
                }
                "setup" => {
                    result.setup = Some(cursor.try_map_str(f.setup, v, |raw| match raw {
                        "active" => Ok(Setup::Active),
                        "passive" => Ok(Setup::Passive),
                        "actpass" => Ok(Setup::Actpass),
                        _ => Err(RtspMessageError::InvalidRtspMessageFormat(
                            "invalid transport setup",
                        )),
                    })?);
                }
                "connection" => {
                    result.connection =
                        Some(cursor.try_map_str(f.connection, v, |raw| match raw {
                            "new" => Ok(Connection::New),
                            "existing" => Ok(Connection::Existing),
                            _ => Err(RtspMessageError::InvalidRtspMessageFormat(
                                "invalid transport connection",
                            )),
                        })?);
                }
                "destination" => {
                    if v.is_empty() {
                        return Err(RtspMessageError::InvalidRtspMessageFormat(
                            "empty transport destination",
                        ));
                    }
                    result.destination = Some(cursor.try_map_str(f.destination, v, |raw| {
                        Ok::<_, RtspMessageError>(raw.to_owned())
                    })?);
                }
                "append" => {
                    result.append =
                        cursor.try_map_str(f.append, k, |_| Ok::<_, RtspMessageError>(true))?;
                }
                key if key.eq_ignore_ascii_case("port") => {
                    cursor.try_map_str(f.port, v, |raw| {
                        if result.port.is_some() {
                            return Err(RtspMessageError::InvalidRtspMessageFormat(
                                "duplicate transport port",
                            ));
                        }
                        result.port = Some(parse_number_range::<u16>(raw).map_err(|err| {
                            RtspMessageError::InvalidInteger {
                                field: "transport.port",
                                source: err,
                            }
                        })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                key if key.eq_ignore_ascii_case("client_port")
                    || key.eq_ignore_ascii_case("server_port") =>
                {
                    let (slot, spec, field) = if key.eq_ignore_ascii_case("client_port") {
                        (
                            &mut result.client_port,
                            f.client_port,
                            "transport.client_port",
                        )
                    } else {
                        (
                            &mut result.server_port,
                            f.server_port,
                            "transport.server_port",
                        )
                    };
                    *slot = Some(cursor.try_map_str(spec, v, |raw| {
                        if slot.is_some() {
                            return Err(RtspMessageError::InvalidRtspMessageFormat(
                                "duplicate unicast port parameter",
                            ));
                        }
                        TransportPorts::parse(raw, field)
                    })?);
                }
                _ => {
                    let start = cursor
                        .byte_offset_of(param)
                        .expect("parameter belongs to Transport");
                    let index = result.extensions.len() as u32;
                    cursor.try_map_redacted_str_indexed(f.extension, index, param, |_| {
                        Ok::<_, RtspMessageError>(())
                    })?;
                    result.extensions.push(start..start + param.len());
                }
            }
        }
        Ok(result)
    }
}

impl FromStr for TransportHeader {
    type Err = RtspMessageError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl TransportHeader {
    /// RFC 2326 §12.39 and RFC 3550 §11. Only plain RTSP 1.0 unicast can
    /// infer the odd companion of an even RTP port. Resolve after reading
    /// every parameter so the position of RTCP-mux cannot affect the result.
    pub fn unicast_ports(
        &self,
        ports: TransportPorts,
        version: &RtspVersion,
    ) -> Result<(u16, u16), RtspMessageError> {
        let rtp = ports.rtp();
        if let Some(rtcp) = ports.rtcp(self.rtcp_mux) {
            return Ok((rtp, rtcp));
        }
        if matches!(version, RtspVersion::V1)
            && rtp != 0
            && rtp.is_multiple_of(2)
            && self.extensions.is_empty()
            && matches!(self.profile, Some(TransportProtocol::RtpAvpUdp))
            && matches!(self.cast, Some(TransportCast::Unicast))
            && self.interleaved.is_none()
            && self.port.is_none()
            && self.dest_addr.is_empty()
            && self.src_addr.is_empty()
            && self.setup.is_none()
            && self.connection.is_none()
            && self.mikey.is_none()
        {
            return Ok((rtp, rtp + 1));
        }
        Err(RtspMessageError::InvalidRtspMessageFormat(
            "missing unicast RTCP port",
        ))
    }

    /// Parse and verify that `destination=` is an IP multicast address when present.
    pub fn multicast_destination_ip(&self) -> Result<Option<std::net::IpAddr>, RtspMessageError> {
        let Some(raw) = self.destination.as_deref() else {
            return Ok(None);
        };
        let ip = raw.parse::<std::net::IpAddr>().map_err(|_| {
            RtspMessageError::InvalidRtspMessageFormat("invalid multicast destination IP")
        })?;
        if !ip.is_multicast() {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "transport destination is not a multicast address",
            ));
        }
        if let std::net::IpAddr::V4(v4) = ip {
            let octets = v4.octets();
            if octets[0] == 224 && octets[1] == 0 && octets[2] == 0 {
                return Err(RtspMessageError::InvalidRtspMessageFormat(
                    "link-local multicast range 224.0.0.0/24 is not allowed",
                ));
            }
        }
        Ok(Some(ip))
    }

    /// Validate an even/odd multicast RTP/RTCP `port=<rtp>-<rtcp>` pair.
    pub fn validate_multicast_ports(&self) -> Result<(u16, u16), RtspMessageError> {
        let Some((rtp, rtcp)) = self.port else {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "missing multicast port pair",
            ));
        };
        if rtp < 1024 || !rtp.is_multiple_of(2) || rtcp != rtp.saturating_add(1) {
            return Err(RtspMessageError::InvalidRtspMessageFormat(
                "multicast port pair must be even/odd and >= 1024",
            ));
        }
        Ok((rtp, rtcp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_hex_ssrc_and_whitespace_parameters() {
        let th: TransportHeader =
            "RTP/AVP/TCP; unicast; interleaved=0-1; ssrc=DEADBEEF; mode=\"RECORD\""
                .parse()
                .unwrap();
        assert!(th.profile.unwrap().is_tcp());
        assert_eq!(th.interleaved, Some((0, 1)));
        assert_eq!(th.ssrc_list, vec![0xDEAD_BEEF]);
        assert!(matches!(th.mode.first(), Some(TransportMode::Record)));
        assert!(th.to_string().contains("ssrc=DEADBEEF"));
    }

    #[test]
    fn only_plain_rtsp1_udp_unicast_can_infer_the_companion_port() {
        use wire_codec::TextInspect;
        let wire = "RTP/AVP;unicast;client_port=5000;server_port=65534";
        for parsed in [
            wire.parse::<TransportHeader>().unwrap(),
            TransportHeader::inspect_text(wire).parsed.unwrap(),
        ] {
            assert_eq!(parsed.client_port, Some(TransportPorts::Single(5000)));
            assert_eq!(parsed.server_port, Some(TransportPorts::Single(65534)));
            assert!(
                parsed
                    .to_string()
                    .ends_with("client_port=5000;server_port=65534")
            );
            for (given, expected) in [
                (parsed.client_port, (5000, 5001)),
                (parsed.server_port, (65534, 65535)),
            ] {
                let ports = given.unwrap();
                assert_eq!(
                    parsed.unicast_ports(ports, &RtspVersion::V1).unwrap(),
                    expected
                );
                assert!(parsed.unicast_ports(ports, &RtspVersion::V2).is_err());
            }
        }
        let explicit: TransportHeader = "RTP/AVP;unicast;client_port=5000-5000".parse().unwrap();
        assert_eq!(explicit.client_port, Some(TransportPorts::Pair(5000, 5000)));
        assert!(explicit.to_string().ends_with("client_port=5000-5000"));
        for wire in [
            "RTP/AVP;multicast;client_port=5000;port=5000",
            "RTP/AVP/TCP;unicast;client_port=5000",
            "RTP/AVP;unicast;client_port=5000;ICE-ufrag=info",
            "RTP/AVP;unicast;client_port=5000;dest_addr=192.0.2.1:5000",
            "RTP/AVP;unicast;client_port=65535",
            "RTP/AVP;unicast;client_port=0",
        ] {
            let parsed = wire.parse::<TransportHeader>().unwrap();
            assert!(
                parsed
                    .unicast_ports(parsed.client_port.unwrap(), &RtspVersion::V1)
                    .is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn duplicates_reject_the_second_parameter_at_its_own_offset() {
        use wire_codec::{BitHit, NodeStatus, TextInspect};
        for field in ["client_port", "server_port", "port"] {
            let raw = format!(
                "RTP/AVP;unicast;{field}=5000-5000;{}=5000",
                field.to_ascii_uppercase()
            );
            let err = raw.parse::<TransportHeader>().unwrap_err();
            let report = TransportHeader::inspect_text(&raw);
            assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
            let [diagnostic] = report.tree.diagnostics.as_slice() else {
                panic!("one bad port")
            };
            let node = report.tree.get(diagnostic.node_id).unwrap();
            assert_eq!(node.name(), field);
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), raw.len() - 4..raw.len());
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
    }

    #[test]
    fn rtcp_mux_flag_is_valueless_and_single_port_roundtrips() {
        use wire_codec::TextInspect;
        let wire = "RTP/AVP;unicast;rtcp-mux;client_port=5000;server_port=6000";
        let parsed = wire.parse::<TransportHeader>().unwrap();
        let report = TransportHeader::inspect_text(wire);
        assert!(report.parsed.unwrap().rtcp_mux);
        assert!(report.tree.find_by_path("rtcp_mux").is_some());
        assert_eq!(parsed.client_port, Some(TransportPorts::Single(5000)));
        assert_eq!(parsed.server_port, Some(TransportPorts::Single(6000)));
        assert_eq!(
            parsed
                .unicast_ports(parsed.client_port.unwrap(), &RtspVersion::V1)
                .unwrap(),
            (5000, 5000)
        );
        assert!(
            parsed
                .to_string()
                .contains("RTCP-mux;client_port=5000;server_port=6000")
        );
        for value in ["RTCP-mux=0", "RTCP-mux=", "RTCP-mux;rtcp-mux"] {
            let bad = format!("RTP/AVP;unicast;{value}");
            assert!(bad.parse::<TransportHeader>().is_err());
            let inspected = TransportHeader::inspect_text(&bad);
            assert!(inspected.parsed.is_err());
            assert!(inspected.tree.find_by_path("rtcp_mux").is_some());
        }
    }

    #[test]
    fn mode_lookup_obeys_the_transport_grammar_of_the_message_version() {
        use wire_codec::{SyntaxValue, TextInspect, TextInspectWith, ValueKey};

        for (version, token, key) in [
            (RtspVersion::V2, "\"pLaY\"", Some("PLAY")),
            (RtspVersion::V2, "\"RECORD\"", None),
            (RtspVersion::V1, "\"pLaY\"", None),
            (RtspVersion::V1, "\"PLAY\"", Some("PLAY")),
            (RtspVersion::V1, "RECORD", Some("RECORD")),
            (RtspVersion::V1, "rEcOrD", None),
            (RtspVersion::Other("RTSP/2.1".into()), "\"PLAY\"", None),
        ] {
            let input = format!("RTP/AVP/TCP;unicast;mode={token}");
            let report = TransportHeader::inspect_text_with(&input, &version);
            let plain = TransportHeader::parse_text_with(&input, &version).unwrap();
            assert_eq!(report.parsed.unwrap().to_string(), plain.to_string());
            let mode = report.tree.find_by_path("mode").unwrap();
            let raw = token.trim_matches('"');
            assert_eq!(&input[mode.span.byte_range()], raw);
            assert_eq!(mode.value, SyntaxValue::Text(raw.into()));
            assert_eq!(mode.value_info().map(|v| v.key), key.map(ValueKey::Text));
            assert_eq!(mode.meaning.as_deref(), key);
            let rewritten = plain.to_string();
            assert!(rewritten.contains(";mode=\""));
            assert_eq!(
                TransportHeader::parse_text_with(&rewritten, &version)
                    .unwrap()
                    .to_string(),
                rewritten
            );
        }
        let unbound = TransportHeader::inspect_text("RTP/AVP;mode=\"pLaY\"");
        assert!(matches!(
            unbound.parsed.unwrap().mode.as_slice(),
            [TransportMode::Play]
        ));
        let mode = unbound.tree.find_by_path("mode").unwrap();
        assert!(mode.value_info().is_none());
        assert!(mode.desc.semantics.values.is_none());
    }

    #[test]
    fn quoted_mode_lists_store_each_extension_once_and_serialize_with_one_pair_of_quotes() {
        use wire_codec::{TextInspect, TextInspectWith};

        let raw = "RTP/AVP/TCP;MoDe=\"pLaY, foo, pLaY,\tBaR, rEcOrD\"";
        let v2 = TransportHeader::inspect_text_with(raw, &RtspVersion::V2);
        let v2 = v2.parsed.unwrap();
        assert!(matches!(
            v2.mode.as_slice(),
            [TransportMode::Play, TransportMode::Other(foo), TransportMode::Play,
             TransportMode::Other(bar), TransportMode::Other(record)]
            if foo == "foo" && bar == "BaR" && record == "rEcOrD"
        ));
        let canonical = "RTP/AVP/TCP;mode=\"PLAY,foo,PLAY,BaR,rEcOrD\"";
        assert_eq!(v2.to_string(), canonical);
        for input in [raw, canonical] {
            let parsed = TransportHeader::parse_text_with(input, &RtspVersion::V2).unwrap();
            assert_eq!(parsed.to_string(), canonical);
        }
        let v1 = "RTP/AVP/TCP;mode=\"PLAY,foo,RECORD\"";
        for parsed in [
            v1.parse::<TransportHeader>().unwrap(),
            TransportHeader::inspect_text(v1).parsed.unwrap(),
            TransportHeader::parse_text_with(v1, &RtspVersion::V1).unwrap(),
        ] {
            assert!(
                matches!(parsed.mode.as_slice(), [TransportMode::Play, TransportMode::Other(ext), TransportMode::Record] if ext == "foo")
            );
            assert_eq!(parsed.to_string(), v1);
        }
    }

    #[test]
    fn incomplete_quotes_and_invalid_modes_are_diagnosed_at_the_original_slice() {
        use wire_codec::{NodeStatus, TextInspectWith};

        for (value, path, invalid) in [
            ("PLAY", "mode", "PLAY"),
            ("\"PLAY,foo", "mode", "\"PLAY,foo"),
            ("PLAY,foo\"", "mode", "PLAY,foo\""),
            ("\"PLAY\",\"foo\"", "mode", "\"PLAY\",\"foo\""),
            ("\"\"", "mode", ""),
            ("\"PLAY,,foo\"", "mode[1]", ""),
            ("\"PLAY,\"", "mode[1]", ""),
            ("\"PLAY,foo bar\"", "mode[1]", "foo bar"),
            ("\"PLAY,foo/2\"", "mode[1]", "foo/2"),
        ] {
            let input = format!("RTP/AVP/TCP;mode={value};unicast");
            let report = TransportHeader::inspect_text_with(&input, &RtspVersion::V2);
            let error = TransportHeader::parse_text_with(&input, &RtspVersion::V2).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(&input[node.span.byte_range()], invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert!(node.value_info().is_none());
            assert!(node.meaning.is_none());
            if path == "mode[1]" {
                let first = report.tree.find_by_path("mode[0]").unwrap();
                assert_eq!(first.meaning.as_deref(), Some("PLAY"));
                assert_eq!(node.span.byte_range().start, input.find(',').unwrap() + 1);
            }
        }
    }

    #[test]
    fn transport_header_distinguishes_rtsp_1_0_and_2_0_parameter_sources() {
        use wire_codec::{RefOrigin, RefRole, TextInspectWith};

        let v1 = "RTP/AVP;unicast;destination=192.0.2.1;client_port=5000-5001;server_port=6000-6001;port=7000-7001;ttl=16;append;mode=\"RECORD\"";
        let v1_report = TransportHeader::inspect_text_with(v1, &RtspVersion::V1);
        assert!(v1_report.parsed.is_ok());
        let profile = v1_report.tree.find_by_path("profile").unwrap();
        assert_eq!(
            profile.value_info().unwrap().key,
            wire_codec::ValueKey::Text("RTP/AVP")
        );
        let mode = v1_report.tree.find_by_path("mode").unwrap();
        assert_eq!(
            mode.value_info().unwrap().key,
            wire_codec::ValueKey::Text("RECORD")
        );
        for field in [
            "destination",
            "client_port",
            "server_port",
            "port",
            "append",
        ] {
            let node = v1_report.tree.find_by_path(field).unwrap();
            let cites: Vec<_> = node.semantics().refs().map(|r| r.citation()).collect();
            assert_eq!(cites, ["RFC 2326 §12.39"], "{field}");
            assert_eq!(
                node.semantics().sources().next().unwrap().0,
                RefOrigin::Field,
                "{field}"
            );
        }
        assert_eq!(
            v1_report.tree.find_by_path("ttl").unwrap().desc.unit,
            Some("hops")
        );

        let v2 = "RTP/AVP/TCP;unicast;interleaved=0-1;dest_addr=192.0.2.53:4588;src_addr=198.51.100.241:6256;setup=active;connection=new;RTCP-mux;MIKEY=AQID;ssrc=DEADBEEF";
        let v2_report = TransportHeader::inspect_text_with(v2, &RtspVersion::V2);
        assert!(v2_report.parsed.is_ok());
        for field in ["dest_addr", "src_addr", "mikey"] {
            let node = v2_report.tree.find_by_path(field).unwrap();
            let cites: Vec<_> = node.semantics().refs().map(|r| r.citation()).collect();
            assert_eq!(cites, ["RFC 7826 §18.54"], "{field}");
        }
        let setup = v2_report.tree.find_by_path("setup").unwrap();
        assert_eq!(setup.value_info().unwrap().label, "Active");
        assert_eq!(
            setup
                .semantics()
                .sources()
                .map(|(origin, r)| (origin, r.role, r.spec.id, r.clause))
                .collect::<Vec<_>>(),
            [
                (
                    RefOrigin::Table,
                    RefRole::ValueTable,
                    "RFC 7826",
                    Some("18.54")
                ),
                (RefOrigin::Field, RefRole::Syntax, "RFC 7826", Some("18.54")),
                (RefOrigin::Field, RefRole::Semantics, "RFC 4145", Some("4")),
            ],
        );
        let mux_cites: Vec<_> = v2_report
            .tree
            .find_by_path("rtcp_mux")
            .unwrap()
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert_eq!(mux_cites, ["RFC 7826 §18.54", "RFC 5761"]);
        let interleaved_cites: Vec<_> = v2_report
            .tree
            .find_by_path("interleaved")
            .unwrap()
            .semantics()
            .refs()
            .take(2)
            .map(|r| r.citation())
            .collect();
        assert_eq!(interleaved_cites, ["RFC 7826 §14", "RFC 2326 §10.12"]);
        let ssrc_cites: Vec<_> = v2_report
            .tree
            .find_by_path("ssrc")
            .unwrap()
            .semantics()
            .refs()
            .take(2)
            .map(|r| r.citation())
            .collect();
        assert_eq!(ssrc_cites, ["RFC 3550 §5.1", "RFC 7826 §18.54"]);
    }

    #[test]
    fn multicast_validation_rejects_link_local_and_privileged_ports() {
        let link_local: TransportHeader =
            "RTP/AVP;multicast;destination=224.0.0.251;port=20000-20001"
                .parse()
                .unwrap();
        assert!(link_local.multicast_destination_ip().is_err());

        let low_port: TransportHeader = "RTP/AVP;multicast;destination=239.255.1.1;port=500-501"
            .parse()
            .unwrap();
        assert!(low_port.multicast_destination_ip().is_ok());
        assert!(low_port.validate_multicast_ports().is_err());

        let valid: TransportHeader = "RTP/AVP;multicast;destination=239.255.1.1;port=20000-20001"
            .parse()
            .unwrap();
        assert_eq!(valid.validate_multicast_ports().unwrap(), (20_000, 20_001));
    }
}
