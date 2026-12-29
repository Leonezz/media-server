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
    rfc8445::{Candidate, IceOptions, IcePacing},
    rfc8830::Msid,
    rfc8843::Group,
    rfc8851::Rid,
    rfc8853::Simulcast,
};

/// SDP `a=sctp-port` attribute specifying the SCTP port number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sdp_sctp_port", spec = media_standards::RFC8841, syntax = "5")]
#[wire_transient(value, domain = Identifier, doc = "Non-zero decimal SCTP port number.")]
#[wire_transient(
    padding,
    local,
    doc = "Leading or trailing ASCII whitespace around the attribute value."
)]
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
        cursor.with_trimmed_str(Self::F.padding, |c, raw| {
            c.try_map_checked_uint_str(
                Self::F.value,
                raw,
                |s| {
                    s.parse::<u16>()
                        .map_err(|e| SDPError::integer("sctp-port", e))
                },
                |port| match port {
                    0 => Err(SDPError::SyntaxError("sctp-port must be non-zero")),
                    _ => Ok(port),
                },
            )
            .map(Self)
        })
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

/// SDP `a=max-message-size` attribute specifying maximum SCTP message size in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sdp_max_message_size", spec = media_standards::RFC8841, syntax = "6")]
#[wire_transient(
    value,
    domain = Numeric,
    doc = "Maximum SCTP message size in bytes, with zero indicating no declared limit."
)]
#[wire_transient(
    padding,
    local,
    doc = "Leading or trailing ASCII whitespace around the attribute value."
)]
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
        cursor.with_trimmed_str(Self::F.padding, |c, raw| {
            // RFC 8841 §6 allows max-message-size:0 meaning unlimited (bounded locally by receiver).
            let size = c.parse_uint_str::<u64, _, _>(Self::F.value, raw, |e| {
                SDPError::integer("max-message-size", e)
            })?;
            Ok(Self(size))
        })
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
            "ice-options" => expand::<IceOptions>(c, value),
            "ice-pacing" => expand::<IcePacing>(c, value),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_sdp_and_fragments_share_the_ice_attribute_readers() {
        use sdp_formats::session::{SDPAttrManager, Sdp};
        use wire_codec::TextInspectWith;

        let raw = concat!(
            "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n",
            "a=ice-options:trickle ice2\r\na=ice-pacing:123\r\n",
            "m=audio 9 RTP/AVP 0\r\nc=IN IP4 0.0.0.0\r\n",
        );
        let report = Sdp::inspect_text_with(raw, &WebRtcSdpInspector);
        let plain = Sdp::parse(raw).unwrap();
        let inspected = report.parsed.unwrap();
        for sdp in [plain, inspected] {
            assert_eq!(sdp.get_extension_attr::<IcePacing>().unwrap().millis(), 123);
            assert!(
                sdp.get_extension_attr::<IceOptions>()
                    .unwrap()
                    .has_trickle()
            );
        }
        for (field, token) in [("millis", "123"), ("option", "ice2")] {
            let offset = raw.find(token).unwrap();
            assert!(report.tree.nodes.iter().any(|node| {
                node.name() == field && node.span.byte_range() == (offset..offset + token.len())
            }));
        }
    }

    #[test]
    fn rfc8841_sctp_port_and_max_message_size_accept_zero_max_and_preserve_trim_spans() {
        let port_rep = SctpPort::inspect_text(" 5000 ");
        assert_eq!(port_rep.parsed.unwrap().0, 5000);
        let port_zero = SctpPort::inspect_text(" 0 ");
        assert_eq!(
            port_zero.parsed.unwrap_err().to_string(),
            SctpPort::parse_text(" 0 ").unwrap_err().to_string()
        );
        let node = port_zero.tree.find_by_path("value").unwrap();
        assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(node.value, wire_codec::SyntaxValue::UInt(0));
        assert_eq!(node.span.byte_range(), 1..2);
        assert_eq!(port_zero.tree.diagnostics[0].node_id, node.id);
        assert!(SctpPort::parse_text("abc").is_err());

        // RFC 8841 §6 allows 0 (unlimited, bounded locally by receiver).
        let max_zero = MaxMessageSize::inspect_text(" 0 ");
        assert_eq!(max_zero.parsed.unwrap().0, 0);
        assert_eq!(
            max_zero
                .tree
                .find_by_path("value")
                .unwrap()
                .span
                .byte_range(),
            1..2
        );
        assert!(MaxMessageSize::parse_text("abc").is_err());
    }
}
