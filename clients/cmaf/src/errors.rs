//! Error types and result alias for `cmaf-client`.

use std::time::Duration;

use thiserror::Error;
use yams_diagnostics::{ContextError, Diagnostic, Reason, find_source, reason};

#[derive(Debug, Error)]
pub enum CmafClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("mp4 format error: {0}")]
    Mp4Format(#[from] mp4_formats::errors::Mp4FormatError),
    #[error("mp4 adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[error("CMAF upload failed while finishing the previous track configuration")]
    FinishAfterChange {
        change: mp4_adapter::errors::Mp4AdapterError,
        #[source]
        source: ContextError,
    },
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error(
        "HTTP server responded early with status {status} before CMAF upload body completed ({bytes_sent} bytes sent)"
    )]
    EarlyServerResponse { status: u16, bytes_sent: u64 },
    #[error("CMAF ingest write stall timeout after {0:?}")]
    WriteStallTimeout(Duration),
}

pub type CmafClientResult<T> = Result<T, CmafClientError>;

impl CmafClientError {
    /// A failed finish takes precedence over the new configuration that
    /// triggered it. Keep the protocol error available for retry decisions.
    pub fn upload_failure(&self) -> &Self {
        match self {
            Self::FinishAfterChange { source, .. } => find_source::<Self>(source).unwrap_or(self),
            _ => self,
        }
    }
}

impl Diagnostic for CmafClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::ClientUtils(error) => error.reason(),
            Self::Mp4Format(error) => return error.diagnostic(),
            Self::Mp4Adapter(error) => return error.diagnostic(),
            Self::FinishAfterChange { source, .. } => return source.diagnostic(),
            Self::UnexpectedHttpStatus { status } => reason!("http.status", status = *status),
            Self::EarlyServerResponse { status, bytes_sent } => reason!(
                "cmaf.early_response",
                status = *status,
                bytes_sent = *bytes_sent
            ),
            Self::WriteStallTimeout(timeout) => reason!(
                "cmaf.write_stall",
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
            ),
        })
    }
}
