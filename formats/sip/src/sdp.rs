//! GB/T 28181 SDP extension lines (`y=` 10-digit SSRC, `f=` codec descriptor, `TCP/RTP/AVP`).

use std::net::IpAddr;

use sdp_formats::session::{
    SDPAddrType, SDPConnectionInformation, SDPMediaLine, SDPNetType, SDPOrigin, Sdp,
};
use wire_codec::{FieldSpec, InspectLabel, StructSchema, TextCursor, TextInspect, WireSchema};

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
#[wire_transient(padding, doc = "Whitespace between SDP tokens.")]
#[wire_transient(
    tcp_setup,
    doc = "Active or passive role encoded in the TCP transport variant."
)]
#[wire_opaque(line_value, doc = "SDP extension outside the GB/T 28181 live profile.")]
pub struct Gb28181Sdp {
    /// Session label in the s= line.
    pub session_name: String,
    /// Originator username identifying the device or channel.
    pub owner_id: String,
    /// Numeric unicast destination for live PS-RTP, without SIP brackets.
    pub connection_ip: IpAddr,
    /// Video transport port.
    pub media_port: u16,
    /// Selected RTP payload type.
    pub payload_type: u8,
    /// RTP profile and the negotiated TCP setup role, if any.
    pub transport: GbMediaTransport,
    /// Whether the peer advertises a send-only stream.
    pub is_sendonly: bool,
    /// Ten-digit GB/T 28181 synchronization source, including leading zeroes.
    #[wire(rename = "ssrc_y")]
    pub ssrc: Option<String>,
    /// Optional GB/T 28181 media format descriptor.
    #[wire(rename = "media_f")]
    pub format_desc: Option<String>,
}

// Preserve the existing whitespace grammar. Each slice comes from this
// occurrence in the original line, including repeated numbers and addresses.
fn word<'a>(c: &mut impl TextCursor<'a>, rest: &mut &'a str, index: u32) -> &'a str {
    let body = rest.trim_start();
    if body.len() != rest.len() {
        c.record_str_indexed(
            Gb28181Sdp::F.padding,
            index,
            &rest[..rest.len() - body.len()],
        );
    }
    let (value, tail) = body.split_at(body.find(char::is_whitespace).unwrap_or(body.len()));
    *rest = tail;
    value
}

// Extra SDP tokens are described by their standard schema. The GB projection
// only keeps values used in live negotiation.
fn standard_fields<'a>(
    c: &mut impl TextCursor<'a>,
    rest: &mut &'a str,
    start: u32,
    fields: &[FieldSpec],
) {
    for (index, &field) in (start..).zip(fields) {
        let token = word(c, rest, index);
        if token.is_empty() {
            break;
        }
        c.record_str(field, token);
    }
}

fn parse_ssrc(value: &str) -> SipFormatResult<u32> {
    if value.len() != 10 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SipFormatError::InvalidSdpField { field: "y" });
    }
    value
        .parse()
        .map_err(|_| SipFormatError::InvalidSdpField { field: "y" })
}

impl Gb28181Sdp {
    pub fn new_live(
        owner_id: impl Into<String>,
        connection_ip: IpAddr,
        media_port: u16,
        transport: GbMediaTransport,
        ssrc: impl Into<String>,
        is_sendonly: bool,
    ) -> Self {
        Self {
            session_name: "Play".to_owned(),
            owner_id: owner_id.into(),
            connection_ip,
            media_port,
            payload_type: 96,
            transport,
            is_sendonly,
            ssrc: Some(ssrc.into()),
            format_desc: None,
        }
    }

    pub fn ssrc_u32(&self) -> SipFormatResult<Option<u32>> {
        self.ssrc.as_deref().map(parse_ssrc).transpose()
    }

    pub fn try_to_wire_string(&self) -> SipFormatResult<String> {
        let ctl = crate::message::contains_ctl;
        if ctl(&self.owner_id) {
            return Err(SipFormatError::InvalidSdpField { field: "o" });
        }
        if ctl(&self.session_name) {
            return Err(SipFormatError::InvalidSdpField { field: "s" });
        }
        self.ssrc_u32()?;
        if self.format_desc.as_deref().is_some_and(ctl) {
            return Err(SipFormatError::InvalidSdpField { field: "f" });
        }
        let mut s = String::with_capacity(256);
        let connection = SDPConnectionInformation::unicast(self.connection_ip);
        s.push_str("v=0\r\n");
        s.push_str(&format!(
            "o={} 0 0 {} {} {}\r\n",
            self.owner_id, connection.net_type, connection.addr_type, self.connection_ip
        ));
        s.push_str(&format!("s={}\r\n", self.session_name));
        s.push_str(&connection.to_string());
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
        let mut connection_ip = None;
        let mut media_port = 0u16;
        let mut payload_type = 96u8;
        let mut is_tcp = false;
        let mut tcp_active = false;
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
                    session_name = lc.record_str(f.session_name, v).to_owned();
                } else if let Some(mut v) = line.strip_prefix("o=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    let user = word(lc, &mut v, 0);
                    owner_id = lc.record_str(f.owner_id, user).to_owned();
                    let o = &SDPOrigin::F;
                    standard_fields(
                        lc,
                        &mut v,
                        1,
                        &[
                            o.session_id,
                            o.session_version,
                            o.net_type,
                            o.addr_type,
                            o.unicast_address,
                        ],
                    );
                    if !v.is_empty() {
                        lc.record_str(f.line_value, v);
                    }
                } else if let Some(mut v) = line.strip_prefix("c=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    let conn = &SDPConnectionInformation::F;
                    let invalid = || SipFormatError::InvalidSdpField { field: "c" };
                    let network = word(lc, &mut v, 0);
                    lc.try_map_str(conn.net_type, network, |raw| match SDPNetType::from(raw) {
                        SDPNetType::IN => Ok(SDPNetType::IN),
                        _ => Err(invalid()),
                    })?;
                    let family = word(lc, &mut v, 1);
                    let family = lc.try_map_str(conn.addr_type, family, |raw| {
                        match SDPAddrType::from(raw) {
                            family @ (SDPAddrType::IP4 | SDPAddrType::IP6) => Ok(family),
                            _ => Err(invalid()),
                        }
                    })?;
                    let address = word(lc, &mut v, 2);
                    connection_ip = Some(lc.try_map_str(f.connection_ip, address, |raw| {
                        let ip = raw.parse::<IpAddr>().map_err(|_| invalid())?;
                        if !matches!(
                            (family, ip),
                            (SDPAddrType::IP4, IpAddr::V4(_)) | (SDPAddrType::IP6, IpAddr::V6(_))
                        ) || !v.trim().is_empty()
                        {
                            return Err(invalid());
                        }
                        Ok(ip)
                    })?);
                    if !v.is_empty() {
                        lc.record_str_indexed(f.padding, 3, v);
                    }
                } else if let Some(mut v) = line.strip_prefix("m=video ") {
                    lc.record_str(f.line_prefix, &line[..8]);
                    let invalid = || SipFormatError::InvalidSdpField { field: "m" };
                    let port = word(lc, &mut v, 0);
                    media_port = lc.parse_uint_str(f.media_port, port, |_| invalid())?;
                    let profile = word(lc, &mut v, 1);
                    is_tcp = lc
                        .try_map_str(f.transport, profile, |token| {
                            if token.is_empty() {
                                return Err(invalid());
                            }
                            Ok(token)
                        })?
                        .eq_ignore_ascii_case("TCP/RTP/AVP");
                    let payload = word(lc, &mut v, 2);
                    if !payload.is_empty() {
                        payload_type = lc.parse_uint_str(f.payload_type, payload, |_| invalid())?;
                    }
                    let mut index = 1u32;
                    while !v.is_empty() {
                        let extra = word(lc, &mut v, index.saturating_add(2));
                        if !extra.is_empty() {
                            lc.record_str_indexed(SDPMediaLine::F.format, index, extra);
                            index = index.saturating_add(1);
                        }
                    }
                } else if matches!(line, "a=sendonly" | "a=recvonly") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    is_sendonly = lc.record_str(f.is_sendonly, &line[2..]) == "sendonly";
                } else if let Some(setup) = line.strip_prefix("a=setup:") {
                    lc.record_str(f.line_prefix, &line[..8]);
                    tcp_active = lc
                        .record_str(f.tcp_setup, setup)
                        .trim()
                        .eq_ignore_ascii_case("active");
                } else if let Some(raw) = line.strip_prefix("y=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    let body = raw.trim_start();
                    if raw.len() != body.len() {
                        lc.record_str_indexed(f.padding, 0, &raw[..raw.len() - body.len()]);
                    }
                    let y = body.trim_end();
                    lc.try_map_str(f.ssrc, y, |token| parse_ssrc(token).map(|_| token))?;
                    ssrc = Some(y.to_owned());
                    if body.len() != y.len() {
                        lc.record_str_indexed(f.padding, 1, &body[y.len()..]);
                    }
                } else if let Some(fd) = line.strip_prefix("f=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    format_desc = Some(lc.record_str(f.format_desc, fd).to_owned());
                } else if let Some(version) = line.strip_prefix("v=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    lc.record_str(Sdp::F.version, version);
                } else if let Some(mut v) = line.strip_prefix("t=") {
                    lc.record_str(f.line_prefix, &line[..2]);
                    let t = &Sdp::F;
                    standard_fields(lc, &mut v, 0, &[t.start_time, t.stop_time]);
                    if !v.is_empty() {
                        lc.record_str(f.line_value, v);
                    }
                } else {
                    let value = if let Some((name, value)) = line.split_once('=') {
                        lc.record_str(f.line_prefix, &line[..name.len() + 1]);
                        value
                    } else {
                        line
                    };
                    if !value.is_empty() {
                        lc.try_map_redacted_str(f.line_value, value, |_| {
                            Ok::<_, SipFormatError>(())
                        })?;
                    }
                }
                Ok::<_, SipFormatError>(())
            })?;
            idx = idx.saturating_add(1);
        }
        let connection_ip = connection_ip.ok_or(SipFormatError::InvalidSdpField { field: "c" })?;
        let transport = match (is_tcp, tcp_active) {
            (false, _) => GbMediaTransport::Udp,
            (true, true) => GbMediaTransport::TcpActive,
            (true, false) => GbMediaTransport::TcpPassive,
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

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, FieldRole, NodeStatus, SyntaxValue};

    use super::*;

    #[test]
    fn live_sdp_keeps_stored_fields_and_repeated_tokens_in_their_original_lines() {
        let input = concat!(
            "v=0\r\n",
            "o=123 123 123 IN IP4 127.0.0.1\r\n",
            "s=直播\r\n",
            "c=IN  IP4  127.0.0.1\r\n",
            "t=0 0\r\n",
            "m=video 96  TCP/RTP/AVP   96 97\r\n",
            "a=setup:active\r\n",
            "a=sendonly\r\n",
            "y= 0100000001 \r\n",
            "f=v/2/5/25/1/4000a/1/8/1\r\n",
            "a=x-private:WITHHELD\r\n",
        );
        let report = Gb28181Sdp::inspect_text(input);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, Gb28181Sdp::parse(input).unwrap());
        assert_eq!(parsed.transport, GbMediaTransport::TcpActive);
        assert!(parsed.is_sendonly);
        assert_eq!(parsed.ssrc_u32().unwrap(), Some(100_000_001));
        assert_eq!(parsed.media_port, 96);
        assert_eq!(parsed.payload_type, 96);
        for (path, expected) in [
            ("line[1].owner_id", "123"),
            ("line[2].session_name", "直播"),
            ("line[3].connection_ip", "127.0.0.1"),
            ("line[5].media_port", "96"),
            ("line[5].transport", "TCP/RTP/AVP"),
            ("line[5].payload_type", "96"),
            ("line[7].is_sendonly", "sendonly"),
            ("line[8].ssrc_y", "0100000001"),
            ("line[9].media_f", "v/2/5/25/1/4000a/1/8/1"),
        ] {
            let node = report
                .tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("{path}"));
            assert_eq!(node.role(), FieldRole::Stored);
            assert_eq!(&input[node.span.byte_range()], expected);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        let payload = report.tree.find_by_path("line[5].payload_type").unwrap();
        assert_eq!(payload.value, SyntaxValue::UInt(96));
        assert_eq!(
            payload.span.byte_range().start,
            input.rfind("96 97").unwrap()
        );
        for index in 0..input.lines().count() {
            let line = report.tree.find_by_path(&format!("line[{index}]")).unwrap();
            let mut end = line.span.start;
            for node in report
                .tree
                .nodes
                .iter()
                .filter(|n| n.parent == Some(line.id))
            {
                assert_eq!(node.span.start, end, "line {index}, {}", node.name());
                end = node.span.end;
            }
            assert_eq!(end, line.span.end);
        }
        assert!(!format!("{:?}", report.tree).contains("WITHHELD"));
        assert_eq!(
            Gb28181Sdp::parse(&parsed.try_to_wire_string().unwrap()).unwrap(),
            parsed
        );
    }

    #[test]
    fn malformed_live_sdp_numbers_fail_on_the_exact_field_in_both_paths() {
        for (line, field, token) in [
            ("m=video 65536 RTP/AVP 96", "media_port", "65536"),
            ("m=video 9000 RTP/AVP 256", "payload_type", "256"),
            ("y=4294967296", "ssrc_y", "4294967296"),
            ("y= 012x456789 ", "ssrc_y", "012x456789"),
        ] {
            let input = format!("c=IN IP4 127.0.0.1\r\n{line}\r\n");
            let report = Gb28181Sdp::inspect_text(&input);
            assert!(Gb28181Sdp::parse(&input).is_err());
            assert!(report.parsed.is_err());
            let node = report
                .tree
                .find_by_path(&format!("line[1].{field}"))
                .unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(&input[node.span.byte_range()], token);
            assert!(report.tree.find_by_path("line[0].connection_ip").is_some());
        }
        let invalid = Gb28181Sdp::new_live(
            "a",
            "127.0.0.1".parse().unwrap(),
            9000,
            GbMediaTransport::Udp,
            "4294967296",
            false,
        );
        assert!(invalid.try_to_wire_string().is_err());
    }
}
