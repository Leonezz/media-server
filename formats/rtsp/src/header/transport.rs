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
        let port = second.parse::<u16>().map_err(|err| {
            RtspMessageError::InvalidRtspMessageFormat(format!(
                "parse u16 port number failed: {}, {}",
                second, err
            ))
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

#[derive(Debug, Default, Clone, wire_codec::WireSchema)]
#[wire(name = "rtsp_transport_header")]
pub struct TransportHeader {
    pub profile: Option<TransportProtocol>,
    pub cast: Option<TransportCast>,
    pub interleaved: Option<(u8, u8)>,
    pub ttl: Option<u8>,
    pub layers: Option<u8>,
    #[wire(rename = "ssrc")]
    pub ssrc_list: Vec<u32>,
    pub mode: Vec<TransportMode>,
    pub dest_addr: Vec<Addr>,
    pub src_addr: Vec<Addr>,
    pub setup: Option<Setup>,
    pub connection: Option<Connection>,
    pub rtcp_mux: bool,
    pub mikey: Option<String>,

    pub client_port: Option<(u16, u16)>,
    pub server_port: Option<(u16, u16)>,
    pub port: Option<(u16, u16)>,
    pub append: bool,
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
        if let Some(client_port) = &self.client_port {
            result.push(format!("client_port={}-{}", client_port.0, client_port.1));
        }
        if let Some(server_port) = &self.server_port {
            result.push(format!("server_port={}-{}", server_port.0, server_port.1));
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
                            RtspMessageError::InvalidRtspMessageFormat(format!(
                                "[transport header] parsed layers as u8 value failed, {}, {}",
                                v, err
                            ))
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
                                RtspMessageError::InvalidRtspMessageFormat(format!(
                                    "[transport header] parse interleaved failed: {}, {}",
                                    raw, err
                                ))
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
                        RtspMessageError::InvalidRtspMessageFormat(format!(
                            "[transport header] parse ttl failed: {}, {}",
                            v, err,
                        ))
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
                                parsed.map_err(|err| {
                                    RtspMessageError::InvalidRtspMessageFormat(format!(
                                        "[transport header] parse ssrc failed: {}, {}",
                                        raw, err
                                    ))
                                })
                            })?);
                    }
                }
                "RTCP-mux" => {
                    result.rtcp_mux =
                        cursor.try_map_str(f.rtcp_mux, k, |_| Ok::<_, RtspMessageError>(true))?;
                }
                "setup" => {
                    result.setup = Some(cursor.try_map_str(f.setup, v, |raw| match raw {
                        "active" => Ok(Setup::Active),
                        "passive" => Ok(Setup::Passive),
                        "actpass" => Ok(Setup::Actpass),
                        _ => Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                            "[transport header] invalid setup: {}",
                            raw
                        ))),
                    })?);
                }
                "connection" => {
                    result.connection =
                        Some(cursor.try_map_str(f.connection, v, |raw| match raw {
                            "new" => Ok(Connection::New),
                            "existing" => Ok(Connection::Existing),
                            _ => Err(RtspMessageError::InvalidRtspMessageFormat(format!(
                                "[transport header] invalid connection: {}",
                                raw
                            ))),
                        })?);
                }
                "destination" => {
                    if !v.is_empty() {
                        result.destination = Some(cursor.try_map_str(f.destination, v, |raw| {
                            Ok::<_, RtspMessageError>(raw.to_owned())
                        })?);
                    }
                }
                "append" => {
                    result.append =
                        cursor.try_map_str(f.append, k, |_| Ok::<_, RtspMessageError>(true))?;
                }
                "port" => {
                    cursor.try_map_str(f.port, v, |raw| {
                        result.port = Some(parse_number_range::<u16>(raw).map_err(|err| {
                            RtspMessageError::InvalidRtspMessageFormat(format!(
                                "[transport header] parse port range for port failed: {}, {}",
                                raw, err
                            ))
                        })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                "client_port" => {
                    cursor.try_map_str(f.client_port, v, |raw| {
                        result.client_port = Some(parse_number_range::<u16>(raw).map_err(|err| {
                            RtspMessageError::InvalidRtspMessageFormat(format!(
                                "[transport header] parse port range for client_port failed: {}, {}",
                                raw, err
                            ))
                        })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                "server_port" => {
                    cursor.try_map_str(f.server_port, v, |raw| {
                        result.server_port = Some(parse_number_range::<u16>(raw).map_err(|err| {
                            RtspMessageError::InvalidRtspMessageFormat(format!(
                                "[transport header] parse port range for server_port failed: {}, {}",
                                raw, err
                            ))
                        })?);
                        Ok::<_, RtspMessageError>(())
                    })?;
                }
                _ => {
                    // ignore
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
}
