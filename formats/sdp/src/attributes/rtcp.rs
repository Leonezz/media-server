//! RTCP multiplexing (RFC 5761, RFC 8858) and reduced-size RTCP (RFC 5506).

use std::fmt;

use crate::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
    session::SDPMediaDescription,
};
use iana_formats::rtp_parameters::is_rfc5761_mux_payload_type;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtcpMux;

impl RtcpMux {
    /// RFC 5761 §§4, 5.1.1: the media-level attribute and *all* payload
    /// types in this RTP session must allow multiplexing, including repair
    /// and telephone-event formats that the receiver might not select.
    pub fn offered_by(media: &SDPMediaDescription) -> bool {
        let mut attributes = media
            .attributes
            .iter()
            .filter(|attr| Self::match_attribute(attr));
        attributes
            .next()
            .is_some_and(|attr| Self::try_from_attr(attr).is_ok())
            && attributes.next().is_none()
            && !media.media_line.format.is_empty()
            && media
                .media_line
                .format
                .iter()
                .all(|format| format.parse::<u8>().is_ok_and(is_rfc5761_mux_payload_type))
    }
}

impl SdpAttributeExtension for RtcpMux {
    fn attr_name() -> &'static str {
        "rtcp-mux"
    }

    fn value(&self) -> Option<String> {
        None
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: None,
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() && t.value.is_none() => {
                Ok(Self)
            }
            _ => Err(SDPError::UnexpectedAttribute(Self::attr_name())),
        }
    }
}

impl fmt::Display for RtcpMux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.into_attr().fmt(f)
    }
}

/// RFC 8858 §3 media-level flag for exclusive RTP/RTCP multiplexing.
/// An offer must also associate the regular rtcp-mux flag (§4.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtcpMuxOnly;

impl SdpAttributeExtension for RtcpMuxOnly {
    fn attr_name() -> &'static str {
        "rtcp-mux-only"
    }

    fn value(&self) -> Option<String> {
        None
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: None,
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => match t.value {
                None => Ok(Self),
                Some(_) => Err(SDPError::InvalidAttributeExtension(Self::attr_name())),
            },
            _ => Err(SDPError::UnexpectedAttribute(Self::attr_name())),
        }
    }
}

impl fmt::Display for RtcpMuxOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.into_attr().fmt(f)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtcpRsize;

impl SdpAttributeExtension for RtcpRsize {
    fn attr_name() -> &'static str {
        "rtcp-rsize"
    }

    fn value(&self) -> Option<String> {
        None
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: None,
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() && t.value.is_none() => {
                Ok(Self)
            }
            _ => Err(SDPError::UnexpectedAttribute(Self::attr_name())),
        }
    }
}

impl fmt::Display for RtcpRsize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Sdp;

    #[test]
    fn rtcp_rsize_requires_a_property_attribute() {
        assert!(RtcpRsize::try_from_attr(&"rtcp-rsize".parse().unwrap()).is_ok());
        assert!(RtcpRsize::try_from_attr(&"rtcp-rsize:1".parse().unwrap()).is_err());
    }

    #[test]
    fn rtcp_mux_only_is_a_valueless_media_attribute() {
        let attr: SDPAttribute = "rtcp-mux-only".parse().unwrap();
        assert_eq!(RtcpMuxOnly::try_from_attr(&attr).unwrap(), RtcpMuxOnly);
        assert_eq!(RtcpMuxOnly.into_attr().to_string(), "rtcp-mux-only");
        assert_eq!(RtcpMuxOnly.value(), None);
        assert!(matches!(
            RtcpMuxOnly::try_from_attr(&"rtcp-mux-only:1".parse().unwrap()),
            Err(SDPError::InvalidAttributeExtension("rtcp-mux-only"))
        ));
        assert!(matches!(
            RtcpMuxOnly::try_from_attr(&RtcpMux.into_attr()),
            Err(SDPError::UnexpectedAttribute("rtcp-mux-only"))
        ));
    }

    #[test]
    fn mux_requires_one_valueless_attribute_and_nonconflicting_media_formats() {
        for (formats, attrs, allowed) in [
            ("0 63 96 127", "a=rtcp-mux\r\n", true),
            ("111", "", false),
            ("111", "a=rtcp-mux:0\r\n", false),
            ("111", "a=rtcp-mux\r\na=rtcp-mux\r\n", false),
            ("111 64", "a=rtcp-mux\r\n", false),
            ("95 111", "a=rtcp-mux\r\n", false),
        ] {
            let sdp = format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=mux\r\nt=0 0\r\na=rtcp-mux\r\nm=audio 0 RTP/AVP {formats}\r\n{attrs}"
            );
            let parsed: Sdp = sdp.parse().unwrap();
            assert_eq!(
                RtcpMux::offered_by(&parsed.media_description[0]),
                allowed,
                "{sdp}"
            );
        }
    }
}
