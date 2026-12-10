//! RFC 4585: RTCP Feedback Attribute (`a=rtcp-fb:<pt> <val>`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcpFb {
    /// Payload type string (numeric PT like `"96"` or wildcard `"*"`).
    pub payload_type: String,
    pub fb_type: String,
    pub param: Option<String>,
}

impl RtcpFb {
    pub fn nack(pt: u8) -> Self {
        Self {
            payload_type: pt.to_string(),
            fb_type: "nack".to_owned(),
            param: None,
        }
    }

    pub fn nack_pli(pt: u8) -> Self {
        Self {
            payload_type: pt.to_string(),
            fb_type: "nack".to_owned(),
            param: Some("pli".to_owned()),
        }
    }

    pub fn ccm_fir(pt: u8) -> Self {
        Self {
            payload_type: pt.to_string(),
            fb_type: "ccm".to_owned(),
            param: Some("fir".to_owned()),
        }
    }

    pub fn goog_remb(pt: u8) -> Self {
        Self {
            payload_type: pt.to_string(),
            fb_type: "goog-remb".to_owned(),
            param: None,
        }
    }

    pub fn transport_cc(pt: u8) -> Self {
        Self {
            payload_type: pt.to_string(),
            fb_type: "transport-cc".to_owned(),
            param: None,
        }
    }
}

impl SdpAttributeExtension for RtcpFb {
    fn attr_name() -> &'static str {
        "rtcp-fb"
    }

    fn value(&self) -> Option<String> {
        match &self.param {
            Some(p) => Some(format!("{} {} {}", self.payload_type, self.fb_type, p)),
            None => Some(format!("{} {}", self.payload_type, self.fb_type)),
        }
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for rtcp-fb".to_owned())
                })?;
                raw.parse().map_err(SDPError::InvalidAttributeExtension)
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(wire_codec::WireSchema)]
#[wire(name = "sdp_rtcp_fb")]
#[wire_transient(payload_type)]
#[wire_transient(fb_type)]
#[wire_transient(param)]
struct RtcpFbSchema;

impl wire_codec::TextInspect for RtcpFb {
    type Error = String;
    const SCHEMA: &'static wire_codec::StructSchema = &RtcpFbSchema::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtcpFbSchema::F;
        let s = cursor.remaining_str();
        let mut parts = s.split_whitespace();
        let pt_tok = parts
            .next()
            .ok_or_else(|| format!("missing pt in rtcp-fb: {}", s))?;
        let payload_type =
            cursor.try_map_str(f.payload_type, pt_tok, |v| Ok::<_, String>(v.to_owned()))?;
        let fb_tok = parts
            .next()
            .ok_or_else(|| format!("missing fb_type in rtcp-fb: {}", s))?;
        let fb_type = cursor.try_map_str(f.fb_type, fb_tok, |v| Ok::<_, String>(v.to_owned()))?;
        let rest: Vec<&str> = parts.collect();
        let param = if rest.is_empty() {
            None
        } else {
            let first = rest[0];
            let last = rest[rest.len() - 1];
            let start = first.as_ptr() as usize - s.as_ptr() as usize;
            let end = last.as_ptr() as usize + last.len() - s.as_ptr() as usize;
            let _ = cursor.record_str(f.param, &s[start..end]);
            Some(rest.join(" "))
        };
        Ok(Self {
            payload_type,
            fb_type,
            param,
        })
    }
}

impl FromStr for RtcpFb {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for RtcpFb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}
