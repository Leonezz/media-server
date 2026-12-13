use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum WireCodecError {
    #[error("unexpected eof: needed {needed} {unit}, only {remaining} {unit} remaining")]
    UnexpectedEof {
        needed: usize,
        remaining: usize,
        unit: &'static str,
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
    InvalidUtf8(#[from] std::string::FromUtf8Error),

    #[error("invalid wire data: {0}")]
    InvalidData(&'static str),

    #[error("malformed wire frame: {0}")]
    Malformed(String),

    #[error("io error: {0}")]
    Io(#[from] io::Error),
}

impl WireCodecError {
    #[inline]
    pub const fn eof_bytes(needed: usize, remaining: usize) -> Self {
        Self::UnexpectedEof {
            needed,
            remaining,
            unit: "bytes",
        }
    }

    #[inline]
    pub const fn eof_bits(needed: usize, remaining: usize) -> Self {
        Self::UnexpectedEof {
            needed,
            remaining,
            unit: "bits",
        }
    }
}

pub type WireCodecResult<T> = Result<T, WireCodecError>;
