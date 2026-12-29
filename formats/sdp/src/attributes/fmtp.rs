use std::{fmt, str::FromStr};

use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::SDPError;

#[derive(Clone, WireSchema)]
#[wire(name = "fmtp", spec = media_standards::RFC8866, syntax = "6.15")]
#[wire_transient(
    space,
    domain = Fixed,
    doc = "Single ASCII space separating the format identifier from the parameter string."
)]
pub struct FormatParameters {
    /// Media format or RTP payload type within the enclosing media description to which these parameters apply.
    #[wire(domain = Negotiated)]
    pub fmt: u8,
    /// Parameter text interpreted using the format bound to fmt in this media section.
    #[wire(domain = Negotiated)]
    pub params: String,
}

impl fmt::Debug for FormatParameters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FormatParameters")
            .field("fmt", &self.fmt)
            .field("params_bytes", &self.params.len())
            .finish()
    }
}

impl FormatParameters {
    pub(super) fn decode_with<'a, C: TextCursor<'a>>(
        c: &mut C,
        inspect: impl FnOnce(u8, &'a str, &mut wire_codec::InspectTextReader<'a>) -> bool,
    ) -> Result<Self, SDPError> {
        let f = &Self::F;
        let s = c.remaining_str();
        let (first, second) = s
            .split_once(' ')
            .ok_or(SDPError::InvalidAttributeLine("fmtp"))?;
        let fmt = super::parse_uint(c, f.fmt, first, "fmtp_fmt")?;
        c.record_str(f.space, &s[first.len()..first.len() + 1]);
        // RFC 8866 §6.15: format-specific-params is a nonempty byte-string.
        super::extension::required_token(c, f.params, Some(second), "format-specific-params")?;
        let mut expanded = false;
        c.inspect_with_tracer(|tc| expanded = inspect(fmt, second, tc));
        if !expanded {
            c.record_str(f.params, second);
        }
        Ok(Self {
            fmt,
            params: second.to_owned(),
        })
    }
}

impl TextInspect for FormatParameters {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_with(c, |_, _, _| false)
    }
}

impl FromStr for FormatParameters {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for FormatParameters {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.fmt, self.params)
    }
}
