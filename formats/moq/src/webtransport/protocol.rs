//! draft-ietf-webtrans-http3-17 §3.3 uses RFC 9651 Strings, not a token
//! list. A malformed member invalidates the entire field. Parameters have
//! no negotiation semantics, but their syntax still has to be consumed.

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::{MoqFormatError, MoqFormatResult};

use super::framing;

#[derive(WireSchema)]
#[wire(name = "wt_protocols", spec = media_standards::WEBTRANSPORT_HTTP3_17, syntax = "3.3")]
#[wire_transient(separator, domain = Fixed, doc = "Structured Field comma and optional whitespace.")]
pub(super) struct Protocols {
    /// Application protocol strings in client preference order or the server's single selection.
    #[wire(domain = Negotiated)]
    pub items: Vec<String>,
    /// Validated RFC 9651 parameters, in field order, without interpreting their values.
    #[wire(domain = Text)]
    parameters: Vec<String>,
}

fn invalid() -> MoqFormatError {
    framing("invalid WebTransport structured protocol field")
}

impl TextInspect for Protocols {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> MoqFormatResult<Self> {
        let mut rest = cursor.remaining_str();
        let mut items = Vec::new();
        let mut parameters = Vec::new();
        loop {
            let start = rest;
            let index = items.len() as u32;
            let item = quoted(&mut rest);
            let raw = &start[..start.len() - rest.len()];
            let value = cursor
                .try_map_str_indexed(Self::F.items, index, raw, |_| item.ok_or_else(invalid))?;
            items.push(value);
            let start = rest;
            let valid = skip_parameters(&mut rest).is_some();
            let raw = &start[..start.len() - rest.len()];
            if !valid || !raw.is_empty() {
                cursor.try_map_str_indexed(Self::F.parameters, index, raw, |_| {
                    valid.then_some(()).ok_or_else(invalid)
                })?;
                parameters.push(raw.to_owned());
            }
            if rest.is_empty() {
                break;
            }
            let start = rest;
            rest = rest.trim_start_matches([' ', '\t']);
            rest = rest
                .strip_prefix(',')
                .ok_or_else(invalid)?
                .trim_start_matches([' ', '\t']);
            cursor.record_str_indexed(Self::F.separator, index, &start[..start.len() - rest.len()]);
        }
        Ok(Self { items, parameters })
    }
}

impl Protocols {
    pub fn parse(value: &str) -> MoqFormatResult<Vec<String>> {
        let Self { items, parameters } = Self::parse_text(value)?;
        // §3.3: parameters MUST be ignored when comparing protocol identifiers.
        drop(parameters);
        Ok(items)
    }

    pub fn serialize(value: &str) -> MoqFormatResult<String> {
        if !value.bytes().all(|b| matches!(b, b' '..=b'~')) {
            return Err(invalid());
        }
        let mut encoded = String::with_capacity(value.len() + 2);
        encoded.push('"');
        for ch in value.chars() {
            if matches!(ch, '"' | '\\') {
                encoded.push('\\');
            }
            encoded.push(ch);
        }
        encoded.push('"');
        Ok(encoded)
    }
}

fn quoted(rest: &mut &str) -> Option<String> {
    *rest = rest.strip_prefix('"')?;
    let mut value = String::new();
    loop {
        let byte = *rest.as_bytes().first()?;
        if !(b' '..=b'~').contains(&byte) {
            return None;
        }
        *rest = &rest[1..];
        match byte {
            b'"' => return Some(value),
            b'\\' => {
                let escaped = *rest.as_bytes().first()?;
                if !matches!(escaped, b'"' | b'\\') {
                    return None;
                }
                value.push(char::from(escaped));
                *rest = &rest[1..];
            }
            b => value.push(char::from(b)),
        }
    }
}

fn skip_parameters(rest: &mut &str) -> Option<()> {
    while let Some(s) = rest.strip_prefix(';') {
        *rest = s.trim_start_matches(' ');
        if !matches!(rest.as_bytes().first()?, b'a'..=b'z' | b'*') {
            return None;
        }
        *rest = rest.trim_start_matches(|c: char| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-' | '.' | '*')
        });
        if let Some(s) = rest.strip_prefix('=') {
            *rest = s;
            skip_bare_item(rest)?;
        }
    }
    Some(())
}

fn skip_bare_item(rest: &mut &str) -> Option<()> {
    match *rest.as_bytes().first()? {
        b'"' => {
            quoted(rest)?;
        }
        b'?' => {
            *rest = rest
                .strip_prefix("?0")
                .or_else(|| rest.strip_prefix("?1"))?
        }
        b'@' | b'-' | b'0'..=b'9' => {
            let date = rest.starts_with('@');
            let number = rest.strip_prefix('@').unwrap_or(rest);
            let number = number.strip_prefix('-').unwrap_or(number);
            *rest = number.trim_start_matches(|c: char| c.is_ascii_digit());
            let digits = number.len() - rest.len();
            if let Some(fraction) = rest.strip_prefix('.') {
                *rest = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
                if date
                    || !(1..=12).contains(&digits)
                    || !(1..=3).contains(&(fraction.len() - rest.len()))
                {
                    return None;
                }
            } else if !(1..=15).contains(&digits) {
                return None;
            }
        }
        b':' => {
            let (encoded, tail) = rest[1..].split_once(':')?;
            STANDARD
                .decode(encoded)
                .or_else(|_| STANDARD_NO_PAD.decode(encoded))
                .ok()?;
            *rest = tail;
        }
        b'%' => {
            let (encoded, tail) = rest.strip_prefix("%\"")?.split_once('"')?;
            let mut bytes = encoded.bytes();
            let mut utf8 = Vec::with_capacity(encoded.len());
            while let Some(b) = bytes.next() {
                match b {
                    b'%' => {
                        let hex = |b: u8| match b {
                            b'0'..=b'9' => Some(b - b'0'),
                            b'a'..=b'f' => Some(b - b'a' + 10),
                            _ => None,
                        };
                        utf8.push(hex(bytes.next()?)? * 16 + hex(bytes.next()?)?);
                    }
                    b' '..=b'~' => utf8.push(b),
                    _ => return None,
                }
            }
            std::str::from_utf8(&utf8).ok()?;
            *rest = tail;
        }
        b'a'..=b'z' | b'A'..=b'Z' | b'*' => {
            *rest = rest.trim_start_matches(|c: char| {
                c.is_ascii_alphanumeric() || "!#$%&'*+-.^_|~:/\x60".contains(c)
            });
        }
        _ => return None,
    }
    Some(())
}
