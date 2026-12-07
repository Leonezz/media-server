use std::{fmt, io};

use thiserror::Error;
use wire_codec::WireCodecError;

#[derive(Debug, Error)]
pub enum SDPError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("fmt error: {0}")]
    FMTError(#[from] fmt::Error),
    #[error("invalid payload")]
    InvalidPayload(String),

    #[error("integer overflow: {0}")]
    IntegerOverflow(String),
    #[error("parse url failed: {0}")]
    ParseUrlFailed(#[from] url::ParseError),
    #[error("syntax error: {0}")]
    SyntaxError(String),
    #[error("invalid attribute line: {0}")]
    InvalidAttributeLine(String),
    #[error("invalid attribute extension: {0}")]
    InvalidAttributeExtension(String),
}

pub type SDPResult<T> = Result<T, SDPError>;
