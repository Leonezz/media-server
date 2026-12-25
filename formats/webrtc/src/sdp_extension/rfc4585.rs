//! RFC 4585: RTCP Feedback Attribute (`a=rtcp-fb:<pt> <val>`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_rtcp_fb", spec = media_standards::RFC4585, syntax = "4.2")]
pub struct RtcpFb {
    /// Payload type string (numeric PT like `"96"` or wildcard `"*"`).
    pub payload_type: String,
    /// RTCP feedback type token (such as nack, ack, ccm, or transport-cc) enabled for the bound payload type.
    pub fb_type: String,
    /// Optional feedback subtype and trailing parameters qualifying fb_type (such as pli under nack or fir under ccm).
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
        super::attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl wire_codec::TextInspect for RtcpFb {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = cursor.remaining_str();
        let mut parts = s.split_whitespace();
        let pt_tok =
            super::required_token(cursor, f.payload_type, parts.next(), "rtcp-fb.payload_type")?;
        let payload_type = cursor.record_str(f.payload_type, pt_tok).to_owned();
        let fb_tok = super::required_token(cursor, f.fb_type, parts.next(), "rtcp-fb.fb_type")?;
        let fb_type = cursor.record_str(f.fb_type, fb_tok).to_owned();
        let rest: Vec<&str> = parts.collect();
        let param = if rest.is_empty() {
            None
        } else {
            let first = rest[0];
            let last = rest[rest.len() - 1];
            let start = first.as_ptr() as usize - s.as_ptr() as usize;
            let end = last.as_ptr() as usize + last.len() - s.as_ptr() as usize;
            cursor.record_str(f.param, &s[start..end]);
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
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for RtcpFb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}
