//! Error types and result alias for `hls-client`.

use std::time::Duration;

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
