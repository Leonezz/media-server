//! GB/T 28181 SDP extension lines (`y=` 10-digit SSRC, `f=` codec descriptor, `TCP/RTP/AVP`).

use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::{SipFormatError, SipFormatResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum GbMediaTransport {
    Udp,
    TcpPassive,
    TcpActive,
}

impl GbMediaTransport {
    pub fn proto_str(self) -> &'static str {
        match self {
            Self::Udp => "RTP/AVP",
            Self::TcpPassive | Self::TcpActive => "TCP/RTP/AVP",
        }
    }
}

/// GB/T 28181 session description focused on live Play/Push negotiation.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "gb28181_sdp", spec = media_standards::GB_T_28181_2022, syntax = "Annex F")]
#[wire_scope(line, doc = "Single SDP description line.")]
#[wire_transient(line_prefix, doc = "Single-character SDP field type prefix.")]
#[wire_transient(line_value, doc = "Text value of an SDP description line.")]
#[wire_transient(
    ssrc_y,
    doc = "Ten-digit GB/T 28181 y= synchronization source identifier."
)]
#[wire_transient(media_f, doc = "GB/T 28181 f= media format descriptor line.")]
pub struct Gb28181Sdp {
    #[wire(skip)]
    pub session_name: String,
    #[wire(skip)]
    pub owner_id: String,
    #[wire(skip)]
    pub connection_ip: String,
    #[wire(skip)]
    pub media_port: u16,
    #[wire(skip)]
    pub payload_type: u8,
    #[wire(skip)]
    pub transport: GbMediaTransport,
    #[wire(skip)]
    pub is_sendonly: bool,
    /// 10-digit GB/T 28181 `y=` SSRC (`0...` live, `1...` playback).
    #[wire(skip)]
    pub ssrc: Option<String>,
    /// Optional GB/T 28181 `f=` media format descriptor.
    #[wire(skip)]
    pub format_desc: Option<String>,
}

impl Gb28181Sdp {
    pub fn new_live(
        owner_id: impl Into<String>,
        connection_ip: impl Into<String>,
        media_port: u16,
        transport: GbMediaTransport,
        ssrc: impl Into<String>,
        is_sendonly: bool,
    ) -> Self {
        Self {
            session_name: "Play".to_owned(),
            owner_id: owner_id.into(),
            connection_ip: connection_ip.into(),
            media_port,
            payload_type: 96,
            transport,
            is_sendonly,
            ssrc: Some(ssrc.into()),
            format_desc: None,
        }
    }

    pub fn ssrc_u32(&self) -> SipFormatResult<Option<u32>> {
        self.ssrc
            .as_deref()
            .map(|s| {
                if s.len() != 10 || !s.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(SipFormatError::InvalidSdpField { field: "y" });
                }
                s.parse::<u32>()
                    .map_err(|_| SipFormatError::InvalidSdpField { field: "y" })
            })
            .transpose()
    }

    pub fn try_to_wire_string(&self) -> SipFormatResult<String> {
        let ctl = crate::message::contains_ctl;
        if ctl(&self.owner_id) {
            return Err(SipFormatError::InvalidSdpField { field: "o" });
        }
        if ctl(&self.session_name) {
            return Err(SipFormatError::InvalidSdpField { field: "s" });
        }
        if ctl(&self.connection_ip) {
            return Err(SipFormatError::InvalidSdpField { field: "c" });
        }
        if self.ssrc.as_deref().is_some_and(ctl) {
            return Err(SipFormatError::InvalidSdpField { field: "y" });
        }
        if self.format_desc.as_deref().is_some_and(ctl) {
            return Err(SipFormatError::InvalidSdpField { field: "f" });
        }
        let mut s = String::with_capacity(256);
        s.push_str("v=0\r\n");
        let family = if self.connection_ip.parse::<std::net::Ipv6Addr>().is_ok() {
            "IP6"
        } else {
            "IP4"
        };
        s.push_str(&format!(
            "o={} 0 0 IN {family} {}\r\n",
            self.owner_id, self.connection_ip
        ));
        s.push_str(&format!("s={}\r\n", self.session_name));
        s.push_str(&format!("c=IN {family} {}\r\n", self.connection_ip));
        s.push_str("t=0 0\r\n");
        s.push_str(&format!(
            "m=video {} {} {}\r\n",
            self.media_port,
            self.transport.proto_str(),
            self.payload_type
        ));
        s.push_str(&format!("a=rtpmap:{} PS/90000\r\n", self.payload_type));
        s.push_str(if self.is_sendonly {
            "a=sendonly\r\n"
        } else {
            "a=recvonly\r\n"
        });
        match self.transport {
            GbMediaTransport::TcpPassive => {
                s.push_str("a=setup:passive\r\n");
                s.push_str("a=connection:new\r\n");
            }
            GbMediaTransport::TcpActive => {
                s.push_str("a=setup:active\r\n");
                s.push_str("a=connection:new\r\n");
            }
            GbMediaTransport::Udp => {}
        }
        if let Some(ref y) = self.ssrc {
            s.push_str(&format!("y={y}\r\n"));
        }
        if let Some(ref f) = self.format_desc {
            s.push_str(&format!("f={f}\r\n"));
        }
        Ok(s)
    }

    pub fn parse(input: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }
}

impl TextInspect for Gb28181Sdp {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        let mut session_name = String::new();
        let mut owner_id = String::new();
        let mut connection_ip = String::new();
        let mut media_port = 0u16;
        let mut payload_type = 96u8;
        let mut is_tcp = false;
        let mut tcp_setup = None;
        let mut is_sendonly = false;
        let mut ssrc = None;
        let mut format_desc = None;
        let mut idx = 0u32;

        if c.remaining_str().ends_with('\r') {
            return Err(SipFormatError::InvalidSdpField { field: "line" });
        }
        while let Some(line) = c.next_line() {
            if line.is_empty() {
                continue;
            }
            c.scope_str_indexed(f.line, idx, line, |lc| {
                if crate::message::contains_ctl(line) {
                    return Err(SipFormatError::InvalidSdpField { field: "line" });
                }
                if let Some(v) = line.strip_prefix("s=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    lc.record_str(f.line_value, v);
                    session_name = v.to_owned();
                } else if let Some(v) = line.strip_prefix("o=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    lc.record_str(f.line_value, v);
                    owner_id = v.split_whitespace().next().unwrap_or_default().to_owned();
                } else if let Some(v) = line.strip_prefix("c=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    lc.record_str(f.line_value, v);
                    if let Some(ip) = v.split_whitespace().nth(2) {
                        connection_ip = ip.to_owned();
                    }
                } else if let Some(v) = line.strip_prefix("m=video ") {
                    lc.record_str(f.line_prefix, &line[..8]);
                    lc.record_str(f.line_value, v);
                    let mut parts = v.split_whitespace();
                    media_port = parts
                        .next()
                        .ok_or(SipFormatError::InvalidSdpField { field: "m" })?
                        .parse::<u16>()
                        .map_err(|_| SipFormatError::InvalidSdpField { field: "m" })?;
                    let proto = parts
                        .next()
                        .ok_or(SipFormatError::InvalidSdpField { field: "m" })?;
                    is_tcp = proto.eq_ignore_ascii_case("TCP/RTP/AVP");
                    if let Some(pt_str) = parts.next() {
                        payload_type = pt_str
                            .parse::<u8>()
                            .map_err(|_| SipFormatError::InvalidSdpField { field: "m" })?;
                    }
                } else if line == "a=sendonly" {
                    lc.record_str(f.line_prefix, &line[..2]);
                    lc.record_str(f.line_value, &line[2..]);
                    is_sendonly = true;
                } else if line == "a=recvonly" {
                    lc.record_str(f.line_prefix, &line[..2]);
                    lc.record_str(f.line_value, &line[2..]);
                    is_sendonly = false;
                } else if let Some(setup) = line.strip_prefix("a=setup:") {
                    lc.record_str(f.line_prefix, &line[..8]);
                    lc.record_str(f.line_value, setup);
                    tcp_setup = Some(setup.trim().to_ascii_lowercase());
                } else if let Some(y_raw) = line.strip_prefix("y=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    let y = y_raw.trim();
                    lc.try_map_str(f.ssrc_y, y, |tok| {
                        if tok.len() != 10 || !tok.bytes().all(|b| b.is_ascii_digit()) {
                            return Err(SipFormatError::InvalidSdpField { field: "y" });
                        }
                        Ok::<_, SipFormatError>(tok)
                    })?;
                    ssrc = Some(y.to_owned());
                } else if let Some(fd) = line.strip_prefix("f=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    lc.record_str(f.media_f, fd);
                    format_desc = Some(fd.to_owned());
                } else if let Some((k_end, _)) = line.match_indices('=').next() {
                    lc.record_str(f.line_prefix, &line[..k_end + 1]);
                    if k_end + 1 < line.len() {
                        lc.record_str(f.line_value, &line[k_end + 1..]);
                    }
                } else {
                    lc.record_str(f.line_value, line);
                }
                Ok::<_, SipFormatError>(())
            })?;
            idx = idx.saturating_add(1);
        }
        if connection_ip.is_empty() {
            return Err(SipFormatError::InvalidSdpField { field: "c" });
        }
        let transport = if is_tcp {
            match tcp_setup.as_deref() {
                Some("active") => GbMediaTransport::TcpActive,
                _ => GbMediaTransport::TcpPassive,
            }
        } else {
            GbMediaTransport::Udp
        };
        Ok(Self {
            session_name,
            owner_id,
            connection_ip,
            media_port,
            payload_type,
            transport,
            is_sendonly,
            ssrc,
            format_desc,
        })
    }
}
