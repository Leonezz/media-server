use std::{fmt, str::FromStr};

use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::SDPError;

#[derive(Debug, Clone, WireSchema)]
#[wire(name = "fmtp")]
pub struct FormatParameters {
    pub fmt: u8,
    pub params: String,
}

impl TextInspect for FormatParameters {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = c.remaining_str();
        let (first, second) = s
            .split_once(' ')
            .ok_or_else(|| SDPError::InvalidAttributeLine(format!("invalid fmtp: {}", s)))?;
        let fmt = c.parse_uint_str::<u8, _, _>(f.fmt, first, |err| {
            SDPError::InvalidAttributeLine(format!("parse fmtp fmt failed: {}, {}", first, err))
        })?;
        let params = c.record_str(f.params, second).to_owned();
        Ok(Self { fmt, params })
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
