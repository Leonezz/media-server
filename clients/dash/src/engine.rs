//! Sans-I/O MPEG-DASH & LL-DASH CTE pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use client_utils::tap::TapSequencer;
use dash_formats::{mpd::Mpd, parser::parse_mpd, types::MpdType};
use httpfmp4_client::{engine::HttpFmp4DemuxEngine, segmented::TrackInput};
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use url::Url;

use crate::errors::{DashClientError, DashClientResult};

mod plan;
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

#[derive(Debug, Clone, PartialEq, Eq)]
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

struct DashTrackState {
    demux: HttpFmp4DemuxEngine,
    schedule: TrackSchedule,
}

impl DashTrackState {
    fn new(demux_config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            demux: HttpFmp4DemuxEngine::new(demux_config),
            schedule: TrackSchedule::default(),
        }
    }
}

/// Only the bounded scheduling state participates in a static layer switch.
/// The demuxer and buffered samples stay owned by the active track.
#[derive(Clone, Default)]
struct TrackSchedule {
    committed_init_url: Option<Url>,
    consumed_segments: HashSet<u64>,
    last_consumed_number: Option<u64>,
    next_expected_number: Option<u64>,
    // The queue contains only the currently fetchable subset.
    declared_through: Option<u64>,
    covers_period: bool,
    representation: Option<String>,
    missing_attempts: HashMap<u64, u8>,
    initial_sync_done: bool,
    awaiting_video_keyframe: bool,
}

impl TrackSchedule {
    /// First outstanding number and count, including requests not yet issued.
    fn outstanding(&self) -> Option<(u64, u64)> {
        let first = self.next_expected_number?;
        let last = self.declared_through?;
        if first > last || self.last_consumed_number == Some(u64::MAX) {
            return None;
        }
        Some((first, (last - first).saturating_add(1)))
    }

    fn reset_for_new_period(&mut self) {
        self.awaiting_video_keyframe |= self.outstanding().is_some();
        self.committed_init_url = None;
        self.consumed_segments.clear();
        self.last_consumed_number = None;
        self.next_expected_number = None;
        self.declared_through = None;
        self.covers_period = false;
        self.representation = None;
        self.missing_attempts.clear();
        // An empty Period (or its init alone) does not finish initial sync.
    }

    fn mark_segment_consumed(&mut self, number: u64) {
        self.consumed_segments.insert(number);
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
    require_complete: bool,
    demux_config: Fmp4StreamDemuxConfig,
    sequencer: TapSequencer,

    primary: DashTrackState,
    audio: Option<DashTrackState>,

    manifest_url: Option<Url>,
    last_mpd: Option<(Url, Mpd, i64)>,
    active_period_idx: usize,
    active_period_id: Option<String>,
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
        Self {
            mode,
            preferred_layer,
            require_complete: false,
            demux_config: demux_config.clone(),
            sequencer: TapSequencer::new(),
            primary: DashTrackState::new(demux_config),
            audio: None,
            manifest_url: None,
            last_mpd: None,
            active_period_idx: 0,
            active_period_id: None,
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

    #[inline]
    pub fn segments_skipped(&self) -> u64 {
        self.segments_skipped
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.primary.demux.file_info()
    }

    pub fn combined_file_info(&self) -> Option<Mp4FileInfo> {
        match (
            self.primary.demux.file_info(),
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
    }

    #[inline]
    pub fn boxes_received(&self) -> u64 {
        self.primary.demux.boxes_received()
            + self.audio.as_ref().map_or(0, |a| a.demux.boxes_received())
    }

    #[inline]
    pub fn frames_emitted(&self) -> u64 {
        self.primary.demux.frames_emitted()
            + self.audio.as_ref().map_or(0, |a| a.demux.frames_emitted())
    }

    #[inline]
    pub fn bytes_received(&self) -> u64 {
        self.primary.demux.bytes_received()
            + self.audio.as_ref().map_or(0, |a| a.demux.bytes_received())
    }

    #[inline]
    pub fn manifest_url(&self) -> Option<&Url> {
        self.manifest_url.as_ref()
    }

    /// Update the preferred Representation ID / layer (`ClientControl::SelectLayer`).
    /// Validates candidate static MPD plans against the whole-manifest cumulative segment budget
    /// before replacing the active layer or action queue.
    pub fn set_preferred_layer(&mut self, layer: Option<String>) -> DashClientResult<bool> {
        let normalized = layer.filter(|s| !s.is_empty());
        if self.preferred_layer == normalized {
            return Ok(false);
        }
        // A layer change can interrupt the driver's sleep. Preserve exactly
        // the remaining retry delay, including a shared audio track's retry.
        if self.has_pending_retry()
            && matches!(self.queue.front(), Some(DashAction::WaitThenReload { .. }))
        {
            if self.static_seen
                && let Some((_, mpd, now_ms)) = &self.last_mpd
            {
                self.validate_mpd_for_layer(mpd, *now_ms, normalized.as_deref())?;
            }
            self.preferred_layer = normalized;
            self.primary.schedule.committed_init_url = None;
            return Ok(true);
        }
        if self.static_seen
            && let Some((url, mpd, now_ms)) = self.last_mpd.clone()
        {
            self.validate_mpd_for_layer(&mpd, now_ms, normalized.as_deref())?;

            let prev_layer = std::mem::replace(&mut self.preferred_layer, normalized);
            let prev_primary = self.primary.schedule.clone();
            let prev_audio = self.audio.as_ref().map(|track| track.schedule.clone());
            let prev_skipped = self.segments_skipped;
            let prev_delay = self.reload_delay;
            self.primary.schedule.committed_init_url = None;
            let prev_queue = std::mem::take(&mut self.queue);
            let prev_period_idx = self.active_period_idx;
            let prev_period_id = self.active_period_id.clone();
            let prev_budget = self.mpd_remaining_budget;

            if let Err(err) = self.schedule_mpd(&url, &mpd, now_ms, None) {
                self.preferred_layer = prev_layer;
                self.primary.schedule = prev_primary;
                if let Some(track) = &mut self.audio {
                    if let Some(schedule) = prev_audio {
                        track.schedule = schedule;
                    } else {
                        self.audio = None;
                    }
                }
                self.segments_skipped = prev_skipped;
                self.reload_delay = prev_delay;
                self.queue = prev_queue;
                self.active_period_idx = prev_period_idx;
                self.active_period_id = prev_period_id;
                self.mpd_remaining_budget = prev_budget;
                return Err(err);
            }
            return Ok(true);
        }
        if let Some(ref url) = self.manifest_url {
            self.preferred_layer = normalized;
            self.primary.schedule.committed_init_url = None;
            self.queue.clear();
            self.queue.push_back(DashAction::FetchManifest(url.clone()));
            return Ok(true);
        }
        self.preferred_layer = normalized;
        Ok(false)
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
        let mpd = parse_mpd(body)?;
        let join =
            self.validate_mpd_for_layer(&mpd, now_unix_ms, self.preferred_layer.as_deref())?;
        if self.manifest_url.is_none() {
            self.manifest_url = Some(fetched_url.clone());
        }
        self.schedule_mpd(fetched_url, &mpd, now_unix_ms, join)?;
        self.last_mpd = Some((fetched_url.clone(), mpd, now_unix_ms));
        Ok(())
    }

    /// Pop the next scheduled [`DashAction`], advancing across multi-Period MPDs using the shared
    /// whole-manifest cumulative segment budget and propagating any scheduling errors to callers.
    pub fn next_action(&mut self) -> DashClientResult<DashAction> {
        if let Some(next) = self.queue.pop_front() {
            return Ok(next);
        }
        if let Some((url, mpd, now_ms)) = self.last_mpd.clone() {
            while self.can_advance(&mpd, now_ms) {
                self.advance_to_period(&mpd, self.active_period_idx + 1)?;
                let mut budget = self.mpd_remaining_budget;
                let res = self.schedule_current_period(&url, &mpd, now_ms, &mut budget);
                self.mpd_remaining_budget = budget;
                res?;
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
        if let Some(track) = self.track_mut(role) {
            track.schedule.committed_init_url = Some(url.clone());
        }
    }

    pub fn note_segment_fetched(&mut self, role: DashTrackRole, number: u64) {
        self.segments_fetched += 1;
        if let Some(track) = self.track_mut(role) {
            track.schedule.missing_attempts.remove(&number);
            track.schedule.mark_segment_consumed(number);
        }
    }

    /// Record a missing segment (`404` or empty body) and enqueue retry/recovery inside [`DashPullEngine`].
    pub fn schedule_missing_segment(
        &mut self,
        role: DashTrackRole,
        number: u64,
    ) -> DashClientResult<()> {
        let require_complete = self.require_complete;
        let attempts = if let Some(track) = self.track_mut(role) {
            let count = track.schedule.missing_attempts.entry(number).or_insert(0);
            *count = count.saturating_add(1);
            let cur = *count;
            if cur >= 2 && !require_complete {
                track.schedule.missing_attempts.remove(&number);
                track.schedule.mark_segment_consumed(number);
                track.schedule.awaiting_video_keyframe = track
                    .demux
                    .file_info()
                    .is_some_and(|i| i.video_codec.is_some());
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
            if let Some((url, mpd, now_ms)) = self.last_mpd.clone() {
                self.schedule_mpd(&url, &mpd, now_ms, None)?;
                return Ok(());
            }
            self.queue.clear();
            return Ok(());
        }

        self.queue.clear();
        let delay = self.reload_delay.max(MISSING_RETRY_DELAY);
        if let Some(url) = self.manifest_url.clone() {
            self.queue
                .push_front(DashAction::WaitThenReload { delay, url });
        }
        Ok(())
    }

    pub(crate) fn track_input(&mut self, role: DashTrackRole, chunked: bool) -> TrackInput<'_> {
        let track = match role {
            DashTrackRole::Primary => &mut self.primary,
            DashTrackRole::Audio => self
                .audio
                .as_mut()
                .expect("only selected audio tracks have scheduled requests"),
        };
        TrackInput {
            primary: role == DashTrackRole::Primary,
            require_complete: self.require_complete,
            continuation: httpfmp4_client::segmented::SegmentContinuation::Fresh,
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

    fn can_advance(&self, mpd: &Mpd, now_ms: i64) -> bool {
        self.active_period_idx + 1 < mpd.periods.len()
            && timeline::period_closed(mpd, self.active_period_idx, now_ms)
            && (self.static_seen
                || (self.primary.schedule.covers_period
                    && self
                        .audio
                        .as_ref()
                        .is_none_or(|track| track.schedule.covers_period)))
            && !self.has_pending_retry()
    }

    fn advance_to_period(&mut self, mpd: &Mpd, next_idx: usize) -> DashClientResult<()> {
        // A sliding MPD can evict an entire Period during a reload. Settle
        // both tracks before a new Period can reuse their segment numbers.
        self.check_pending_segments()?;
        self.segments_skipped = self
            .outstanding()
            .fold(self.segments_skipped, |sum, (_, count)| {
                sum.saturating_add(count)
            });
        self.active_period_idx = next_idx;
        self.active_period_id = mpd.periods.get(next_idx).and_then(|p| p.id.clone());
        self.primary.schedule.reset_for_new_period();
        if let Some(ref mut audio) = self.audio {
            audio.schedule.reset_for_new_period();
        }
        Ok(())
    }

    fn sync_active_period(&mut self, mpd: &Mpd, join: Option<usize>) -> DashClientResult<()> {
        if mpd.periods.is_empty() {
            return Err(DashClientError::EmptyManifest);
        }
        let Some((_, previous, _)) = &self.last_mpd else {
            self.active_period_idx = join.unwrap_or(0);
            self.active_period_id = mpd.periods[self.active_period_idx].id.clone();
            return Ok(());
        };
        let found = if let Some(id) = &self.active_period_id {
            mpd.periods.iter().position(|p| p.id.as_ref() == Some(id))
        } else {
            let start = timeline::effective_period_start_secs(previous, self.active_period_idx);
            mpd.periods.iter().enumerate().position(|(idx, p)| {
                p.id.is_none() && timeline::effective_period_start_secs(mpd, idx) == start
            })
        };
        if let Some(idx) = found
            && join.is_none_or(|desired| desired == idx)
        {
            self.active_period_idx = idx;
            return Ok(());
        }
        self.advance_to_period(mpd, join.unwrap_or(0))
    }

    fn schedule_mpd(
        &mut self,
        fetched_url: &Url,
        mpd: &Mpd,
        now_unix_ms: i64,
        join: Option<usize>,
    ) -> DashClientResult<()> {
        self.queue.clear();
        self.static_seen = mpd.mpd_type != MpdType::Dynamic;
        self.sync_active_period(mpd, join)?;
        let mut remaining_budget = MAX_MANIFEST_EXPANDED_SEGMENTS;

        loop {
            let res =
                self.schedule_current_period(fetched_url, mpd, now_unix_ms, &mut remaining_budget);
            self.mpd_remaining_budget = remaining_budget;
            res?;
            if !self.queue.is_empty() || !self.can_advance(mpd, now_unix_ms) {
                break;
            }
            // Current period has 0 unconsumed segments and a subsequent Period is present in the MPD.
            self.advance_to_period(mpd, self.active_period_idx + 1)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
