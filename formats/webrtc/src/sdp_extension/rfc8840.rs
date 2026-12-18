//! RFC 8840 / RFC 9725 §4.2 `application/trickle-ice-sdpfrag` parser and serializer.

use std::{fmt, str::FromStr};

use iana_formats::media_types::MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;

use sdp_formats::errors::SDPError;

use crate::sdp_extension::rfc8445::Candidate;

/// IANA MIME type for Trickle ICE SDP fragments (`application/trickle-ice-sdpfrag`, RFC 8840 §9).
pub const TRICKLE_ICE_SDPFRAG_MIME: &str = MIME_APPLICATION_TRICKLE_ICE_SDPFRAG;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct TrickleIceSdpFrag {
    pub ice_ufrag: Option<String>,
    pub ice_pwd: Option<String>,
    pub mid: Option<String>,
    pub candidates: Vec<Candidate>,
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

impl TrickleIceSdpFrag {
    pub fn parse(input: &str) -> Result<Self, SDPError> {
        let mut frag = Self::default();
        for raw_line in input.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with("m=") || line.starts_with("c=") {
                continue;
            }
            let Some(attr) = line.strip_prefix("a=") else {
                continue;
            };
            if attr == "end-of-candidates" {
                frag.end_of_candidates = true;
            } else if let Some(val) = attr.strip_prefix("ice-ufrag:") {
                let v = val.trim();
                if v.is_empty() {
                    return Err(SDPError::MissingAttributeValue("ice-ufrag"));
                }
                if frag.ice_ufrag.is_none() {
                    frag.ice_ufrag = Some(v.to_owned());
                }
            } else if let Some(val) = attr.strip_prefix("ice-pwd:") {
                let v = val.trim();
                if v.is_empty() {
                    return Err(SDPError::MissingAttributeValue("ice-pwd"));
                }
                if frag.ice_pwd.is_none() {
                    frag.ice_pwd = Some(v.to_owned());
                }
            } else if let Some(val) = attr.strip_prefix("mid:") {
                if frag.mid.is_none() {
                    frag.mid = Some(val.trim().to_owned());
                }
            } else if let Some(val) = attr.strip_prefix("candidate:") {
                let cand: Candidate = val.parse()?;
                frag.candidates.push(cand);
            }
        }
        Ok(frag)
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
}
