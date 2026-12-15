//! Error types and result alias for `hls-client`.

use std::time::Duration;

use httpfmp4_client::errors::HttpFmp4ClientError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HlsClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("HLS playlist format error: {0}")]
    HlsFormat(#[from] hls_formats::errors::HlsFormatError),
    #[error("MP4/CMAF adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[error("URL error: {0}")]
    Url(#[from] url::ParseError),
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error("HLS stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("invalid HLS playlist: {0}")]
    InvalidPlaylist(&'static str),
    #[error("master playlist contains no selectable variants")]
    NoVariants,
    #[error("missing HLS media segment (MSN {msn})")]
    MissingSegment { msn: u64 },
    #[error("missing HLS partial segment (MSN {msn}, part {part})")]
    MissingPart { msn: u64, part: u32 },
}

pub type HlsClientResult<T> = Result<T, HlsClientError>;

impl From<HttpFmp4ClientError> for HlsClientError {
    fn from(err: HttpFmp4ClientError) -> Self {
        match err {
            HttpFmp4ClientError::ClientUtils(e) => Self::ClientUtils(e),
            HttpFmp4ClientError::Mp4Adapter(e) => Self::Mp4Adapter(e),
            HttpFmp4ClientError::Mp4Format(e) => {
                Self::Mp4Adapter(mp4_adapter::errors::Mp4AdapterError::Format(e))
            }
            HttpFmp4ClientError::UnexpectedHttpStatus { status } => {
                Self::UnexpectedHttpStatus { status }
            }
            HttpFmp4ClientError::ReadIdleTimeout(d) => Self::ReadIdleTimeout(d),
        }
    }
}
