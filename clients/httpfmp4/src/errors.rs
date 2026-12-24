//! Error types and result alias for `httpfmp4-client`.

use std::time::Duration;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum HttpFmp4ClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("mp4 format error: {0}")]
    Mp4Format(#[from] mp4_formats::errors::Mp4FormatError),
    #[error("mp4 adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[error("mpegts format error: {0}")]
    MpegTsFormat(#[from] mpegts_formats::MpegTsFormatError),
    #[error("mpegts adapter error: {0}")]
    MpegTsAdapter(#[from] mpegts_adapter::MpegTsAdapterError),
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error("HTTP-fMP4 stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
}

pub type HttpFmp4ClientResult<T> = Result<T, HttpFmp4ClientError>;

impl Diagnostic for HttpFmp4ClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::ClientUtils(error) => error.reason(),
            Self::Mp4Format(error) => return error.diagnostic(),
            Self::Mp4Adapter(error) => return error.diagnostic(),
            Self::MpegTsFormat(error) => return error.diagnostic(),
            Self::MpegTsAdapter(error) => return error.diagnostic(),
            Self::UnexpectedHttpStatus { status } => reason!("http.status", status = *status),
            Self::ReadIdleTimeout(timeout) => reason!(
                "client.read_timeout",
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
            ),
        })
    }
}
