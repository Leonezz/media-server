use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, SourceLocation, reason};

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

    #[error("length overflow: {value} exceeds maximum {max}")]
    LengthOverflow { value: usize, max: usize },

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
            Self::LengthOverflow { value, max } => reason!("wire.length_overflow", value, max),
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
