//! RFC 8285: RTP Header Extension Mapping (`a=extmap:<value>[/<direction>] <URI>`).

use std::{fmt, str::FromStr};

use iana_formats::rtp_parameters::{
    RTP_HDREXT_SDES_MID, RTP_HDREXT_SDES_REPAIRED_RTP_STREAM_ID, RTP_HDREXT_SDES_RTP_STREAM_ID,
};
use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension, parse_uint},
    errors::SDPError,
};

/// RFC 8843 §15: Media Stream Identification (`mid`) RTP header extension URI.
pub const EXTMAP_URI_MID: &str = RTP_HDREXT_SDES_MID;
/// WebRTC `abs-send-time` 24-bit 6.18 NTP timestamp RTP header extension URI.
pub const EXTMAP_URI_ABS_SEND_TIME: &str =
    "http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time";
/// `draft-holmer-rmcat-transport-wide-cc-extensions-01` RTP header extension URI.
pub const EXTMAP_URI_TRANSPORT_WIDE_CC: &str =
    "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";
/// RFC 8852 §4.1: `RtpStreamId` (`rid`) SDES RTP header extension URI for primary Simulcast packets.
pub const EXTMAP_URI_RTP_STREAM_ID: &str = RTP_HDREXT_SDES_RTP_STREAM_ID;
/// RFC 8852 §4.2: `RepairedRtpStreamId` SDES RTP header extension URI for Simulcast RTX packets.
pub const EXTMAP_URI_REPAIRED_RTP_STREAM_ID: &str = RTP_HDREXT_SDES_REPAIRED_RTP_STREAM_ID;

#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_extmap", spec = media_standards::RFC8285, syntax = "5")]
pub struct ExtMap {
    /// Local numeric RTP header extension identifier bound to the extension URI in RTP packets.
    pub id: u16,
    /// Optional slash-delimited direction qualifier (sendonly, recvonly, sendrecv, or inactive) for this extension mapping.
    pub direction: Option<String>,
    /// Extension URI identifying the RTP header extension format bound to the numeric identifier.
    pub uri: String,
}

impl ExtMap {
    pub fn new(id: u16, uri: impl Into<String>) -> Self {
        Self {
            id,
            direction: None,
            uri: uri.into(),
        }
    }
}

impl SdpAttributeExtension for ExtMap {
    fn attr_name() -> &'static str {
        "extmap"
    }

    fn value(&self) -> Option<String> {
        match &self.direction {
            Some(dir) => Some(format!("{}/{} {}", self.id, dir, self.uri)),
            None => Some(format!("{} {}", self.id, self.uri)),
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

impl wire_codec::TextInspect for ExtMap {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = cursor.remaining_str();
        let mut parts = s.split_whitespace();
        let id_part = super::required_token(cursor, f.id, parts.next(), "extmap.id")?;
        let uri_tok = super::required_token(cursor, f.uri, parts.next(), "extmap.uri")?;
        let (id_str, dir_str) = match id_part.split_once('/') {
            Some((id, dir)) => (id, Some(dir)),
            None => (id_part, None),
        };
        let id = parse_uint(cursor, f.id, id_str, "extmap.id")?;
        let direction = dir_str.map(|dir| cursor.record_str(f.direction, dir).to_owned());
        let uri = cursor.record_str(f.uri, uri_tok).to_owned();
        Ok(Self { id, direction, uri })
    }
}

impl FromStr for ExtMap {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for ExtMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}
