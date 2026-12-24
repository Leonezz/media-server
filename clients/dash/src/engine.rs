//! Sans-I/O MPEG-DASH & LL-DASH CTE pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    time::Duration,
};

use client_utils::{http::CredentialScope, tap::TapSequencer};
use dash_formats::{mpd::Mpd, parser::parse_mpd, types::MpdType};
use httpfmp4_client::{
    engine::HttpFmp4DemuxEngine,
    segmented::{LayerFailures, MediaProgress, SegmentContinuation, SegmentPurpose, TrackInput},
};
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use url::Url;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{DashClientError, DashClientResult, ManifestError};

mod period;
mod plan;
mod selection;
mod switch;
mod timeline;

const MIN_RELOAD_FLOOR_SECS: f64 = 0.15;
const MISSING_RETRY_DELAY: Duration = Duration::from_millis(200);
const MAX_DYNAMIC_WINDOW_SEGMENTS: u64 = 256;

/// Cumulative per-manifest segment expansion ceiling across all Periods, AdaptationSets, and `<S>` entries.
pub const MAX_MANIFEST_EXPANDED_SEGMENTS: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DashPullMode {
    AutoLowLatency,
    StandardSegments,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DashTrackRole {
    Primary,
    Audio,
}

#[derive(Clone, PartialEq, Eq)]
pub enum DashAction {
    FetchManifest(Url),
    FetchInit {
        role: DashTrackRole,
        url: Url,
    },
    FetchSegment {
        role: DashTrackRole,
        url: Url,
        number: u64,
        chunked: bool,
    },
    WaitThenReload {
        delay: Duration,
        url: Url,
    },
    Finished,
}

impl fmt::Debug for DashAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FetchManifest(_) => f.debug_struct("FetchManifest").finish_non_exhaustive(),
            Self::FetchInit { role, .. } => f
                .debug_struct("FetchInit")
                .field("role", role)
                .finish_non_exhaustive(),
            Self::FetchSegment {
                role,
                number,
                chunked,
                ..
            } => f
                .debug_struct("FetchSegment")
                .field("role", role)
                .field("number", number)
                .field("chunked", chunked)
                .finish_non_exhaustive(),
            Self::WaitThenReload { delay, .. } => f
                .debug_struct("WaitThenReload")
                .field("delay", delay)
                .finish_non_exhaustive(),
            Self::Finished => f.write_str("Finished"),
        }
    }
}

struct DashTrackState {
    demux: HttpFmp4DemuxEngine,
    schedule: TrackSchedule,
    response_progress: Option<MediaProgress>,
}

impl DashTrackState {
    fn new(demux: HttpFmp4DemuxEngine) -> Self {
        Self {
            demux,
            schedule: TrackSchedule::default(),
            response_progress: None,
        }
    }
}

/// Only the bounded scheduling state participates in a layer switch.
/// The demuxer and buffered samples stay owned by the active track.
#[derive(Clone, Default)]
struct TrackSchedule {
    committed_init_url: Option<Url>,
    consumed_segments: HashSet<u64>,
    segment_intervals: HashMap<u64, timeline::MediaInterval>,
    consumed_media_end: Option<timeline::MediaTime>,
    progress: MediaProgress,
    timestamp_shift_ns: i128,
    last_consumed_number: Option<u64>,
    next_expected_number: Option<u64>,
    // The queue contains only the currently fetchable subset.
    declared_through: Option<u64>,
    period_complete: bool,
    extent: Option<timeline::TrackExtent>,
    representation: Option<String>,
    missing_attempts: HashMap<u64, u8>,
    initial_sync_done: bool,
    period_delivered: bool,
    awaiting_video_keyframe: bool,
}

impl TrackSchedule {
    pub(super) fn has_delivered_period_media(&self) -> bool {
        self.period_delivered || self.progress.max_timestamp().is_some()
    }

    /// First outstanding number and count, including requests not yet issued.
    fn outstanding(&self) -> Option<(u64, u64)> {
        self.outstanding_through(self.declared_through)
    }

    fn outstanding_through(&self, last: Option<u64>) -> Option<(u64, u64)> {
        let first = self.next_expected_number?;
        let last = last?;
        if first > last || self.last_consumed_number == Some(u64::MAX) {
            return None;
        }
        Some((first, (last - first).saturating_add(1)))
    }

    fn media_cursor(&self) -> Option<timeline::MediaTime> {
        self.consumed_media_end.or_else(|| {
            let next = self.next_expected_number?;
            self.segment_intervals.get(&next).map(|iv| iv.start())
        })
    }

    fn reset_for_new_period(&mut self, gap: bool) {
        // Only an actual media join carries over to subsequent Periods.
        *self = Self {
            initial_sync_done: self.initial_sync_done,
            awaiting_video_keyframe: self.awaiting_video_keyframe || gap,
            ..Default::default()
        };
    }

    fn mark_segment_consumed(&mut self, number: u64) {
        self.consumed_segments.insert(number);
        if let Some(&iv) = self.segment_intervals.get(&number) {
            let end = iv.end();
            self.consumed_media_end = Some(
                self.consumed_media_end
                    .map_or(end, |prev| prev.max_rational(end)),
            );
        }
        self.advance_consumed_watermark_to(number);
    }

    fn advance_consumed_watermark_to(&mut self, number: u64) {
        self.last_consumed_number =
            Some(self.last_consumed_number.map_or(number, |p| p.max(number)));
        let next = number.saturating_add(1);
        self.next_expected_number = Some(self.next_expected_number.map_or(next, |p| p.max(next)));
    }
}

pub struct DashPullEngine {
    mode: DashPullMode,
    preferred_layer: Option<String>,
    pending_layer: Option<switch::PendingLayer>,
    layer_failures: LayerFailures,
    http_scope: Option<CredentialScope>,
    require_complete: bool,
    purpose: SegmentPurpose,
    demux_config: Fmp4StreamDemuxConfig,
    sequencer: TapSequencer,

    primary: DashTrackState,
    audio: Option<DashTrackState>,

    manifest_url: Option<Url>,
    last_mpd: Option<(Url, Mpd, i64)>,
    active_period_idx: usize,
    active_period_id: Option<String>,
    period_generation: u64,
    evicted_period_offset_secs: Option<f64>,
    period_presentation_anchor_ns: Option<i128>,
    join_anchor: Option<plan::JoinAnchor>,
    mpd_remaining_budget: usize,

    queue: VecDeque<DashAction>,
    static_seen: bool,
    reload_delay: Duration,

    manifests_fetched: u64,
    segments_fetched: u64,
    segments_skipped: u64,
    chunks_received: u64,
}

impl DashPullEngine {
    pub fn new(
        mode: DashPullMode,
        preferred_layer: Option<String>,
        demux_config: Fmp4StreamDemuxConfig,
    ) -> Self {
        Self::for_source(
            mode,
            preferred_layer,
            demux_config,
            SegmentPurpose::CmafPlayback,
        )
    }

    pub(crate) fn for_source(
        mode: DashPullMode,
        preferred_layer: Option<String>,
        demux_config: Fmp4StreamDemuxConfig,
        purpose: SegmentPurpose,
    ) -> Self {
        let mut primary = DashTrackState::new(purpose.demux(demux_config.clone()));
        primary.schedule.awaiting_video_keyframe = true;
        Self {
            mode,
            preferred_layer,
            pending_layer: None,
            layer_failures: LayerFailures::default(),
            http_scope: None,
            require_complete: false,
            purpose,
            demux_config,
            sequencer: TapSequencer::new(),
            primary,
            audio: None,
            manifest_url: None,
            last_mpd: None,
            active_period_idx: 0,
            active_period_id: None,
            period_generation: 0,
            evicted_period_offset_secs: Some(0.0),
            period_presentation_anchor_ns: None,
            join_anchor: None,
            mpd_remaining_budget: MAX_MANIFEST_EXPANDED_SEGMENTS,
            queue: VecDeque::new(),
            static_seen: false,
            reload_delay: Duration::from_millis(250),
            manifests_fetched: 0,
            segments_fetched: 0,
            segments_skipped: 0,
            chunks_received: 0,
        }
    }

    /// Require complete ordered delivery without segment gaps (`DeliveryPolicy::Ordered`).
    pub fn with_require_complete(mut self, require_complete: bool) -> Self {
        self.require_complete = require_complete;
        self
    }

    pub(crate) fn with_http_scope(mut self, scope: CredentialScope) -> Self {
        self.http_scope = Some(scope);
        self
    }

    /// Push a driver-resumed reload or retry action to the front of the engine queue.
    pub(crate) fn enqueue_front(&mut self, action: DashAction) {
        self.queue.push_front(action);
    }

    fn has_pending_retry(&self) -> bool {
        !self.primary.schedule.missing_attempts.is_empty()
            || self
                .audio
                .as_ref()
                .is_some_and(|a| !a.schedule.missing_attempts.is_empty())
    }

    pub(super) fn has_queued_media(&self) -> bool {
        self.queue.iter().any(|action| {
            matches!(
                action,
                DashAction::FetchInit { .. } | DashAction::FetchSegment { .. }
            )
        })
    }

    fn accepted_probe(&self) -> Option<&switch::LayerProbe> {
        match &self.pending_layer {
            Some(switch::PendingLayer::Probing(probe)) if probe.is_accepted() => Some(probe),
            _ => None,
        }
    }

    #[inline]
    pub fn segments_skipped(&self) -> u64 {
        self.segments_skipped
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.accepted_probe()
            .and_then(|p| p.demux().file_info())
            .or_else(|| self.primary.demux.file_info())
    }

    pub fn combined_file_info(&self) -> Option<Mp4FileInfo> {
        match (
            self.file_info(),
            self.audio.as_ref().and_then(|a| a.demux.file_info()),
        ) {
            (Some(p), Some(a)) => {
                let mut merged = p.clone();
                if merged.video_codec.is_none() {
                    merged.video_codec = a.video_codec;
                    merged.video_track_id = a.video_track_id;
                    merged.width = a.width;
                    merged.height = a.height;
                }
                if merged.audio_codec.is_none() {
                    merged.audio_codec = a.audio_codec;
                    merged.audio_track_id = a.audio_track_id;
                    merged.sample_rate = a.sample_rate;
                    merged.channels = a.channels;
                }
                merged.is_fragmented |= a.is_fragmented;
                Some(merged)
            }
            (Some(p), None) => Some(p.clone()),
            (None, Some(a)) => Some(a.clone()),
            (None, None) => None,
        }
    }

    #[inline]
    pub fn manifests_fetched(&self) -> u64 {
        self.manifests_fetched
    }

    #[inline]
    pub fn segments_fetched(&self) -> u64 {
        self.segments_fetched
    }

    #[inline]
    pub fn chunks_received(&self) -> u64 {
        self.chunks_received
            .saturating_add(self.accepted_probe().map_or(0, |p| p.chunks_received))
    }

    #[inline]
    pub fn boxes_received(&self) -> u64 {
        self.primary
            .demux
            .boxes_received()
            .saturating_add(
                self.accepted_probe()
                    .map_or(0, |p| p.demux().boxes_received()),
            )
            .saturating_add(self.audio.as_ref().map_or(0, |a| a.demux.boxes_received()))
    }

    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.primary
            .demux
            .frames_emitted()
            .saturating_add(
                self.accepted_probe()
                    .map_or(0, |p| p.demux().frames_emitted()),
            )
            .saturating_add(self.audio.as_ref().map_or(0, |a| a.demux.frames_emitted()))
    }

    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.primary
            .demux
            .bytes_received()
            .saturating_add(
                self.accepted_probe()
                    .map_or(0, |p| p.demux().bytes_received()),
            )
            .saturating_add(self.audio.as_ref().map_or(0, |a| a.demux.bytes_received()))
    }

    #[inline]
    pub fn manifest_url(&self) -> Option<&Url> {
        self.manifest_url.as_ref()
    }

    /// Parse and validate a fetched `.mpd` XML document at an explicit `now_unix_ms` timestamp,
    /// populating the engine's action queue without popping the first action.
    pub fn schedule_manifest_at(
        &mut self,
        fetched_url: &Url,
        body: &str,
        now_unix_ms: i64,
    ) -> DashClientResult<()> {
        self.manifests_fetched += 1;
        let mpd = parse_mpd(body).ctx(DashClientError::DashFormat, |e| {
            frame!(
                "dash.parse_mpd",
                fetch = self.manifests_fetched,
                bytes = body.len()
            )
            .with_reason(e.diagnostic())
        })?;
        if self.purpose.requires_static_manifest() && mpd.mpd_type == MpdType::Dynamic {
            return Err(DashClientError::InvalidManifest(
                ManifestError::DynamicRecording,
            ));
        }
        // Only durations used as linear media/scheduler offsets require a fixed timebase.
        for (attribute, duration) in [
            (
                "MPD@mediaPresentationDuration",
                mpd.media_presentation_duration,
            ),
            ("MPD@minimumUpdatePeriod", mpd.minimum_update_period),
            ("MPD@timeShiftBufferDepth", mpd.time_shift_buffer_depth),
        ]
        .into_iter()
        .chain(mpd.periods.iter().flat_map(|period| {
            [
                ("Period@start", period.start),
                ("Period@duration", period.duration),
            ]
        })) {
            if duration.is_some_and(|d| d.as_secs_f64().is_none()) {
                return Err(DashClientError::CalendarDuration { attribute });
            }
        }
        let prev_gen = self.period_generation;
        let prev_skipped = self.segments_skipped;
        if let switch::LayerUpdate::Retain(rejection) =
            self.try_pending_layer(fetched_url, &mpd, now_unix_ms)?
        {
            let refresh =
                self.validate_mpd_for_layer(&mpd, now_unix_ms, self.preferred_layer.as_deref())?;
            self.validate_layer_urls(fetched_url, &mpd, self.preferred_layer.as_deref())?;
            self.apply_period_refresh(&mpd, refresh)?;
            if self.manifest_url.is_none() {
                self.manifest_url = Some(fetched_url.clone());
            }
            self.schedule_mpd(fetched_url, &mpd, now_unix_ms)?;
            // Only a successful fallback consumes the candidate error. Otherwise
            // the caller already has the failure for the active representation.
            if let Some(error) = rejection {
                self.layer_failures.record("dash.refresh", &error);
            }
        }
        let period_changed = self.period_generation != prev_gen;
        let skipped_more = self.segments_skipped > prev_skipped;
        self.retry_pending_layer_on_manifest(
            fetched_url,
            &mpd,
            now_unix_ms,
            period_changed,
            skipped_more,
        )?;
        self.last_mpd = Some((fetched_url.clone(), mpd, now_unix_ms));
        Ok(())
    }

    /// Pop the next scheduled [`DashAction`], advancing across multi-Period MPDs using the shared
    /// whole-manifest cumulative segment budget and propagating any scheduling errors to callers.
    pub fn next_action(&mut self) -> DashClientResult<DashAction> {
        if let Some(probe) = self
            .pending_layer
            .as_mut()
            .and_then(switch::PendingLayer::probe)
        {
            return Ok(probe.next_action());
        }
        if let Some(next) = self.queue.pop_front() {
            return Ok(next);
        }
        if let Some((url, mpd, now_ms)) = self.last_mpd.clone() {
            while self.can_advance(mpd.periods.len()) {
                self.advance_to_period(&mpd, self.active_period_idx + 1, None)?;
                self.schedule_current_period(&url, &mpd, now_ms)?;
                self.retry_layer_on_period_advance(&url)?;
                if let Some(next) = self.queue.pop_front() {
                    return Ok(next);
                }
            }
        }
        if self.has_pending_retry()
            && let Some(url) = &self.manifest_url
        {
            return Ok(DashAction::WaitThenReload {
                delay: MISSING_RETRY_DELAY,
                url: url.clone(),
            });
        }
        if self.static_seen {
            return Ok(DashAction::Finished);
        }
        Ok(match &self.manifest_url {
            Some(url) => DashAction::WaitThenReload {
                delay: self.reload_delay,
                url: url.clone(),
            },
            None => DashAction::Finished,
        })
    }

    pub fn note_init_fetched(&mut self, role: DashTrackRole, url: &Url) {
        if role == DashTrackRole::Primary
            && let Some(probe) = self
                .pending_layer
                .as_mut()
                .and_then(switch::PendingLayer::probe)
        {
            let audio_demux = self.audio.as_ref().map(|a| &a.demux);
            probe.note_init_fetched(url, &self.primary.demux, audio_demux);
            return;
        }
        if let Some(track) = self.track_mut(role) {
            track.response_progress = None;
            track.schedule.committed_init_url = Some(url.clone());
        }
        if let Some(audio) = &mut self.audio
            && self.primary.schedule.committed_init_url.is_some()
            && audio.schedule.committed_init_url.is_some()
        {
            self.primary.demux.pair_timelines(&mut audio.demux);
        }
    }

    pub fn note_segment_fetched(
        &mut self,
        role: DashTrackRole,
        number: u64,
    ) -> DashClientResult<()> {
        if role == DashTrackRole::Primary {
            if self.reject_uncommitted_probe()? {
                return Ok(());
            }
            self.commit_accepted_probe(number);
        }
        self.segments_fetched += 1;
        if let Some(track) = self.track_mut(role) {
            if let Some(progress) = track.response_progress.take() {
                track.schedule.progress = progress;
            }
            track.schedule.period_delivered = true;
            track.schedule.missing_attempts.remove(&number);
            track.schedule.mark_segment_consumed(number);
        }
        if role == DashTrackRole::Primary {
            self.retry_layer_after_progress()?;
        }
        Ok(())
    }

    /// Record a missing segment (`404` or empty body) and enqueue retry/recovery inside [`DashPullEngine`].
    pub fn schedule_missing_segment(
        &mut self,
        role: DashTrackRole,
        number: u64,
    ) -> DashClientResult<()> {
        if role == DashTrackRole::Primary && self.reject_uncommitted_probe()? {
            return Ok(());
        }
        let require_complete = self.require_complete;
        let attempts = if let Some(track) = self.track_mut(role) {
            track.response_progress = None;
            let count = track.schedule.missing_attempts.entry(number).or_insert(0);
            *count = count.saturating_add(1);
            let cur = *count;
            if cur >= 2 && !require_complete {
                track.schedule.missing_attempts.remove(&number);
                track.schedule.mark_segment_consumed(number);
                track.schedule.awaiting_video_keyframe = role == DashTrackRole::Primary
                    && track
                        .demux
                        .file_info()
                        .is_none_or(|i| i.video_codec.is_some());
            }
            cur
        } else {
            2
        };

        if attempts < 2 {
            self.queue.clear();
            if let Some(url) = self.manifest_url.clone() {
                self.queue.push_front(DashAction::WaitThenReload {
                    delay: MISSING_RETRY_DELAY,
                    url,
                });
            }
            return Ok(());
        }

        if require_complete {
            self.queue.clear();
            return Err(DashClientError::MissingSegment { number });
        }

        self.segments_skipped += 1;
        if self.static_seen {
            let prev_gen = self.period_generation;
            if let Some((url, mpd, now_ms)) = self.last_mpd.clone() {
                self.schedule_mpd(&url, &mpd, now_ms)?;
                if role == DashTrackRole::Primary || self.period_generation != prev_gen {
                    self.retry_layer_after_progress()?;
                }
                return Ok(());
            }
            self.queue.clear();
            if role == DashTrackRole::Primary {
                self.retry_layer_after_progress()?;
            }
            return Ok(());
        }

        self.queue.clear();
        let delay = self.reload_delay.max(MISSING_RETRY_DELAY);
        if let Some(url) = self.manifest_url.clone() {
            self.queue
                .push_front(DashAction::WaitThenReload { delay, url });
        }
        if role == DashTrackRole::Primary || self.primary.schedule.period_complete {
            self.retry_layer_after_progress()?;
        }
        Ok(())
    }

    pub(crate) fn track_input(&mut self, role: DashTrackRole, chunked: bool) -> TrackInput<'_> {
        if role == DashTrackRole::Primary
            && let Some(probe) = self
                .pending_layer
                .as_mut()
                .and_then(switch::PendingLayer::probe)
        {
            return probe.input(self.require_complete, &mut self.sequencer, chunked);
        }
        let track = match role {
            DashTrackRole::Primary => &mut self.primary,
            DashTrackRole::Audio => self
                .audio
                .as_mut()
                .expect("only selected audio tracks have scheduled requests"),
        };
        let progress = track.response_progress.insert(track.schedule.progress);
        TrackInput {
            primary: role == DashTrackRole::Primary,
            require_complete: self.require_complete,
            continuation: SegmentContinuation::resume_at(
                progress,
                track.schedule.timestamp_shift_ns,
            ),
            demux: &mut track.demux,
            sequencer: &mut self.sequencer,
            awaiting_video_keyframe: &mut track.schedule.awaiting_video_keyframe,
            chunk_counter: chunked.then_some(&mut self.chunks_received),
        }
    }

    pub fn finish_eof(&self) -> DashClientResult<()> {
        self.check_pending_segments()?;
        self.primary.demux.finish_eof()?;
        if let Some(ref audio) = self.audio {
            audio.demux.finish_eof()?;
        }
        Ok(())
    }

    fn track_mut(&mut self, role: DashTrackRole) -> Option<&mut DashTrackState> {
        match role {
            DashTrackRole::Primary => Some(&mut self.primary),
            DashTrackRole::Audio => self.audio.as_mut(),
        }
    }

    fn outstanding(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        std::iter::once(&self.primary)
            .chain(self.audio.iter())
            .filter_map(|track| track.schedule.outstanding())
    }

    fn check_pending_segments(&self) -> DashClientResult<()> {
        if self.require_complete
            && let Some((number, _)) = self.outstanding().min()
        {
            return Err(DashClientError::MissingSegment { number });
        }
        Ok(())
    }

    fn schedule_mpd(
        &mut self,
        fetched_url: &Url,
        mpd: &Mpd,
        now_unix_ms: i64,
    ) -> DashClientResult<()> {
        self.static_seen = mpd.mpd_type != MpdType::Dynamic;
        self.mpd_remaining_budget = MAX_MANIFEST_EXPANDED_SEGMENTS;

        loop {
            self.schedule_current_period(fetched_url, mpd, now_unix_ms)?;
            if !self.queue.is_empty() || !self.can_advance(mpd.periods.len()) {
                break;
            }
            // Current period has 0 unconsumed segments and a subsequent Period is present in the MPD.
            self.advance_to_period(mpd, self.active_period_idx + 1, None)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
