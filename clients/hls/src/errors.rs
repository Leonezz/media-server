//! Error types and result alias for `hls-client`.

use std::time::Duration;

use httpfmp4_client::errors::HttpFmp4ClientError;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PlaylistError {
    #[error("EXT-X-MAP BYTERANGE length must be non-zero")]
    EmptyMapRange,
    #[error("HLS BYTERANGE length must be non-zero")]
    EmptyRange,
    #[error("HLS BYTERANGE missing explicit offset without preceding sub-range on same URI")]
    MissingRangeOffset,
    #[error("HLS BYTERANGE overflow")]
    RangeOverflow,
    #[error("discontinuity sequence overflow")]
    DiscontinuityOverflow,
    #[error("full playlist required to resolve EXT-X-SKIP")]
    MissingDeltaBase,
    #[error("missing EXT-X-ENDLIST. Open a live URL for a playlist still being updated")]
    MissingEndList,
    #[error("reload delay exceeds the timer range")]
    ReloadOverflow,
    #[error("segment or part duration exceeds the media clock range")]
    MediaDurationOverflow,
    #[error(
        "companion playlist did not supply an initialization for discontinuity {discontinuity}"
    )]
    MissingRenditionInit { discontinuity: u64 },
    #[error("unexpected master playlist on audio rendition URI")]
    MasterOnAudio,
}

impl PlaylistError {
    fn code(self) -> &'static str {
        match self {
            Self::EmptyMapRange => "hls.empty_map_range",
            Self::EmptyRange => "hls.empty_range",
            Self::MissingRangeOffset => "hls.missing_range_offset",
            Self::RangeOverflow => "hls.range_overflow",
            Self::DiscontinuityOverflow => "hls.discontinuity_overflow",
            Self::MissingDeltaBase => "hls.missing_delta_base",
            Self::MissingEndList => "hls.missing_end_list",
            Self::MissingRenditionInit { .. } => "hls.missing_rendition_init",
            Self::MediaDurationOverflow => "hls.media_duration_overflow",
            Self::ReloadOverflow => "hls.reload_overflow",
            Self::MasterOnAudio => "hls.master_on_audio",
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum HlsClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[context]
    #[error("HLS playlist format error")]
    HlsFormat,
    #[context]
    #[error("Playlist response is not valid UTF-8")]
    InvalidUtf8,
    #[error("MP4/CMAF adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[context(from = url::ParseError)]
    #[error("invalid HLS URL")]
    Url,
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error("HLS stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("invalid HLS playlist: {0}")]
    InvalidPlaylist(#[from] PlaylistError),
    #[error("master playlist contains no selectable variants")]
    NoVariants,
    #[error("missing HLS media segment (MSN {msn})")]
    MissingSegment { msn: u64 },
    #[error("missing HLS partial segment (MSN {msn}, part {part})")]
    MissingPart { msn: u64, part: u32 },
}

pub type HlsClientResult<T> = Result<T, HlsClientError>;

impl Diagnostic for HlsClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::ClientUtils(error) => error.reason(),
            Self::Mp4Adapter(error) => return error.diagnostic(),
            Self::HlsFormat(_) => reason!("hls.format"),
            Self::InvalidUtf8(_) => reason!("hls.invalid_utf8"),
            Self::Url(_) => reason!("hls.invalid_url"),
            Self::UnexpectedHttpStatus { status } => reason!("http.status", status = *status),
            Self::ReadIdleTimeout(timeout) => reason!(
                "client.read_timeout",
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
            ),
            Self::InvalidPlaylist(error) => reason!(error.code()),
            Self::NoVariants => reason!("hls.no_variants"),
            Self::MissingSegment { msn } => reason!("hls.missing_segment", msn = *msn),
            Self::MissingPart { msn, part } => {
                reason!("hls.missing_part", msn = *msn, part = *part)
            }
        })
    }
}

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
