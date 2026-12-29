//! RFC 8853: Using Simulcast in SDP and RTP Sessions (`a=simulcast:...`).
//!
//! ABNF (RFC 8853 §5.1):
//! ```text
//! sc-value    = ( sc-send [SP sc-recv] ) / ( sc-recv [SP sc-send] )
//! sc-send     = "send" SP sc-str-list
//! sc-recv     = "recv" SP sc-str-list
//! sc-str-list = sc-alt-list *( ";" sc-alt-list )
//! sc-alt-list = sc-id *( "," sc-id )
//! sc-id       = ["~"] rid-id
//! ```

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

use super::rfc8851::{RidDirection, is_valid_rid_id};

/// Single Simulcast alternative (`rid-id`, optionally prefixed by `~` indicating initially paused).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulcastAlternative {
    pub rid: String,
    pub paused: bool,
}

impl SimulcastAlternative {
    pub fn active(rid: impl Into<String>) -> Self {
        Self {
            rid: rid.into(),
            paused: false,
        }
    }

    pub fn paused(rid: impl Into<String>) -> Self {
        Self {
            rid: rid.into(),
            paused: true,
        }
    }
}

impl fmt::Display for SimulcastAlternative {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.paused {
            write!(f, "~{}", self.rid)
        } else {
            f.write_str(&self.rid)
        }
    }
}

/// One independent Simulcast stream slot (with `1..N` comma-separated format alternatives).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulcastStream {
    pub alternatives: Vec<SimulcastAlternative>,
}

impl SimulcastStream {
    pub fn single(rid: impl Into<String>, paused: bool) -> Self {
        Self {
            alternatives: vec![SimulcastAlternative {
                rid: rid.into(),
                paused,
            }],
        }
    }
}

impl fmt::Display for SimulcastStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.alternatives.iter().map(ToString::to_string).collect();
        f.write_str(&parts.join(","))
    }
}

/// RFC 8853 media-level `a=simulcast:` attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_simulcast", spec = media_standards::RFC8853, syntax = "5.1")]
#[wire_transient(
    direction,
    values = RidDirection,
    doc = "Direction keyword ('send' or 'recv', each at most once) selecting which simulcast stream list follows."
)]
#[wire_transient(
    list,
    domain = Text,
    doc = "Stream-list token expected after a direction keyword, recorded when missing before send/recv dispatch."
)]
pub struct Simulcast {
    /// Outgoing simulcast stream slots (semicolon-separated) of comma-separated RID alternatives, with optional "~" pause prefix.
    #[wire(domain = Structure)]
    pub send: Vec<SimulcastStream>,
    /// Incoming simulcast stream slots (semicolon-separated) of comma-separated RID alternatives, with optional "~" pause prefix.
    #[wire(domain = Structure)]
    pub recv: Vec<SimulcastStream>,
}

impl Simulcast {
    /// Flip `send` <-> `recv` per RFC 8853 §5.3.2 when generating an SDP Answer.
    pub fn flipped(&self) -> Self {
        Self {
            send: self.recv.clone(),
            recv: self.send.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.send.is_empty() && self.recv.is_empty()
    }

    /// Ordered primary `SimulcastAlternative` of each `send` stream slot.
    pub fn primary_send_layers(&self) -> Vec<&SimulcastAlternative> {
        self.send
            .iter()
            .filter_map(|s| s.alternatives.first())
            .collect()
    }

    /// Ordered primary `SimulcastAlternative` of each `recv` stream slot.
    pub fn primary_recv_layers(&self) -> Vec<&SimulcastAlternative> {
        self.recv
            .iter()
            .filter_map(|s| s.alternatives.first())
            .collect()
    }
}

fn parse_stream_list(raw: &str) -> Result<Vec<SimulcastStream>, SDPError> {
    // Gracefully strip legacy draft `rid=` prefix if present (`draft-ietf-mmusic-sdp-simulcast-04`).
    let cleaned = raw.strip_prefix("rid=").unwrap_or(raw);
    if cleaned.is_empty() {
        return Err(SDPError::MissingAttributeValue("simulcast.list"));
    }
    let mut streams = Vec::new();
    for slot in cleaned.split(';') {
        if slot.is_empty() {
            return Err(SDPError::InvalidAttributeExtension("simulcast.slot"));
        }
        let mut alternatives = Vec::new();
        for alt in slot.split(',') {
            let (paused, rid) = match alt.strip_prefix('~') {
                Some(r) => (true, r),
                None => (false, alt),
            };
            if !is_valid_rid_id(rid) {
                return Err(SDPError::InvalidAttributeExtension("simulcast.rid"));
            }
            alternatives.push(SimulcastAlternative {
                rid: rid.to_owned(),
                paused,
            });
        }
        streams.push(SimulcastStream { alternatives });
    }
    Ok(streams)
}

fn format_stream_list(streams: &[SimulcastStream]) -> String {
    let parts: Vec<String> = streams.iter().map(ToString::to_string).collect();
    parts.join(";")
}

impl SdpAttributeExtension for Simulcast {
    fn attr_name() -> &'static str {
        "simulcast"
    }

    fn value(&self) -> Option<String> {
        let mut sections = Vec::with_capacity(2);
        if !self.send.is_empty() {
            sections.push(format!("send {}", format_stream_list(&self.send)));
        }
        if !self.recv.is_empty() {
            sections.push(format!("recv {}", format_stream_list(&self.recv)));
        }
        Some(sections.join(" "))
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

impl wire_codec::TextInspect for Simulcast {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut tokens = cursor.remaining_str().split_whitespace();
        let mut send = Vec::new();
        let mut recv = Vec::new();

        while let Some(dir) = tokens.next() {
            let list_raw = super::required_token(cursor, f.list, tokens.next(), "simulcast.list")?;
            let direction = cursor.try_map_str(f.direction, dir, |token| {
                if token.eq_ignore_ascii_case("send") {
                    if !send.is_empty() {
                        return Err(SDPError::InvalidAttributeExtension(
                            "simulcast.duplicate_send",
                        ));
                    }
                    Ok(RidDirection::Send)
                } else if token.eq_ignore_ascii_case("recv") {
                    if !recv.is_empty() {
                        return Err(SDPError::InvalidAttributeExtension(
                            "simulcast.duplicate_recv",
                        ));
                    }
                    Ok(RidDirection::Recv)
                } else {
                    Err(SDPError::InvalidAttributeExtension("simulcast.direction"))
                }
            })?;
            let (field, streams) = match direction {
                RidDirection::Send => (f.send, &mut send),
                RidDirection::Recv => (f.recv, &mut recv),
            };
            cursor.try_map_str(field, list_raw, |s| {
                *streams = parse_stream_list(s)?;
                Ok::<_, SDPError>(())
            })?;
        }

        if send.is_empty() && recv.is_empty() {
            super::required_token(cursor, f.direction, None, "simulcast.direction")?;
        }
        Ok(Self { send, recv })
    }
}

impl FromStr for Simulcast {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for Simulcast {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simulcast_rfc8853_parse_paused_alternatives_and_flip() {
        let offer: Simulcast = "send h;m,m2;~l".parse().unwrap();
        assert_eq!(offer.send.len(), 3);
        assert!(offer.recv.is_empty());
        assert_eq!(offer.send[0].alternatives[0].rid, "h");
        assert!(!offer.send[0].alternatives[0].paused);
        assert_eq!(offer.send[1].alternatives.len(), 2);
        assert_eq!(offer.send[2].alternatives[0].rid, "l");
        assert!(offer.send[2].alternatives[0].paused);

        let answer = offer.flipped();
        assert!(answer.send.is_empty());
        assert_eq!(answer.into_attr().to_string(), "simulcast:recv h;m,m2;~l");

        // Legacy `rid=` prefix tolerance
        let legacy: Simulcast = " send rid=f;h;q".parse().unwrap();
        assert_eq!(
            legacy.flipped().into_attr().to_string(),
            "simulcast:recv f;h;q"
        );
    }
}
