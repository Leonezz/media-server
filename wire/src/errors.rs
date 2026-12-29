use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, SourceLocation, reason};

/// A bad text token, located by its original UTF-8 subslice. Never hold
/// a copy of arbitrary request text in Display, Debug or the source chain.
#[derive(Debug, Error)]
#[error("invalid {field} ({bytes} bytes)")]
pub struct TextFieldError {
    pub field: &'static str,
    pub byte_offset: Option<usize>,
    pub bytes: usize,
    #[source]
    pub source: Option<std::num::ParseIntError>,
    origin: SourceLocation,
}

impl TextFieldError {
    #[track_caller]
    pub fn invalid(field: crate::FieldSpec, root: &str, token: &str) -> Self {
        Self::invalid_at(field, root, token, SourceLocation::caller())
    }

    pub(crate) fn invalid_at(
        field: crate::FieldSpec,
        root: &str,
        token: &str,
        origin: SourceLocation,
    ) -> Self {
        Self {
            field: field.descriptor().name,
            byte_offset: crate::subslice_byte_range(root.as_bytes(), token.as_bytes())
                .map(|r| r.start),
            bytes: token.len(),
            source: None,
            origin,
        }
    }

    pub fn with_integer(mut self, source: std::num::ParseIntError) -> Self {
        self.source = Some(source);
        self
    }
}

impl Diagnostic for TextFieldError {
    fn diagnostic(&self) -> Option<Reason> {
        let code = if self.source.is_some() {
            "wire.invalid_integer"
        } else {
            "wire.invalid_text"
        };
        let mut reason =
            reason!(code, field = self.field, bytes = self.bytes).with_origin(self.origin);
        if let Some(offset) = self.byte_offset {
            reason = reason.field("byte_offset", offset);
        }
        Some(reason)
    }
}

#[derive(Debug, Error)]
pub enum WireCodecError {
    #[error("unexpected eof: needed {needed} {unit}, only {remaining} {unit} remaining")]
    UnexpectedEof {
        needed: usize,
        remaining: usize,
        unit: &'static str,
        origin: SourceLocation,
    },

    #[error("unexpected {0} trailing bytes")]
    TrailingBytes(usize),

    #[error("unexpected {0} trailing bits")]
    TrailingBits(usize),

    #[error("length overflow: {value} exceeds maximum {max}")]
    LengthOverflow { value: usize, max: usize },

    #[error("wire value {value} outside {min}..={max}")]
    ValueOutOfRange { value: u64, min: u64, max: u64 },

    #[error("variable-length integer overflow in {0}")]
    VarIntOverflow(&'static str),

    #[error("invalid bit count {count} (max {max})")]
    InvalidBitCount { count: u32, max: u32 },

    #[error("invalid utf-8 string: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),

    #[error("invalid wire data: {0}")]
    InvalidData(&'static str),

    #[error("malformed wire frame: {0}")]
    Malformed(String),

    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

impl WireCodecError {
    #[inline]
    #[track_caller]
    pub const fn eof_bytes(needed: usize, remaining: usize) -> Self {
        Self::UnexpectedEof {
            needed,
            remaining,
            unit: "bytes",
            origin: SourceLocation::caller(),
        }
    }

    #[inline]
    #[track_caller]
    pub const fn eof_bits(needed: usize, remaining: usize) -> Self {
        Self::UnexpectedEof {
            needed,
            remaining,
            unit: "bits",
            origin: SourceLocation::caller(),
        }
    }
}

impl Diagnostic for WireCodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::UnexpectedEof {
                needed,
                remaining,
                unit,
                origin,
            } => reason!("wire.unexpected_eof", needed, remaining, unit).with_origin(origin),
            Self::TrailingBytes(remaining) => reason!("wire.trailing_bytes", remaining),
            Self::TrailingBits(remaining) => reason!("wire.trailing_bits", remaining),
            Self::LengthOverflow { value, max } => reason!("wire.length_overflow", value, max),
            Self::ValueOutOfRange { value, min, max } => {
                reason!("wire.value_out_of_range", value, min, max)
            }
            Self::InvalidBitCount { count, max } => reason!("wire.invalid_bit_count", count, max),
            Self::VarIntOverflow(_) => reason!("wire.varint_overflow"),
            Self::InvalidUtf8(error) => {
                reason!("wire.invalid_utf8", byte_offset = error.valid_up_to())
            }
            Self::InvalidData(_) => reason!("wire.invalid_data"),
            Self::Malformed(_) => reason!("wire.malformed"),
            Self::Io(_) => reason!("wire.io"),
        })
    }
}

pub type WireCodecResult<T> = Result<T, WireCodecError>;
