//! RFC 8851: RTP Payload Format Restrictions (`a=rid:<rid-id> <send|recv> [params]`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

/// Returns `true` if `s` is a valid RFC 8851 §10 `rid-id`: `1*(alpha-numeric / "-" / "_")`.
pub fn is_valid_rid_id(s: &str) -> bool {
    let bytes = s.as_bytes();
    (1..=255).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Direction of an RFC 8851 `a=rid` restriction line (`send` or `recv`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
#[inspect(table = "sdp.rid_direction", spec = media_standards::RFC8851, clause = "4")]
pub enum RidDirection {
    /// References outgoing RTP streams.
    #[inspect(value = "send")]
    Send,
    /// References incoming RTP streams.
    #[inspect(value = "recv")]
    Recv,
}

impl RidDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Recv => "recv",
        }
    }

    pub fn flipped(self) -> Self {
        match self {
            Self::Send => Self::Recv,
            Self::Recv => Self::Send,
        }
    }
}

impl FromStr for RidDirection {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // RFC 8851 §10 and RFC 8853 §5.1 both use case-sensitive literals.
        match s.trim() {
            "send" => Ok(Self::Send),
            "recv" => Ok(Self::Recv),
            _ => Err(SDPError::InvalidAttributeExtension("rid.direction")),
        }
    }
}

impl fmt::Display for RidDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// RFC 8851 media-level `a=rid:<id> <send|recv> [pt=...;max-width=...;...]` attribute.
#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_rid", spec = media_standards::RFC8851, syntax = "4")]
pub struct Rid {
    /// Restriction identifier (1-255 ASCII alphanumeric, "-", or "_" chars) referenced by simulcast and RTP stream ID headers.
    #[wire(domain = Identifier)]
    pub id: String,
    /// Direction ("send" or "recv") indicating whether this restriction applies to outgoing or incoming streams in the media section.
    #[wire(values = RidDirection)]
    pub direction: RidDirection,
    /// Optional semicolon-separated restriction parameters (such as payload type bindings and max-width, max-height, or max-br limits).
    #[wire(domain = Text)]
    pub params: Option<String>,
}

impl Rid {
    pub fn new(id: impl Into<String>, direction: RidDirection, params: Option<String>) -> Self {
        Self {
            id: id.into(),
            direction,
            params,
        }
    }

    pub fn send(id: impl Into<String>) -> Self {
        Self::new(id, RidDirection::Send, None)
    }

    pub fn recv(id: impl Into<String>) -> Self {
        Self::new(id, RidDirection::Recv, None)
    }

    /// Produce the reciprocal Answer `Rid` (`send` <-> `recv`) preserving `id` and `params`.
    pub fn flipped(&self) -> Self {
        Self {
            id: self.id.clone(),
            direction: self.direction.flipped(),
            params: self.params.clone(),
        }
    }

    fn get_u64_param(&self, key: &str) -> Option<u64> {
        let params = self.params.as_deref()?;
        for item in params.split(';') {
            if let Some((k, v)) = item.trim().split_once('=')
                && k.trim().eq_ignore_ascii_case(key)
            {
                return v.trim().parse().ok();
            }
        }
        None
    }

    pub fn max_width(&self) -> Option<u32> {
        self.get_u64_param("max-width")
            .and_then(|v| u32::try_from(v).ok())
    }

    pub fn max_height(&self) -> Option<u32> {
        self.get_u64_param("max-height")
            .and_then(|v| u32::try_from(v).ok())
    }

    pub fn max_br(&self) -> Option<u64> {
        self.get_u64_param("max-br")
    }
}

impl SdpAttributeExtension for Rid {
    fn attr_name() -> &'static str {
        "rid"
    }

    fn value(&self) -> Option<String> {
        match &self.params {
            Some(p) if !p.is_empty() => Some(format!("{} {} {}", self.id, self.direction, p)),
            _ => Some(format!("{} {}", self.id, self.direction)),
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

impl wire_codec::TextInspect for Rid {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut parts = cursor.remaining_str().trim().splitn(2, char::is_whitespace);
        let id_tok = super::required_token(cursor, f.id, parts.next(), "rid.id")?;
        let rest = super::required_token(cursor, f.direction, parts.next(), "rid.direction")?;
        let id = cursor.try_map_str(f.id, id_tok, |tok| {
            if !is_valid_rid_id(tok) {
                return Err(SDPError::InvalidAttributeExtension("rid.id"));
            }
            Ok(tok.to_owned())
        })?;
        let rest = rest.trim_start();
        let (dir_str, params_str) = match rest.split_once(char::is_whitespace) {
            Some((d, p)) => {
                let p = p.trim();
                (d, (!p.is_empty()).then_some(p))
            }
            None => (rest, None),
        };
        let direction: RidDirection = cursor.try_map_str(f.direction, dir_str, |v| v.parse())?;
        let params = params_str.map(|p| cursor.record_str(f.params, p).to_owned());
        Ok(Self {
            id,
            direction,
            params,
        })
    }
}

impl FromStr for Rid {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for Rid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rid_parse_params_and_flip() {
        let rid: Rid = "h send pt=96;max-width=1280;max-height=720;max-br=2500000"
            .parse()
            .unwrap();
        assert_eq!(rid.id, "h");
        assert_eq!(rid.direction, RidDirection::Send);
        assert_eq!(rid.max_width(), Some(1280));
        assert_eq!(rid.max_height(), Some(720));
        assert_eq!(rid.max_br(), Some(2_500_000));

        let ans = rid.flipped();
        assert_eq!(ans.direction, RidDirection::Recv);
        assert_eq!(
            ans.into_attr().to_string(),
            "rid:h recv pt=96;max-width=1280;max-height=720;max-br=2500000"
        );

        assert!("bad/rid send".parse::<Rid>().is_err());
    }
}
