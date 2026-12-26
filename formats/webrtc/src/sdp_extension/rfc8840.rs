//! RFC 8840 / RFC 9725 §4.2 `application/trickle-ice-sdpfrag` parser and serializer.

use std::{fmt, str::FromStr};

use iana_formats::media_types::MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;
use sdp_formats::errors::SDPError;
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::sdp_extension::rfc8445::Candidate;

impl wire_codec::InspectLabel for Candidate {}

/// IANA MIME type for Trickle ICE SDP fragments (`application/trickle-ice-sdpfrag`, RFC 8840 §9).
pub const TRICKLE_ICE_SDPFRAG_MIME: &str = MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;

#[derive(Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "trickle_ice_sdpfrag", spec = media_standards::RFC8840, syntax = "9.2")]
#[wire_scope(
    line,
    doc = "Single non-empty line within the trickle ICE SDP fragment."
)]
#[wire_transient(
    whitespace,
    doc = "Leading or trailing linear whitespace surrounding a line or attribute value."
)]
#[wire_transient(
    media_line,
    doc = "Media description line identifying the media section for subsequent candidate attributes."
)]
#[wire_transient(
    connection_line,
    doc = "Connection data line included in an SDP fragment media section."
)]
#[wire_transient(
    attr_prefix,
    doc = "Attribute line prefix introducing an SDP attribute."
)]
#[wire_transient(attr_name, doc = "Name token of a colon-delimited SDP attribute.")]
#[wire_transient(
    attr_sep,
    doc = "Colon delimiter separating an attribute name from its value."
)]
#[wire_scope(
    candidate,
    doc = "Incremental ICE candidate attribute value carried in the fragment."
)]
#[wire_transient(
    end_of_candidates,
    doc = "Attribute signaling that ICE candidate gathering has completed."
)]
#[wire_transient(
    unknown_attr,
    doc = "Unrecognized attribute or fragment line preserved verbatim."
)]
pub struct TrickleIceSdpFrag {
    /// ICE user fragment identifying the candidate generation for this media section.
    pub ice_ufrag: Option<String>,
    /// ICE password paired with the user fragment for STUN message authentication.
    pub ice_pwd: Option<String>,
    /// Media identification token associating fragment candidates with an offer or answer media section.
    pub mid: Option<String>,
    #[wire(skip)]
    pub candidates: Vec<Candidate>,
    #[wire(skip)]
    pub end_of_candidates: bool,
}

impl fmt::Debug for TrickleIceSdpFrag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrickleIceSdpFrag")
            .field("candidate_count", &self.candidates.len())
            .field("end_of_candidates", &self.end_of_candidates)
            .finish_non_exhaustive()
    }
}

impl TextInspect for TrickleIceSdpFrag {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let mut frag = Self::default();
        let mut line_idx = 0u32;
        let mut media_idx = 0u32;
        let mut conn_idx = 0u32;
        let mut ufrag_idx = 0u32;
        let mut pwd_idx = 0u32;
        let mut mid_idx = 0u32;
        let mut cand_idx = 0u32;
        let mut eoc_idx = 0u32;
        let mut unknown_idx = 0u32;

        while let Some(raw_line) = c.next_line() {
            let trimmed_start = raw_line.trim_start();
            let lead_len = raw_line.len() - trimmed_start.len();
            let line = trimmed_start.trim_end();
            let trail_start = lead_len + line.len();
            if line.is_empty() {
                if !raw_line.is_empty() {
                    c.record_str_indexed(f.whitespace, line_idx, raw_line);
                    line_idx = line_idx.saturating_add(1);
                }
                continue;
            }

            c.scope_str_indexed(f.line, line_idx, raw_line, |lc| {
                if lead_len > 0 {
                    lc.record_str(f.whitespace, &raw_line[..lead_len]);
                }
                if line.starts_with("m=") {
                    lc.record_str_indexed(f.media_line, media_idx, line);
                    media_idx = media_idx.saturating_add(1);
                } else if line.starts_with("c=") {
                    lc.record_str_indexed(f.connection_line, conn_idx, line);
                    conn_idx = conn_idx.saturating_add(1);
                } else if let Some(attr) = line.strip_prefix("a=") {
                    lc.record_str(f.attr_prefix, &line[..2]);
                    if attr == "end-of-candidates" {
                        lc.record_str_indexed(f.end_of_candidates, eoc_idx, attr);
                        eoc_idx = eoc_idx.saturating_add(1);
                        frag.end_of_candidates = true;
                    } else if let Some(colon) = attr.find(':') {
                        let name = &attr[..colon];
                        let sep = &attr[colon..colon + 1];
                        let val = &attr[colon + 1..];
                        lc.record_str(f.attr_name, name);
                        lc.record_str(f.attr_sep, sep);
                        match name {
                            "ice-ufrag" => {
                                let v_start = val.len() - val.trim_start().len();
                                let v = val[v_start..].trim_end();
                                let v_end = v_start + v.len();
                                if v_start > 0 {
                                    lc.record_str(f.whitespace, &val[..v_start]);
                                }
                                let ufrag =
                                    lc.try_map_str_indexed(f.ice_ufrag, ufrag_idx, v, |s| {
                                        if s.is_empty() {
                                            Err(SDPError::MissingAttributeValue("ice-ufrag"))
                                        } else {
                                            Ok(s.to_owned())
                                        }
                                    })?;
                                if v_end < val.len() {
                                    lc.record_str(f.whitespace, &val[v_end..]);
                                }
                                ufrag_idx = ufrag_idx.saturating_add(1);
                                if frag.ice_ufrag.is_none() {
                                    frag.ice_ufrag = Some(ufrag);
                                }
                            }
                            "ice-pwd" => {
                                let v_start = val.len() - val.trim_start().len();
                                let v = val[v_start..].trim_end();
                                let v_end = v_start + v.len();
                                if v_start > 0 {
                                    lc.record_str(f.whitespace, &val[..v_start]);
                                }
                                let pwd = lc.try_map_str_indexed(f.ice_pwd, pwd_idx, v, |s| {
                                    if s.is_empty() {
                                        Err(SDPError::MissingAttributeValue("ice-pwd"))
                                    } else {
                                        Ok(s.to_owned())
                                    }
                                })?;
                                if v_end < val.len() {
                                    lc.record_str(f.whitespace, &val[v_end..]);
                                }
                                pwd_idx = pwd_idx.saturating_add(1);
                                if frag.ice_pwd.is_none() {
                                    frag.ice_pwd = Some(pwd);
                                }
                            }
                            "mid" => {
                                let v_start = val.len() - val.trim_start().len();
                                let v = val[v_start..].trim_end();
                                let v_end = v_start + v.len();
                                if v_start > 0 {
                                    lc.record_str(f.whitespace, &val[..v_start]);
                                }
                                lc.record_str_indexed(f.mid, mid_idx, v);
                                if v_end < val.len() {
                                    lc.record_str(f.whitespace, &val[v_end..]);
                                }
                                mid_idx = mid_idx.saturating_add(1);
                                if frag.mid.is_none() {
                                    frag.mid = Some(v.to_owned());
                                }
                            }
                            "candidate" => {
                                let cand = lc.scope_str_indexed(
                                    f.candidate,
                                    cand_idx,
                                    val,
                                    Candidate::decode_text,
                                )?;
                                cand_idx = cand_idx.saturating_add(1);
                                frag.candidates.push(cand);
                            }
                            _ => {
                                lc.record_str_indexed(f.unknown_attr, unknown_idx, val);
                                unknown_idx = unknown_idx.saturating_add(1);
                            }
                        }
                    } else {
                        lc.record_str_indexed(f.unknown_attr, unknown_idx, attr);
                        unknown_idx = unknown_idx.saturating_add(1);
                    }
                } else {
                    lc.record_str_indexed(f.unknown_attr, unknown_idx, line);
                    unknown_idx = unknown_idx.saturating_add(1);
                }
                if trail_start < raw_line.len() {
                    lc.record_str(f.whitespace, &raw_line[trail_start..]);
                }
                Ok::<_, SDPError>(())
            })?;
            line_idx = line_idx.saturating_add(1);
        }
        Ok(frag)
    }
}

impl TrickleIceSdpFrag {
    pub fn parse(input: &str) -> Result<Self, SDPError> {
        Self::parse_text(input)
    }

    pub fn to_sdpfrag_string(&self) -> String {
        let mut out = String::new();
        if let Some(ref ufrag) = self.ice_ufrag {
            out.push_str(&format!("a=ice-ufrag:{}\r\n", ufrag));
        }
        if let Some(ref pwd) = self.ice_pwd {
            out.push_str(&format!("a=ice-pwd:{}\r\n", pwd));
        }
        let mid = self.mid.as_deref().unwrap_or("0");
        out.push_str(&format!("m=audio 9 RTP/AVP 0\r\na=mid:{}\r\n", mid));
        for cand in &self.candidates {
            if let Some(val) =
                sdp_formats::attributes::extension::SdpAttributeExtension::value(cand)
            {
                out.push_str(&format!("a=candidate:{}\r\n", val));
            }
        }
        if self.end_of_candidates {
            out.push_str("a=end-of-candidates\r\n");
        }
        out
    }
}

impl FromStr for TrickleIceSdpFrag {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for TrickleIceSdpFrag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sdpfrag_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};
    use wire_codec::{BitHit, NodeStatus};

    #[test]
    fn test_trickle_sdpfrag_parse_and_roundtrip() {
        let raw = "\
a=ice-ufrag:newUfrag\r\n\
a=ice-pwd:newPassword12345678901234\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
a=mid:0\r\n\
a=candidate:1 1 udp 2130706431 192.168.1.50 51234 typ host\r\n\
a=end-of-candidates\r\n";

        let parsed = TrickleIceSdpFrag::parse(raw).unwrap();
        assert_eq!(parsed.ice_ufrag.as_deref(), Some("newUfrag"));
        assert_eq!(parsed.ice_pwd.as_deref(), Some("newPassword12345678901234"));
        assert_eq!(parsed.mid.as_deref(), Some("0"));
        assert_eq!(parsed.candidates.len(), 1);
        assert!(parsed.end_of_candidates);
        let debug = format!("{parsed:?}");
        assert!(
            !debug.contains("newPassword")
                && !debug.contains("newUfrag")
                && !debug.contains("192.168.")
        );

        let built = TrickleIceSdpFrag {
            ice_ufrag: Some("srvUfrag".into()),
            ice_pwd: Some("srvPwd123456789012345678".into()),
            mid: Some("0".into()),
            candidates: vec![Candidate::udp_host_indexed(
                0,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                8000,
            )],
            end_of_candidates: true,
        };
        let encoded = built.to_sdpfrag_string();
        let reparsed = TrickleIceSdpFrag::parse(&encoded).unwrap();
        assert_eq!(reparsed.ice_ufrag.as_deref(), Some("srvUfrag"));
        assert_eq!(reparsed.candidates.len(), 1);
        assert!(reparsed.end_of_candidates);
    }

    #[test]
    fn trickle_sdpfrag_inspect_delegates_candidate_with_zero_holes_and_diagnostics() {
        let raw = concat!(
            "a=ice-ufrag:u1\r\n",
            "a=ice-pwd:pwd123456789012345678901\r\n",
            "a=mid:0\r\n",
            "a=candidate:1 1 udp 2130706431 192.0.2.10 51234 typ host\r\n",
            "a=candidate:2 1 udp 2130706430 192.0.2.11 51235 typ host\r\n",
            "a=end-of-candidates\r\n",
        );
        let report = TrickleIceSdpFrag::inspect_text(raw);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.candidates.len(), 2);

        // Zero byte holes inside every line scope (prefix, attr_name, attr_sep, value).
        for line_idx in 0..6 {
            let line_node = report
                .tree
                .find_by_path(&format!("line[{line_idx}]"))
                .expect("line scope");
            let children: Vec<_> = report
                .tree
                .nodes
                .iter()
                .filter(|n| n.parent == Some(line_node.id))
                .collect();
            let mut cursor = line_node.span.byte_range().start;
            for child in children {
                assert_eq!(
                    child.span.byte_range().start,
                    cursor,
                    "hole in line[{line_idx}] before {}",
                    child.name()
                );
                cursor = child.span.byte_range().end;
            }
            assert_eq!(cursor, line_node.span.byte_range().end);
        }

        // Candidate delegated via Candidate::decode_text with indexed scopes and exact bit lookup.
        let port = report
            .tree
            .find_by_path("line[3].candidate[0].port")
            .expect("candidate port");
        assert_eq!(&raw[port.span.byte_range()], "51234");
        assert_eq!(
            report.tree.node_at_bit(port.span.start),
            BitHit::Node(port.id)
        );
        let addr1 = report
            .tree
            .find_by_path("line[4].candidate[1].connection_address")
            .expect("second candidate addr");
        assert_eq!(&raw[addr1.span.byte_range()], "192.0.2.11");

        // Invalid candidate port & empty ice-ufrag pin diagnostics to the exact node.
        let bad_cand = "a=candidate:1 1 udp 2130706431 192.0.2.10 BADPORT typ host\r\n";
        let bad_report = TrickleIceSdpFrag::inspect_text(bad_cand);
        assert!(bad_report.parsed.is_err());
        let bad_port = bad_report
            .tree
            .find_by_path("line[0].candidate[0].port")
            .expect("invalid candidate port node");
        assert_eq!(bad_port.status, NodeStatus::Invalid);
        assert_eq!(&bad_cand[bad_port.span.byte_range()], "BADPORT");

        let empty_ufrag = "a=ice-ufrag:\r\n";
        let empty_report = TrickleIceSdpFrag::inspect_text(empty_ufrag);
        assert!(matches!(
            empty_report.parsed,
            Err(SDPError::MissingAttributeValue("ice-ufrag"))
        ));
        let ufrag_node = empty_report
            .tree
            .find_by_path("line[0].ice_ufrag[0]")
            .expect("empty ufrag node");
        assert_eq!(ufrag_node.status, NodeStatus::Invalid);
    }
}
