//! RFC 4585: RTCP Feedback Attribute (`a=rtcp-fb:<pt> <val>`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

wire_codec::value_table! {
    FeedbackPayload, "sdp.rtcp_fb.payload_type", media_standards::RFC4585, "4.2",
    [
        (Text("*"), Assigned, "All payload types", "Feedback applies to every payload type in the media description."),
    ]
}

wire_codec::value_table! {
    FeedbackType, "sdp.rtcp_fb.type", media_standards::IANA_SDP_PARAMETERS, None,
    [
        (Text("3gpp-delay-budget"), Assigned, "3gpp-delay-budget", "Available or requested delay budget."),
        (Text("3gpp-roi-arbitrary"), Assigned, "3gpp-roi-arbitrary", "Region of interest selected by the endpoint."),
        (Text("3gpp-roi-predefined"), Assigned, "3gpp-roi-predefined", "Region of interest chosen from predefined regions."),
        (Text("3gpp-viewport"), Assigned, "3gpp-viewport", "Viewport feedback for panoramic video."),
        (Text("ack"), Assigned, "ack", "Positive acknowledgement."),
        (Text("app"), Assigned, "app", "Application-defined feedback."),
        (Text("ccm"), Assigned, "ccm", "Codec control command or indication."),
        (Text("goog-remb"), Assigned, "goog-remb", "WebRTC extension reporting the receiver's bitrate estimate."),
        (Text("nack"), Assigned, "nack", "Negative acknowledgement."),
        (Text("transport-cc"), Assigned, "transport-cc", "WebRTC extension reporting transport-wide packet reception."),
        (Text("trr-int"), Assigned, "trr-int", "Minimum receiver report interval."),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_rtcp_fb", spec = media_standards::RFC4585, syntax = "4.2")]
pub struct RtcpFb {
    /// A decimal payload type uses the media section's negotiated mapping, while "*" matches every payload type.
    #[wire(domain = Negotiated, values = FeedbackPayload)]
    pub payload_type: String,
    /// RTCP feedback type token (such as nack, ack, ccm, or transport-cc) enabled for the bound payload type.
    #[wire(values = FeedbackType, reference(spec = media_standards::TWCC_01, role = informative), reference(spec = media_standards::REMB_03, role = informative))]
    pub fb_type: String,
    /// Optional feedback subtype and trailing parameters qualifying fb_type (such as pli under nack or fir under ccm).
    #[wire(domain = Contextual)]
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
