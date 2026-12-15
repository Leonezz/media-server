//! Error types and result alias for `dash-client`.

use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DashClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("DASH MPD format error: {0}")]
    DashFormat(#[from] dash_formats::errors::DashFormatError),
    #[error("MP4/CMAF adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[error("URL error: {0}")]
    Url(#[from] url::ParseError),
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error("DASH stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("invalid DASH MPD: {0}")]
    InvalidManifest(&'static str),
    #[error("MPD contains no selectable periods or representations")]
    EmptyManifest,
    #[error("selected representation is missing <SegmentTemplate>")]
    MissingSegmentTemplate,
    #[error("DASH manifest segment expansion exceeded budget of {limit} segments")]
    ManifestBudgetExceeded { limit: usize },
    #[error("missing DASH media segment (number {number})")]
    MissingSegment { number: u64 },
}

pub type DashClientResult<T> = Result<T, DashClientError>;
