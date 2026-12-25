//! RFC 8841 (`a=sctp-port`, `a=max-message-size`) and [`WebRtcSdpInspector`].

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{
        SDPAttribute, SDPTrivialAttribute,
        extension::{SdpAttributeExtension, SdpExtensionInspector},
    },
    errors::SDPError,
};
use wire_codec::{InspectTextReader, StructSchema, TextCursor, TextInspect, WireSchema};

use super::{
    rfc4585::RtcpFb,
    rfc5576::{Ssrc, SsrcGroup},
    rfc8122::Fingerprint,
    rfc8285::ExtMap,
    rfc8445::Candidate,
    rfc8830::Msid,
    rfc8843::Group,
    rfc8851::Rid,
    rfc8853::Simulcast,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sdp_sctp_port")]
#[wire_transient(value)]
pub struct SctpPort(pub u16);

impl SdpAttributeExtension for SctpPort {
    fn attr_name() -> &'static str {
        "sctp-port"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.to_string())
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

impl TextInspect for SctpPort {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let port = cursor.try_map_str(Self::F.value, raw, |s| {
            let p: u16 = s.parse().map_err(|e| SDPError::integer("sctp-port", e))?;
            if p == 0 {
                return Err(SDPError::SyntaxError("sctp-port must be non-zero"));
            }
            Ok(p)
        })?;
        Ok(Self(port))
    }
}

impl FromStr for SctpPort {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for SctpPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a=sctp-port:{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sdp_max_message_size")]
#[wire_transient(value)]
pub struct MaxMessageSize(pub u64);

impl SdpAttributeExtension for MaxMessageSize {
    fn attr_name() -> &'static str {
        "max-message-size"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.to_string())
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

impl TextInspect for MaxMessageSize {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let raw = cursor.remaining_str().trim();
        let size = cursor.try_map_str(Self::F.value, raw, |s| {
            let n: u64 = s
                .parse()
                .map_err(|e| SDPError::integer("max-message-size", e))?;
            if n == 0 {
                return Err(SDPError::SyntaxError("max-message-size must be non-zero"));
            }
            Ok(n)
        })?;
        Ok(Self(size))
    }
}

impl FromStr for MaxMessageSize {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for MaxMessageSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a=max-message-size:{}", self.0)
    }
}

/// Decoupled `SdpExtensionInspector` expanding WebRTC SDP extension attributes.
#[derive(Debug, Default, Clone, Copy)]
pub struct WebRtcSdpInspector;

impl SdpExtensionInspector for WebRtcSdpInspector {
    fn inspect_extension_attr<'a>(
        &self,
        name: &'a str,
        value: Option<&'a str>,
        c: &mut InspectTextReader<'a>,
    ) {
        let Some(value) = value else {
            return;
        };
        fn expand<'a, T: TextInspect>(c: &mut InspectTextReader<'a>, value: &'a str) {
            let _ = c.scope_str(T::SCHEMA.root, value, T::decode_text);
        }
        match name {
            "sctp-port" => expand::<SctpPort>(c, value),
            "max-message-size" => expand::<MaxMessageSize>(c, value),
            "group" => expand::<Group>(c, value),
            "fingerprint" => expand::<Fingerprint>(c, value),
            "candidate" => expand::<Candidate>(c, value),
            "extmap" => expand::<ExtMap>(c, value),
            "msid" => expand::<Msid>(c, value),
            "rid" => expand::<Rid>(c, value),
            "simulcast" => expand::<Simulcast>(c, value),
            "rtcp-fb" => expand::<RtcpFb>(c, value),
            "ssrc" => expand::<Ssrc>(c, value),
            "ssrc-group" => expand::<SsrcGroup>(c, value),
            _ => {}
        }
    }
}
