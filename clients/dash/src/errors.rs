//! Error types and result alias for `dash-client`.

use std::time::Duration;

use httpfmp4_client::errors::HttpFmp4ClientError;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ManifestError {
    #[error("<SegmentTemplate> duration must be non-zero")]
    ZeroDuration,
    #[error("<SegmentTemplate> segment duration overflow")]
    TemplateDurationOverflow,
    #[error("<SegmentTemplate> segment number overflow")]
    TemplateNumberOverflow,
    #[error("<SegmentTemplate> segment timestamp overflow")]
    TemplateTimestampOverflow,
    #[error("<SegmentTemplate> timescale must be non-zero")]
    ZeroTimescale,
    #[error("<SegmentTimeline> <S> entry has zero duration `d`")]
    ZeroEntryDuration,
    #[error("<SegmentTimeline> @r repeat count overflow")]
    RepeatOverflow,
    #[error("<SegmentTimeline> @t + @d overflow")]
    EntryEndOverflow,
    #[error("<SegmentTimeline> Period duration ticks overflow")]
    PeriodDurationOverflow,
    #[error("<SegmentTimeline> live elapsed ticks overflow")]
    ElapsedOverflow,
    #[error("<SegmentTimeline> negative @r followed by decreasing @t")]
    DecreasingStart,
    #[error("<SegmentTimeline> segment duration multiplication overflow")]
    TimelineDurationOverflow,
    #[error("<SegmentTimeline> segment number overflow")]
    TimelineNumberOverflow,
    #[error("<SegmentTimeline> segment timestamp overflow")]
    TimelineTimestampOverflow,
    #[error("DASH segment timeline tick conversion overflow")]
    TickOverflow,
    #[error("Period segment number overflow")]
    PeriodNumberOverflow,
    #[error("Representation time shift overflow")]
    TimeShiftOverflow,
    #[error("dynamic MPD requires a live URL. Open a static MPD for offline analysis")]
    DynamicRecording,
    #[error("media segment template has no URL")]
    MissingMediaUrl,
    #[error("<SegmentBase> sidx box is missing or invalid")]
    InvalidSegmentIndex,
    #[error("<SegmentBase> requires a static MPD")]
    DynamicSegmentBase,
    #[error("reload delay exceeds the timer range")]
    ReloadOverflow,
}

impl ManifestError {
    fn code(self) -> &'static str {
        match self {
            Self::ZeroDuration => "dash.zero_duration",
            Self::TemplateDurationOverflow => "dash.template_duration_overflow",
            Self::TemplateNumberOverflow => "dash.template_number_overflow",
            Self::TemplateTimestampOverflow => "dash.template_timestamp_overflow",
            Self::ZeroTimescale => "dash.zero_timescale",
            Self::ZeroEntryDuration => "dash.zero_entry_duration",
            Self::RepeatOverflow => "dash.repeat_overflow",
            Self::EntryEndOverflow => "dash.entry_end_overflow",
            Self::PeriodDurationOverflow => "dash.period_duration_overflow",
            Self::ElapsedOverflow => "dash.elapsed_overflow",
            Self::DecreasingStart => "dash.decreasing_start",
            Self::TimelineDurationOverflow => "dash.timeline_duration_overflow",
            Self::TimelineNumberOverflow => "dash.timeline_number_overflow",
            Self::TimelineTimestampOverflow => "dash.timeline_timestamp_overflow",
            Self::TickOverflow => "dash.tick_overflow",
            Self::PeriodNumberOverflow => "dash.period_number_overflow",
            Self::TimeShiftOverflow => "dash.time_shift_overflow",
            Self::DynamicRecording => "dash.dynamic_recording",
            Self::MissingMediaUrl => "dash.missing_media_url",
            Self::InvalidSegmentIndex => "dash.invalid_segment_index",
            Self::DynamicSegmentBase => "dash.dynamic_segment_base",
            Self::ReloadOverflow => "dash.reload_overflow",
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum DashClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[context]
    #[error("DASH MPD format error")]
    DashFormat,
    #[context]
    #[error("Manifest response is not valid UTF-8")]
    InvalidUtf8,
    #[error("MP4/CMAF adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[context(from = url::ParseError)]
    #[error("invalid DASH URL")]
    Url,
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error("DASH stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("invalid DASH MPD: {0}")]
    InvalidManifest(#[from] ManifestError),
    #[error(
        "cannot schedule calendar-dependent MPD duration {attribute} without a calendar anchor"
    )]
    CalendarDuration { attribute: &'static str },
    #[error("MPD contains no selectable periods or representations")]
    EmptyManifest,
    #[error("selected representation is missing <SegmentTemplate>")]
    MissingSegmentTemplate,
    #[error(
        "DASH playback does not support single-segment templates without duration or SegmentTimeline"
    )]
    UnsupportedSingleSegment,
    #[error("DASH manifest segment expansion exceeded budget of {limit} segments")]
    ManifestBudgetExceeded { limit: usize },
    #[error("missing DASH media segment (number {number})")]
    MissingSegment { number: u64 },
    #[error("unexpected MPEG-TS segment in DASH stream")]
    UnexpectedMpegTs(#[source] HttpFmp4ClientError),
    #[error("DASH stream is encrypted and no CENC decryption keys were supplied")]
    EncryptedStream,
    #[error("DASH SegmentBase requires HTTP 206 Partial Content")]
    SegmentBaseRangeRequired,
}

pub type DashClientResult<T> = Result<T, DashClientError>;

impl Diagnostic for DashClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::ClientUtils(error) => error.reason(),
            Self::Mp4Adapter(error) => return error.diagnostic(),
            Self::DashFormat(_) => reason!("dash.format"),
            Self::InvalidUtf8(_) => reason!("dash.invalid_utf8"),
            Self::Url(_) => reason!("dash.invalid_url"),
            Self::UnexpectedHttpStatus { status } => reason!("http.status", status = *status),
            Self::ReadIdleTimeout(timeout) => reason!(
                "client.read_timeout",
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
            ),
            Self::InvalidManifest(error) => reason!(error.code()),
            Self::CalendarDuration { attribute } => {
                reason!("dash.calendar_duration", attribute = *attribute)
            }
            Self::EmptyManifest => reason!("dash.empty_manifest"),
            Self::MissingSegmentTemplate => reason!("dash.missing_template"),
            Self::UnsupportedSingleSegment => reason!("dash.unsupported_single_segment"),
            Self::ManifestBudgetExceeded { limit } => reason!("dash.segment_limit", limit = *limit),
            Self::MissingSegment { number } => reason!("dash.missing_segment", number = *number),
            Self::UnexpectedMpegTs(error) => return error.diagnostic(),
            Self::EncryptedStream => reason!("dash.encrypted_stream"),
            Self::SegmentBaseRangeRequired => reason!("dash.segment_base_range_required"),
        })
    }
}

impl From<HttpFmp4ClientError> for DashClientError {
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
            other @ (HttpFmp4ClientError::MpegTsFormat(_)
            | HttpFmp4ClientError::MpegTsAdapter(_)) => Self::UnexpectedMpegTs(other),
        }
    }
}
