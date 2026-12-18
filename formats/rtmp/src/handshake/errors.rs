use std::{io, time};

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum DigestError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wrong digest length: {length}")]
    WrongLength { length: usize },
    #[error("generate failed")]
    GenerateFailed,
    #[error("unknown schema: {0}")]
    UnknownSchema(u8),
    #[error("digest not found")]
    NotFound,
    #[error("digest validate failed")]
    Invalid,
}

#[derive(Debug, Error)]
pub enum HandshakeError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("system time error: {0}")]
    SystemTimeError(#[from] time::SystemTimeError),
    #[error("digest error: {0}")]
    DigestError(#[from] DigestError),
    #[error("s0 version not match")]
    S0VersionNotMatch,
    #[error("bad version: {0}")]
    BadVersion(u8),
    #[error("insufficient data")]
    InsufficientData { expected: usize },
}

impl Diagnostic for HandshakeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(e) => return e.diagnostic(),
            Self::Wire(e) => return e.diagnostic(),
            Self::SystemTimeError(_) => reason!("rtmp.clock"),
            Self::DigestError(error) => match *error {
                DigestError::Io(ref e) => return e.diagnostic(),
                DigestError::WrongLength { length } => reason!("rtmp.digest_length", length),
                DigestError::GenerateFailed => reason!("rtmp.digest_generation"),
                DigestError::UnknownSchema(schema) => reason!("rtmp.digest_schema", schema),
                DigestError::NotFound => reason!("rtmp.digest_missing"),
                DigestError::Invalid => reason!("rtmp.digest_invalid"),
            },
            Self::S0VersionNotMatch => reason!("rtmp.version_mismatch"),
            Self::BadVersion(version) => reason!("rtmp.version", version = *version),
            Self::InsufficientData { expected } => {
                reason!("rtmp.handshake_short", expected = *expected)
            }
        })
    }
}

pub type HandshakeResult<T> = Result<T, HandshakeError>;
