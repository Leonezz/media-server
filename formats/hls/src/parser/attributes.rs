//! One borrowed attribute at a time. The cursor retains the exact token for diagnostics.
use std::{collections::HashSet, num::ParseIntError, str::FromStr};

use wire_codec::{FieldSpec, InspectLabel, TextCursor, TextInspect};

use super::reject;
use crate::{
    errors::{HlsFormatError, HlsFormatResult, NumberError},
    types::ByteRange,
};

pub(super) struct Attributes<'a> {
    remaining: Option<&'a str>,
    seen: HashSet<&'a str>,
    unknown: FieldSpec,
    unknown_count: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Attribute<'a> {
    span: &'a str,
    pub(super) name: &'a str,
    pub(super) value: &'a str,
}

impl<'a> Attributes<'a> {
    pub(super) fn new(raw: &'a str, unknown: FieldSpec) -> Self {
        Self {
            remaining: Some(raw),
            seen: HashSet::new(),
            unknown,
            unknown_count: 0,
        }
    }

    pub(super) fn next(
        &mut self,
        c: &mut impl TextCursor<'a>,
    ) -> HlsFormatResult<Option<Attribute<'a>>> {
        let Some(rest) = self.remaining.take() else {
            return Ok(None);
        };
        let mut quoted = false;
        let mut span = rest;
        for (i, byte) in rest.bytes().enumerate() {
            match byte {
                b'"' => quoted = !quoted,
                b',' if !quoted => {
                    span = &rest[..i];
                    self.remaining = Some(&rest[i + 1..]);
                    break;
                }
                _ => {}
            }
        }
        let span = span.trim();
        if quoted || span.is_empty() {
            let reason = if quoted {
                "unterminated quoted string"
            } else {
                "empty attribute in attribute-list"
            };
            return reject(c, self.unknown, span, invalid(self.unknown, reason));
        }
        let Some((name, value)) = span.split_once('=') else {
            return reject(
                c,
                self.unknown,
                span,
                invalid(self.unknown, "expected KEY=VALUE"),
            );
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
        {
            return reject(
                c,
                self.unknown,
                span,
                invalid(self.unknown, "invalid HLS attribute name"),
            );
        }
        if value.is_empty() {
            return reject(
                c,
                self.unknown,
                span,
                invalid(self.unknown, "empty HLS attribute value"),
            );
        }
        if value.contains('"')
            && let Err(err) = unquote(value, self.unknown)
        {
            return reject(c, self.unknown, value, err);
        }
        if !self.seen.insert(name) {
            return reject(
                c,
                self.unknown,
                span,
                invalid(self.unknown, "duplicate attribute in attribute-list"),
            );
        }
        Ok(Some(Attribute { span, name, value }))
    }

    pub(super) fn unknown(&mut self, c: &mut impl TextCursor<'a>, attr: Attribute<'a>) {
        c.record_str_indexed(self.unknown, self.unknown_count, attr.span);
        self.unknown_count += 1;
    }
}

fn invalid(field: FieldSpec, detail: &'static str) -> HlsFormatError {
    HlsFormatError::InvalidAttribute {
        name: field.descriptor().name,
        detail,
        byte_offset: None,
    }
}

fn unquote(raw: &str, field: FieldSpec) -> HlsFormatResult<&str> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| invalid(field, "expected quoted string"))?;
    if inner.contains('"') {
        return Err(invalid(
            field,
            "quoted string must not contain interior quotes",
        ));
    }
    Ok(inner)
}

impl<'a> Attribute<'a> {
    pub(super) fn channels(
        self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> HlsFormatResult<String> {
        c.try_map_str(field, self.value, |s| {
            let inner = unquote(s, field)?;
            validate_channels(inner)?;
            Ok(inner.to_owned())
        })
        .map_err(|error: HlsFormatError| error.at_byte(c.byte_offset_of(self.value)))
    }

    pub(super) fn quoted(
        self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> HlsFormatResult<String> {
        c.try_map_str(field, self.value, |s| unquote(s, field).map(str::to_owned))
            .map_err(|error| error.at_byte(c.byte_offset_of(self.value)))
    }

    pub(super) fn nonempty(
        self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> HlsFormatResult<String> {
        c.try_map_str(field, self.value, |s| {
            let inner = unquote(s, field)?;
            if inner.trim().is_empty() {
                return Err(invalid(field, "value must not be empty"));
            }
            Ok(inner.to_owned())
        })
        .map_err(|error| error.at_byte(c.byte_offset_of(self.value)))
    }

    pub(super) fn byte_range(
        self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> HlsFormatResult<ByteRange> {
        match unquote(self.value, field) {
            Ok(inner) => c.scope_str(field, inner, ByteRange::decode_text),
            Err(error) => reject(c, field, self.value, error),
        }
    }

    pub(super) fn yes_no(
        self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> HlsFormatResult<bool> {
        c.try_map_str(field, self.value, |s| match s {
            "YES" => Ok(true),
            "NO" => Ok(false),
            _ => Err(invalid(field, "expected YES or NO")),
        })
        .map_err(|error| error.at_byte(c.byte_offset_of(self.value)))
    }
}

pub(crate) fn validate_channels(raw: &str) -> HlsFormatResult<()> {
    let count = raw.split_once('/').map_or(raw, |(count, _)| count);
    if parse_unsigned_uint::<u64>(count, "CHANNELS")? == 0 {
        return Err(HlsFormatError::number("CHANNELS", NumberError::Positive));
    }
    Ok(())
}

pub(crate) fn parse_unsigned_uint<N>(raw: &str, context: &'static str) -> HlsFormatResult<N>
where
    N: FromStr<Err = ParseIntError>,
{
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(HlsFormatError::number(context, NumberError::Unsigned));
    }
    raw.parse::<N>()
        .map_err(|e| HlsFormatError::number(context, e))
}

fn is_unsigned_decimal_float(raw: &str) -> bool {
    let mut dots = 0usize;
    let mut digits = 0usize;
    for b in raw.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' {
            dots += 1;
            if dots > 1 {
                return false;
            }
        } else {
            return false;
        }
    }
    digits > 0
}

pub(crate) fn uint<'a, N>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<N>
where
    N: FromStr<Err = ParseIntError> + Copy + Into<u64> + InspectLabel,
{
    c.try_map_uint_str(field, raw, |s| {
        let val = parse_unsigned_uint::<N>(s, context)?;
        Ok((val.into(), val))
    })
    .map_err(|e: HlsFormatError| e.at_byte(c.byte_offset_of(raw)))
}

pub(super) fn float<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<f64> {
    decimal(c, field, raw, context, false)
}

pub(super) fn positive_float<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> HlsFormatResult<f64> {
    decimal(c, field, raw, context, true)
}

fn decimal<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
    positive: bool,
) -> HlsFormatResult<f64> {
    c.try_map_float_str(field, raw, |s| {
        if !is_unsigned_decimal_float(s) {
            return Err(HlsFormatError::number(context, NumberError::Decimal));
        }
        let val = s
            .parse::<f64>()
            .map_err(|e| HlsFormatError::number(context, e))?;
        if !val.is_finite() || val < 0.0 || (positive && val == 0.0) {
            return Err(HlsFormatError::number(
                context,
                if positive {
                    NumberError::Positive
                } else {
                    NumberError::NonNegative
                },
            ));
        }
        Ok((val, val))
    })
    .map_err(|e| e.at_byte(c.byte_offset_of(raw)))
}
