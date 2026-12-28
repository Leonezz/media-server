use std::{fmt, str::FromStr};

use num::Integer;

use crate::errors::RtspMessageError;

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

#[derive(Clone)]
pub enum TransportMode {
    Play,
    Record,
    Other(String),
}

impl fmt::Display for TransportMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Play => write!(f, "PLAY"),
            Self::Record => write!(f, "RECORD"),
            Self::Other(str) => write!(f, "{}", str),
        }
    }
}

impl fmt::Debug for TransportMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

#[derive(Clone, Copy)]
pub enum TransportCast {
    Unicast,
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

#[derive(Clone, Copy)]
pub enum Setup {
    Active,
    Passive,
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

#[derive(Clone, Copy)]
pub enum Connection {
    New,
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

/// RTSP `Transport` header supporting both RTSP 1.0 and RTSP 2.0 parameters.
#[derive(Debug, Default, Clone, wire_codec::WireSchema)]
#[wire(
    name = "rtsp_transport_header",
    spec = media_standards::RFC7826,
    syntax = "18.54",
    reference(spec = media_standards::RFC2326, clause = "12.39", role = syntax)
)]
pub struct TransportHeader {
    /// Transport protocol, profile, and lower-layer transport (e.g. RTP/AVP/UDP or RTP/AVP/TCP).
    pub profile: Option<TransportProtocol>,
    /// Delivery transmission mode (`unicast` or `multicast`).
    pub cast: Option<TransportCast>,
    /// Interleaved binary channel number or range (`ch1[-ch2]`, 0..=255) for TCP multiplexing.
    #[wire(
        semantics = "14",
        reference(spec = media_standards::RFC2326, clause = "10.12", role = semantics)
    )]
    pub interleaved: Option<(u8, u8)>,
    /// Multicast IP Time-To-Live hop count limit (0..=255).
    #[wire(unit = "hops")]
    pub ttl: Option<u8>,
    /// Number of multicast transport layers (0..=255).
    pub layers: Option<u8>,
    /// RTP Synchronization Source (SSRC) 32-bit hexadecimal identifier(s).
    #[wire(
        rename = "ssrc",
        reference(spec = media_standards::RFC3550, clause = "5.1", role = semantics)
    )]
    pub ssrc_list: Vec<u32>,
    /// Permitted stream operation mode(s) (`PLAY` in RTSP 1.0/2.0; `RECORD` in RTSP 1.0).
    pub mode: Vec<TransportMode>,
    /// Destination address/port specification(s) for media delivery.
    #[wire(
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        note = "RTSP 2.0 parameter replacing RTSP 1.0 destination, client_port, and port."
    )]
    pub dest_addr: Vec<Addr>,
    /// Source address/port specification(s) for media delivery.
    #[wire(
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        note = "RTSP 2.0 parameter replacing RTSP 1.0 source and server_port."
    )]
    pub src_addr: Vec<Addr>,
    /// Connection-oriented transport setup role (`active`, `passive`, or `actpass`).
    #[wire(
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        reference(spec = media_standards::RFC4145, clause = "4", role = semantics)
    )]
    pub setup: Option<Setup>,
    /// Connection-oriented transport reuse policy (`new` or `existing`).
    #[wire(
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        reference(spec = media_standards::RFC4145, clause = "4", role = semantics)
    )]
    pub connection: Option<Connection>,
    /// Signals multiplexing of RTP and RTCP packets on a single port (`RTCP-mux`).
    #[wire(
        direct_only,
        spec = media_standards::RFC7826,
        syntax = "18.54",
        reference(spec = media_standards::RFC5761, role = semantics)
    )]
    pub rtcp_mux: bool,
    /// Base64-encoded Multimedia Internet KEYing (MIKEY) parameter for SRTP key management.
    #[wire(direct_only, spec = media_standards::RFC7826, syntax = "18.54")]
    pub mikey: Option<String>,

    /// Client unicast RTP/RTCP port or port range.
    #[wire(
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 parameter; replaced by dest_addr/src_addr in RTSP 2.0."
    )]
    pub client_port: Option<(u16, u16)>,
    /// Server unicast RTP/RTCP port or port range.
    #[wire(
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 parameter; replaced by src_addr/dest_addr in RTSP 2.0."
    )]
    pub server_port: Option<(u16, u16)>,
    /// Multicast RTP/RTCP port or port range.
    #[wire(
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 multicast parameter; replaced by dest_addr in RTSP 2.0."
    )]
    pub port: Option<(u16, u16)>,
    /// Requests appending recorded data to an existing resource when `mode=RECORD`.
    #[wire(
        direct_only,
        spec = media_standards::RFC2326,
        syntax = "12.39",
        note = "RTSP 1.0 parameter valid only with mode=RECORD."
    )]
    pub append: bool,
    /// Destination host address for media stream delivery.
    #[wire(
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
                "mode={}",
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
            if let Some((rtp, rtcp)) = ports {
                result.push(if self.rtcp_mux && rtp == rtcp {
                    format!("{key}={rtp}")
                } else {
                    format!("{key}={rtp}-{rtcp}")
                });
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
impl wire_codec::InspectLabel for TransportCast {}
impl wire_codec::InspectLabel for TransportMode {}
impl wire_codec::InspectLabel for Addr {}
impl wire_codec::InspectLabel for Setup {}
impl wire_codec::InspectLabel for Connection {}

impl wire_codec::TextInspect for TransportHeader {
    type Error = RtspMessageError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut result = Self::default();
        let (mut single_client, mut single_server, mut has_extension) = (false, false, false);
        let params: Vec<&str> = cursor.remaining_str().split(';').collect();
        for param in params {
            let param = param.trim();
            if param.is_empty() {
                continue;
            }
            let (k, v) = param
                .split_once('=')
                .map(|(k, v)| (k.trim(), v.trim()))
                .unwrap_or((param, ""));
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
                "mode" => {
                    for mode in v.split(',') {
                        let m = cursor.try_map_str(f.mode, mode, |raw| {
                            Ok::<_, RtspMessageError>(match raw.trim().to_uppercase().as_str() {
                                "PLAY" | "\"PLAY\"" => TransportMode::Play,
                                "RECORD" | "\"RECORD\"" => TransportMode::Record,
                                _ => TransportMode::Other(v.to_owned()),
                            })
                        })?;
                        result.mode.push(m);
                    }
                }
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
                "port" => {
                    cursor.try_map_str(f.port, v, |raw| {
                        result.port = Some(parse_number_range::<u16>(raw).map_err(|err| {
                            RtspMessageError::InvalidInteger {
                                field: "transport.port",
                                source: err,
                            }
                        })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                "client_port" => {
                    cursor.try_map_str(f.client_port, v, |raw| {
                        single_client = !raw.contains('-');
                        result.client_port =
                            Some(parse_number_range::<u16>(raw).map_err(|err| {
                                RtspMessageError::InvalidInteger {
                                    field: "transport.client_port",
                                    source: err,
                                }
                            })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                "server_port" => {
                    cursor.try_map_str(f.server_port, v, |raw| {
                        single_server = !raw.contains('-');
                        result.server_port =
                            Some(parse_number_range::<u16>(raw).map_err(|err| {
                                RtspMessageError::InvalidInteger {
                                    field: "transport.server_port",
                                    source: err,
                                }
                            })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                _ => has_extension = true,
            }
        }

        // RFC 2326 §12.39 permits a single number for a unicast RTP/RTCP
        // pair. Apply the conventional RFC 3550 §11 assignment only to a
        // plain UDP offer/answer. A bare odd number would require changing
        // the advertised RTP port, so leave it ambiguous for SETUP to reject.
        // An explicit N-N is never shorthand for N-(N+1).
        if !has_extension
            && matches!(result.profile, Some(TransportProtocol::RtpAvpUdp))
            && matches!(result.cast, Some(TransportCast::Unicast))
            && !result.rtcp_mux
            && result.interleaved.is_none()
            && result.port.is_none()
            && result.dest_addr.is_empty()
            && result.src_addr.is_empty()
            && result.setup.is_none()
            && result.connection.is_none()
            && result.mikey.is_none()
        {
            for (single, ports) in [
                (single_client, &mut result.client_port),
                (single_server, &mut result.server_port),
            ] {
                if single
                    && let Some((rtp, rtcp)) = ports
                    && *rtp != 0
                    && (*rtp).is_multiple_of(2)
                {
                    *rtcp = *rtp + 1;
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
            assert_eq!(parsed.client_port, Some((5000, 5001)));
            assert_eq!(parsed.server_port, Some((65534, 65535)));
            assert!(!parsed.rtcp_mux);
        }
        for wire in [
            "RTP/AVP;unicast;client_port=5000-5000",
            "RTP/AVP;unicast;client_port=5000;RTCP-mux",
            "RTP/AVP;multicast;client_port=5000;port=5000",
            "RTP/AVP/TCP;unicast;client_port=5000",
            "RTP/AVP;unicast;client_port=5000;ICE-ufrag=info",
            "RTP/AVP;unicast;client_port=5000;dest_addr=192.0.2.1:5000",
        ] {
            let parsed = wire.parse::<TransportHeader>().unwrap();
            assert_eq!(parsed.client_port, Some((5000, 5000)), "{wire}");
        }
        let odd: TransportHeader = "RTP/AVP;unicast;server_port=65535".parse().unwrap();
        assert_eq!(odd.server_port, Some((65535, 65535)));
    }

    #[test]
    fn rtcp_mux_flag_is_valueless_and_single_port_roundtrips() {
        use wire_codec::TextInspect;
        let wire = "RTP/AVP;unicast;rtcp-mux;client_port=5000;server_port=6000";
        let parsed = wire.parse::<TransportHeader>().unwrap();
        let report = TransportHeader::inspect_text(wire);
        assert!(report.parsed.unwrap().rtcp_mux);
        assert!(report.tree.find_by_path("rtcp_mux").is_some());
        assert_eq!(parsed.client_port, Some((5000, 5000)));
        assert_eq!(parsed.server_port, Some((6000, 6000)));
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
    fn transport_header_distinguishes_rtsp_1_0_and_2_0_parameter_sources() {
        use wire_codec::{RefOrigin, TextInspect};

        let v1 = "RTP/AVP;unicast;destination=192.0.2.1;client_port=5000-5001;server_port=6000-6001;port=7000-7001;ttl=16;append;mode=\"RECORD\"";
        let v1_report = TransportHeader::inspect_text(v1);
        assert!(v1_report.parsed.is_ok());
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
        let v2_report = TransportHeader::inspect_text(v2);
        assert!(v2_report.parsed.is_ok());
        for field in ["dest_addr", "src_addr", "mikey"] {
            let node = v2_report.tree.find_by_path(field).unwrap();
            let cites: Vec<_> = node.semantics().refs().map(|r| r.citation()).collect();
            assert_eq!(cites, ["RFC 7826 §18.54"], "{field}");
        }
        let setup_cites: Vec<_> = v2_report
            .tree
            .find_by_path("setup")
            .unwrap()
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect();
        assert_eq!(setup_cites, ["RFC 7826 §18.54", "RFC 4145 §4"]);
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
