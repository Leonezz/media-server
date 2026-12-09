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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RidDirection {
    Send,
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
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "send" => Ok(Self::Send),
            "recv" => Ok(Self::Recv),
            other => Err(format!(
                "invalid rid direction '{}': expected 'send' or 'recv'",
                other
            )),
        }
    }
}

impl fmt::Display for RidDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// RFC 8851 media-level `a=rid:<id> <send|recv> [pt=...;max-width=...;...]` attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rid {
    pub id: String,
    pub direction: RidDirection,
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
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for rid".into())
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

impl wire_codec::InspectLabel for RidDirection {}

#[derive(wire_codec::WireSchema)]
#[wire(name = "sdp_rid")]
#[wire_transient(id)]
#[wire_transient(direction)]
#[wire_transient(params)]
struct RidSchema;

impl wire_codec::TextInspect for Rid {
    type Error = String;
    const SCHEMA: &'static wire_codec::StructSchema = &RidSchema::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RidSchema::F;
        let s = cursor.remaining_str();
        let trimmed = s.trim();
        let (id_tok, rest) = trimmed
            .split_once(char::is_whitespace)
            .ok_or_else(|| format!("missing direction in a=rid: '{}'", s))?;
        let id = cursor.try_map_str(f.id, id_tok, |tok| {
            if !is_valid_rid_id(tok) {
                return Err(format!("invalid rid-id '{}'", tok));
            }
            Ok(tok.to_owned())
        })?;
        let rest = rest.trim_start();
        let (dir_str, params) = match rest.split_once(char::is_whitespace) {
            Some((d, p)) => {
                let p = p.trim();
                let p_opt = if p.is_empty() {
                    None
                } else {
                    Some(cursor.try_map_str(f.params, p, |v| Ok::<_, String>(v.to_owned()))?)
                };
                (d, p_opt)
            }
            None => (rest, None),
        };
        let direction: RidDirection = cursor.try_map_str(f.direction, dir_str, |v| v.parse())?;
        Ok(Self {
            id,
            direction,
            params,
        })
    }
}

impl FromStr for Rid {
    type Err = String;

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
