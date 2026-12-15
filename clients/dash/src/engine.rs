//! Sans-I/O MPEG-DASH & LL-DASH CTE pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::DateTime;
use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapSequencer, WireTap},
};
use dash_formats::{
    mpd::Mpd,
    parser::parse_mpd,
    types::{AdaptationSet, ContentType, MpdType, Period, Representation, SegmentTemplate},
};
use httpfmp4_client::engine::HttpFmp4DemuxEngine;
use media_core::MediaFrame;
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use url::Url;

use crate::errors::{DashClientError, DashClientResult};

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

impl DashAction {
    #[inline]
    pub fn role(&self) -> Option<DashTrackRole> {
        match self {
            Self::FetchInit { role, .. } | Self::FetchSegment { role, .. } => Some(*role),
            Self::FetchManifest(_) | Self::WaitThenReload { .. } | Self::Finished => None,
        }
    }
}

struct DashTrackState {
    demux: HttpFmp4DemuxEngine,
    committed_init_url: Option<Url>,
    consumed_segments: HashSet<u64>,
    last_consumed_number: Option<u64>,
    next_expected_number: Option<u64>,
    missing_attempts: HashMap<u64, u8>,
    initial_sync_done: bool,
    awaiting_video_keyframe: bool,
}

impl DashTrackState {
    fn new(demux_config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            demux: HttpFmp4DemuxEngine::new(demux_config),
            committed_init_url: None,
            consumed_segments: HashSet::new(),
            last_consumed_number: None,
            next_expected_number: None,
            missing_attempts: HashMap::new(),
            initial_sync_done: false,
            awaiting_video_keyframe: false,
        }
    }

    fn reset_for_new_period(&mut self) {
        self.committed_init_url = None;
        self.consumed_segments.clear();
        self.last_consumed_number = None;
        self.next_expected_number = None;
        self.missing_attempts.clear();
        self.initial_sync_done = false;
        self.awaiting_video_keyframe = false;
    }

    fn mark_segment_consumed(&mut self, number: u64) {
        self.consumed_segments.insert(number);
        self.last_consumed_number =
            Some(self.last_consumed_number.map_or(number, |p| p.max(number)));
        let next = number.saturating_add(1);
        self.next_expected_number = Some(self.next_expected_number.map_or(next, |p| p.max(next)));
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
    layer_generation: u64,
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
            layer_generation: 0,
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

    #[inline]
    pub fn layer_generation(&self) -> u64 {
        self.layer_generation
    }

    /// Push a driver-resumed reload or retry action to the front of the engine queue.
    pub fn enqueue_front(&mut self, action: DashAction) {
        self.queue.push_front(action);
    }

    fn has_pending_retry(&self) -> bool {
        !self.primary.missing_attempts.is_empty()
            || self
                .audio
                .as_ref()
                .is_some_and(|a| !a.missing_attempts.is_empty())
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

    #[inline]
    pub fn is_at_box_boundary(&self, role: DashTrackRole) -> bool {
        match role {
            DashTrackRole::Primary => self.primary.demux.is_at_box_boundary(),
            DashTrackRole::Audio => self
                .audio
                .as_ref()
                .is_none_or(|a| a.demux.is_at_box_boundary()),
        }
    }

    /// Returns `(init_boxes_received, fragments_received, media_samples_received)` for `role`.
    #[inline]
    pub fn track_content_counters(&self, role: DashTrackRole) -> (u64, u64, u64) {
        let track = match role {
            DashTrackRole::Primary => Some(&self.primary),
            DashTrackRole::Audio => self.audio.as_ref(),
        };
        match track {
            Some(t) => (
                t.demux.init_boxes_received(),
                t.demux.fragments_received(),
                t.demux.media_samples_received(),
            ),
            None => (0, 0, 0),
        }
    }

    /// Update the preferred Representation ID / layer (`ClientControl::SelectLayer`).
    /// Validates candidate static MPD plans against the whole-manifest cumulative segment budget
    /// before replacing the active layer or action queue.
    pub fn set_preferred_layer(&mut self, layer: Option<String>) -> DashClientResult<bool> {
        let normalized = layer.filter(|s| !s.is_empty());
        if self.preferred_layer == normalized {
            return Ok(false);
        }
        if self.static_seen
            && let Some((url, mpd, now_ms)) = self.last_mpd.clone()
        {
            self.validate_mpd_for_layer(&mpd, now_ms, normalized.as_deref())?;

            let prev_layer = std::mem::replace(&mut self.preferred_layer, normalized);
            let prev_init = self.primary.committed_init_url.take();
            let prev_missing = std::mem::take(&mut self.primary.missing_attempts);
            let prev_awaiting = self.primary.awaiting_video_keyframe;
            self.primary.awaiting_video_keyframe = false;
            let prev_queue = std::mem::take(&mut self.queue);
            let prev_period_idx = self.active_period_idx;
            let prev_period_id = self.active_period_id.clone();
            let prev_budget = self.mpd_remaining_budget;

            if let Err(err) = self.schedule_mpd(&url, &mpd, now_ms) {
                self.preferred_layer = prev_layer;
                self.primary.committed_init_url = prev_init;
                self.primary.missing_attempts = prev_missing;
                self.primary.awaiting_video_keyframe = prev_awaiting;
                self.queue = prev_queue;
                self.active_period_idx = prev_period_idx;
                self.active_period_id = prev_period_id;
                self.mpd_remaining_budget = prev_budget;
                return Err(err);
            }
            self.layer_generation = self.layer_generation.wrapping_add(1);
            return Ok(true);
        }
        if let Some(ref url) = self.manifest_url {
            self.preferred_layer = normalized;
            self.primary.committed_init_url = None;
            self.primary.missing_attempts.clear();
            self.primary.awaiting_video_keyframe = false;
            self.queue.clear();
            self.queue.push_back(DashAction::FetchManifest(url.clone()));
            self.layer_generation = self.layer_generation.wrapping_add(1);
            return Ok(true);
        }
        self.preferred_layer = normalized;
        Ok(false)
    }

    /// Parse a fetched `.mpd` XML document using the current system wall-clock time.
    pub fn ingest_manifest(
        &mut self,
        fetched_url: &Url,
        body: &str,
    ) -> DashClientResult<DashAction> {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        self.ingest_manifest_at(fetched_url, body, now_ms)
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
        self.validate_mpd_for_layer(&mpd, now_unix_ms, self.preferred_layer.as_deref())?;
        if self.manifest_url.is_none() {
            self.manifest_url = Some(fetched_url.clone());
        }
        self.last_mpd = Some((fetched_url.clone(), mpd.clone(), now_unix_ms));
        self.schedule_mpd(fetched_url, &mpd, now_unix_ms)
    }

    /// Parse a fetched `.mpd` XML document at an explicit wall-clock `now_unix_ms` timestamp
    /// (pure Sans-I/O entrypoint for deterministic live segment availability calculation).
    pub fn ingest_manifest_at(
        &mut self,
        fetched_url: &Url,
        body: &str,
        now_unix_ms: i64,
    ) -> DashClientResult<DashAction> {
        self.schedule_manifest_at(fetched_url, body, now_unix_ms)?;
        self.next_action()
    }

    /// Pop the next scheduled [`DashAction`], advancing across multi-Period MPDs using the shared
    /// whole-manifest cumulative segment budget and propagating any scheduling errors to callers.
    pub fn next_action(&mut self) -> DashClientResult<DashAction> {
        if let Some(next) = self.queue.pop_front() {
            return Ok(next);
        }
        if let Some((url, mpd, now_ms)) = self.last_mpd.clone() {
            while self.active_period_idx + 1 < mpd.periods.len() {
                self.advance_to_period(&mpd, self.active_period_idx + 1);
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

    pub fn note_init_fetched(&mut self, role: DashTrackRole, url: &Url, bytes_len: usize) {
        let _ = bytes_len;
        if let Some(track) = self.track_mut(role) {
            track.committed_init_url = Some(url.clone());
        }
    }

    pub fn note_segment_fetched(&mut self, role: DashTrackRole, number: u64) {
        self.segments_fetched += 1;
        if let Some(track) = self.track_mut(role) {
            track.missing_attempts.remove(&number);
            track.mark_segment_consumed(number);
        }
    }

    pub fn note_chunk_received(&mut self) {
        self.chunks_received += 1;
    }

    /// Record a missing segment (`404` or empty body) and enqueue retry/recovery inside [`DashPullEngine`].
    pub fn schedule_missing_segment(
        &mut self,
        role: DashTrackRole,
        number: u64,
    ) -> DashClientResult<()> {
        let require_complete = self.require_complete;
        let attempts = if let Some(track) = self.track_mut(role) {
            let count = track.missing_attempts.entry(number).or_insert(0);
            *count = count.saturating_add(1);
            let cur = *count;
            if cur >= 2 && !require_complete {
                track.missing_attempts.remove(&number);
                track.mark_segment_consumed(number);
                track.awaiting_video_keyframe = track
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
                self.schedule_mpd(&url, &mpd, now_ms)?;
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

    /// Recover gracefully when a segment returns HTTP `404` (or return
    /// [`DashClientError::MissingSegment`] when complete ordered delivery is required).
    pub fn handle_missing_segment(
        &mut self,
        role: DashTrackRole,
        number: u64,
    ) -> DashClientResult<DashAction> {
        self.schedule_missing_segment(role, number)?;
        self.next_action()
    }

    pub fn push_media_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> DashClientResult<()> {
        self.push_media_bytes_for(DashTrackRole::Primary, chunk, now, tap, out)
    }

    pub fn push_media_bytes_for<T: WireTap>(
        &mut self,
        role: DashTrackRole,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> DashClientResult<()> {
        let start_len = out.len();
        let track = match role {
            DashTrackRole::Primary => &mut self.primary,
            DashTrackRole::Audio => {
                let cfg = self.demux_config.clone();
                self.audio.get_or_insert_with(|| DashTrackState::new(cfg))
            }
        };
        track
            .demux
            .push_bytes_with_sequencer(chunk, now, &mut self.sequencer, tap, out)
            .map_err(map_httpfmp4_err)?;

        if track.awaiting_video_keyframe {
            if track
                .demux
                .file_info()
                .is_some_and(|i| i.video_codec.is_none())
            {
                track.awaiting_video_keyframe = false;
            } else {
                let mut write_idx = start_len;
                for read_idx in start_len..out.len() {
                    let keep = if track.awaiting_video_keyframe {
                        if out[read_idx].frame.is_video_key_frame() {
                            track.awaiting_video_keyframe = false;
                            true
                        } else {
                            out[read_idx].frame.is_sequence_header()
                                || matches!(out[read_idx].frame, MediaFrame::Metadata { .. })
                        }
                    } else {
                        true
                    };
                    if keep {
                        if write_idx != read_idx {
                            out.swap(write_idx, read_idx);
                        }
                        write_idx += 1;
                    }
                }
                out.truncate(write_idx);
            }
        }
        Ok(())
    }

    pub fn finish_eof(&self) -> DashClientResult<()> {
        if self.require_complete {
            for track in [Some(&self.primary), self.audio.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Some(&number) = track.missing_attempts.keys().min() {
                    return Err(DashClientError::MissingSegment { number });
                }
            }
        }
        self.primary.demux.finish_eof().map_err(map_httpfmp4_err)?;
        if let Some(ref audio) = self.audio {
            audio.demux.finish_eof().map_err(map_httpfmp4_err)?;
        }
        Ok(())
    }

    fn track_mut(&mut self, role: DashTrackRole) -> Option<&mut DashTrackState> {
        match role {
            DashTrackRole::Primary => Some(&mut self.primary),
            DashTrackRole::Audio => self.audio.as_mut(),
        }
    }

    fn advance_to_period(&mut self, mpd: &Mpd, next_idx: usize) {
        self.active_period_idx = next_idx;
        self.active_period_id = mpd.periods.get(next_idx).and_then(|p| p.id.clone());
        self.primary.reset_for_new_period();
        if let Some(ref mut audio) = self.audio {
            audio.reset_for_new_period();
        }
    }

    fn sync_active_period(&mut self, mpd: &Mpd) -> DashClientResult<()> {
        if mpd.periods.is_empty() {
            return Err(DashClientError::EmptyManifest);
        }
        if let Some(ref cur_id) = self.active_period_id {
            if let Some(found_idx) = mpd
                .periods
                .iter()
                .position(|p| p.id.as_deref() == Some(cur_id.as_str()))
            {
                self.active_period_idx = found_idx;
            } else {
                // Previous period was evicted from sliding-window dynamic MPD; reset to earliest period.
                self.advance_to_period(mpd, 0);
            }
        } else {
            if self.active_period_idx >= mpd.periods.len() {
                self.active_period_idx = 0;
            }
            self.active_period_id = mpd.periods[self.active_period_idx].id.clone();
        }
        Ok(())
    }

    /// Validate all Periods, selected AdaptationSets, `<SegmentTimeline>` entries, and checked
    /// arithmetic against [`MAX_MANIFEST_EXPANDED_SEGMENTS`] upfront before mutating engine state.
    fn validate_mpd_for_layer(
        &self,
        mpd: &Mpd,
        now_unix_ms: i64,
        preferred_layer: Option<&str>,
    ) -> DashClientResult<()> {
        if mpd.periods.is_empty() {
            return Err(DashClientError::EmptyManifest);
        }
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let mut remaining_budget = MAX_MANIFEST_EXPANDED_SEGMENTS;
        for (period_idx, period) in mpd.periods.iter().enumerate() {
            let (primary_aset, primary_rep, audio_pair) =
                select_representations_for(period, preferred_layer)?;
            let primary_tpl = primary_rep
                .segment_template
                .as_ref()
                .or(primary_aset.segment_template.as_ref())
                .ok_or(DashClientError::MissingSegmentTemplate)?;
            let _ =
                primary_tpl.resolve_initialization(&primary_rep.id, Some(primary_rep.bandwidth))?;
            let primary_ll = self.mode == DashPullMode::AutoLowLatency
                && is_live
                && primary_tpl.availability_time_complete == Some(false);
            let _ = expand_available_segments(
                mpd,
                period_idx,
                primary_tpl,
                primary_ll,
                None,
                now_unix_ms,
                &mut remaining_budget,
            )?;

            if let Some((audio_aset, audio_rep)) = audio_pair {
                let audio_tpl = audio_rep
                    .segment_template
                    .as_ref()
                    .or(audio_aset.segment_template.as_ref())
                    .ok_or(DashClientError::MissingSegmentTemplate)?;
                let _ =
                    audio_tpl.resolve_initialization(&audio_rep.id, Some(audio_rep.bandwidth))?;
                let audio_ll = self.mode == DashPullMode::AutoLowLatency
                    && is_live
                    && audio_tpl.availability_time_complete == Some(false);
                let _ = expand_available_segments(
                    mpd,
                    period_idx,
                    audio_tpl,
                    audio_ll,
                    None,
                    now_unix_ms,
                    &mut remaining_budget,
                )?;
            }
        }
        Ok(())
    }

    fn schedule_mpd(
        &mut self,
        fetched_url: &Url,
        mpd: &Mpd,
        now_unix_ms: i64,
    ) -> DashClientResult<()> {
        self.queue.clear();
        self.static_seen = mpd.mpd_type != MpdType::Dynamic;
        self.sync_active_period(mpd)?;
        let mut remaining_budget = MAX_MANIFEST_EXPANDED_SEGMENTS;

        loop {
            let res =
                self.schedule_current_period(fetched_url, mpd, now_unix_ms, &mut remaining_budget);
            self.mpd_remaining_budget = remaining_budget;
            res?;
            if !self.queue.is_empty() || self.active_period_idx + 1 >= mpd.periods.len() {
                break;
            }
            // Current period has 0 unconsumed segments and a subsequent Period is present in the MPD.
            self.advance_to_period(mpd, self.active_period_idx + 1);
        }
        Ok(())
    }

    fn schedule_current_period(
        &mut self,
        fetched_url: &Url,
        mpd: &Mpd,
        now_unix_ms: i64,
        remaining_budget: &mut usize,
    ) -> DashClientResult<()> {
        let is_live = mpd.mpd_type == MpdType::Dynamic;
        let require_complete = self.require_complete;
        let period_idx = self.active_period_idx;
        let period = mpd
            .periods
            .get(period_idx)
            .ok_or(DashClientError::EmptyManifest)?;

        let (primary_aset, primary_rep, audio_pair) =
            select_representations_for(period, self.preferred_layer.as_deref())?;
        if audio_pair.is_some() && self.audio.is_none() {
            self.audio = Some(DashTrackState::new(self.demux_config.clone()));
        }

        let mut newly_skipped = 0u64;
        let primary_res = plan_track_actions(
            DashTrackRole::Primary,
            self.mode,
            require_complete,
            &mut newly_skipped,
            &mut self.primary,
            fetched_url,
            mpd,
            period_idx,
            primary_aset,
            primary_rep,
            now_unix_ms,
            remaining_budget,
        );
        self.segments_skipped += newly_skipped;
        let primary_plan = primary_res?;

        let audio_plan = if let Some((audio_aset, audio_rep)) = audio_pair {
            let audio_state = self
                .audio
                .as_mut()
                .expect("audio state initialized when audio AdaptationSet is selected");
            let mut audio_skipped = 0u64;
            let audio_res = plan_track_actions(
                DashTrackRole::Audio,
                self.mode,
                require_complete,
                &mut audio_skipped,
                audio_state,
                fetched_url,
                mpd,
                period_idx,
                audio_aset,
                audio_rep,
                now_unix_ms,
                remaining_budget,
            );
            self.segments_skipped += audio_skipped;
            Some(audio_res?)
        } else {
            None
        };

        let any_ll_cte = primary_plan.ll_cte || audio_plan.as_ref().is_some_and(|plan| plan.ll_cte);
        let default_reload = if any_ll_cte {
            0.25
        } else {
            (primary_plan.target_seg_secs / 2.0).max(0.25)
        };
        let reload_secs = mpd
            .minimum_update_period
            .map(|d| d.as_secs_f64())
            .unwrap_or(default_reload)
            .max(MIN_RELOAD_FLOOR_SECS);
        self.reload_delay = Duration::from_secs_f64(reload_secs);

        // Queue any required `FetchInit` actions before media segments.
        if let Some(init_url) = primary_plan.init_url {
            self.queue.push_back(DashAction::FetchInit {
                role: DashTrackRole::Primary,
                url: init_url,
            });
        }
        if let Some(ref ap) = audio_plan
            && let Some(ref init_url) = ap.init_url
        {
            self.queue.push_back(DashAction::FetchInit {
                role: DashTrackRole::Audio,
                url: init_url.clone(),
            });
        }

        // Interleave non-CTE primary & audio segments in lockstep so A/V timestamps stay aligned,
        // then append any trailing CTE segment(s).
        match audio_plan {
            None => {
                for seg in primary_plan.segments {
                    self.queue.push_back(seg);
                }
            }
            Some(ap) => {
                let mut p_iter = primary_plan.segments.into_iter().peekable();
                let mut a_iter = ap.segments.into_iter().peekable();
                let mut trailing_cte = Vec::new();
                while p_iter.peek().is_some() || a_iter.peek().is_some() {
                    if let Some(seg) = p_iter.next() {
                        if matches!(seg, DashAction::FetchSegment { chunked: true, .. }) {
                            trailing_cte.push(seg);
                        } else {
                            self.queue.push_back(seg);
                        }
                    }
                    if let Some(seg) = a_iter.next() {
                        if matches!(seg, DashAction::FetchSegment { chunked: true, .. }) {
                            trailing_cte.push(seg);
                        } else {
                            self.queue.push_back(seg);
                        }
                    }
                }
                for seg in trailing_cte {
                    self.queue.push_back(seg);
                }
            }
        }

        let is_last_period = period_idx + 1 >= mpd.periods.len();
        if self.static_seen && is_last_period && !self.queue.is_empty() {
            self.queue.push_back(DashAction::Finished);
        } else if is_live
            && any_ll_cte
            && let Some(ref base_manifest) = self.manifest_url
            && self
                .queue
                .back()
                .is_some_and(|a| matches!(a, DashAction::FetchSegment { chunked: true, .. }))
        {
            // Once an active CTE segment completes at EOF, refresh the MPD once for the next msn.
            self.queue
                .push_back(DashAction::FetchManifest(base_manifest.clone()));
        }

        Ok(())
    }
}

#[allow(clippy::type_complexity)]
fn select_representations_for<'a>(
    period: &'a Period,
    preferred_layer: Option<&str>,
) -> DashClientResult<(
    &'a AdaptationSet,
    &'a Representation,
    Option<(&'a AdaptationSet, &'a Representation)>,
)> {
    let primary_aset = period
        .adaptation_sets
        .iter()
        .find(|a| !a.representations.is_empty() && (is_muxed_aset(a) || is_video_aset(a)))
        .or_else(|| {
            period
                .adaptation_sets
                .iter()
                .find(|a| !a.representations.is_empty() && is_audio_aset(a))
        })
        .or_else(|| {
            period
                .adaptation_sets
                .iter()
                .find(|a| !a.representations.is_empty())
        })
        .ok_or(DashClientError::EmptyManifest)?;

    let primary_rep = pick_representation(primary_aset, preferred_layer);

    let audio_pair = if !is_muxed_aset(primary_aset) && !is_pure_audio_aset(primary_aset) {
        period
            .adaptation_sets
            .iter()
            .find(|a| {
                !std::ptr::eq(*a, primary_aset) && !a.representations.is_empty() && is_audio_aset(a)
            })
            .map(|aset| (aset, pick_representation(aset, None)))
    } else {
        None
    };

    Ok((primary_aset, primary_rep, audio_pair))
}

struct TrackSchedulePlan {
    init_url: Option<Url>,
    segments: Vec<DashAction>,
    ll_cte: bool,
    target_seg_secs: f64,
}

#[allow(clippy::too_many_arguments)]
fn plan_track_actions(
    role: DashTrackRole,
    mode: DashPullMode,
    require_complete: bool,
    newly_skipped: &mut u64,
    track: &mut DashTrackState,
    fetched_url: &Url,
    mpd: &Mpd,
    period_idx: usize,
    aset: &AdaptationSet,
    rep: &Representation,
    now_unix_ms: i64,
    remaining_budget: &mut usize,
) -> DashClientResult<TrackSchedulePlan> {
    let is_live = mpd.mpd_type == MpdType::Dynamic;
    let period = &mpd.periods[period_idx];

    let mut base = fetched_url.clone();
    if let Some(ref b) = mpd.base_url {
        base = join_preserving_query(&base, b)?;
    }
    if let Some(ref b) = period.base_url {
        base = join_preserving_query(&base, b)?;
    }
    if let Some(ref b) = aset.base_url {
        base = join_preserving_query(&base, b)?;
    }
    if let Some(ref b) = rep.base_url {
        base = join_preserving_query(&base, b)?;
    }

    let tpl = rep
        .segment_template
        .as_ref()
        .or(aset.segment_template.as_ref())
        .ok_or(DashClientError::MissingSegmentTemplate)?;

    let init_url =
        if let Some(init_rel) = tpl.resolve_initialization(&rep.id, Some(rep.bandwidth))? {
            let resolved = join_preserving_query(&base, &init_rel)?;
            if track.committed_init_url.as_ref() != Some(&resolved) {
                Some(resolved)
            } else {
                None
            }
        } else {
            None
        };

    let ll_cte = mode == DashPullMode::AutoLowLatency
        && is_live
        && tpl.availability_time_complete == Some(false);

    let target_seg_secs = estimate_target_seg_secs(tpl);
    let mut available = expand_available_segments(
        mpd,
        period_idx,
        tpl,
        ll_cte,
        track.last_consumed_number,
        now_unix_ms,
        remaining_budget,
    )?;

    let has_video = track
        .demux
        .file_info()
        .is_some_and(|i| i.video_codec.is_some());

    if track.initial_sync_done {
        let mut evicted_failed: Vec<u64> = track
            .missing_attempts
            .keys()
            .copied()
            .filter(|&num| !available.iter().any(|&(n, _)| n == num))
            .collect();
        evicted_failed.sort_unstable();

        let gap_start = available.first().and_then(|&(min_msn, _)| {
            track.next_expected_number.map(|exp| {
                (
                    track
                        .last_consumed_number
                        .map_or(exp, |last| exp.max(last.saturating_add(1))),
                    min_msn,
                )
            })
        });

        if require_complete {
            let mut earliest_missing = evicted_failed.first().copied();
            if let Some((start, min_msn)) = gap_start
                && start < min_msn
            {
                let mut accounted_above: Vec<u64> = track
                    .consumed_segments
                    .iter()
                    .copied()
                    .filter(|&m| m >= start && m < min_msn)
                    .collect();
                accounted_above.sort_unstable();
                if (accounted_above.len() as u64) < (min_msn - start) {
                    let mut candidate = start;
                    for &acc in &accounted_above {
                        if acc == candidate {
                            candidate += 1;
                        } else if acc > candidate {
                            break;
                        }
                    }
                    earliest_missing =
                        Some(earliest_missing.map_or(candidate, |e| e.min(candidate)));
                }
            }
            if let Some(number) = earliest_missing {
                return Err(DashClientError::MissingSegment { number });
            }
        } else {
            for num in evicted_failed {
                track.missing_attempts.remove(&num);
                track.consumed_segments.insert(num);
                *newly_skipped += 1;
                track.awaiting_video_keyframe = has_video;
            }
            if let Some((start, min_msn)) = gap_start
                && start < min_msn
            {
                let accounted_in_gap = track
                    .consumed_segments
                    .iter()
                    .filter(|&&m| m >= start && m < min_msn)
                    .count() as u64;
                let skipped_in_gap = (min_msn - start).saturating_sub(accounted_in_gap);
                if skipped_in_gap > 0 {
                    *newly_skipped += skipped_in_gap;
                    track.awaiting_video_keyframe = has_video;
                }
                track.advance_consumed_watermark_to(min_msn - 1);
            }
        }
    }

    if let Some(&(min_msn, _)) = available.first() {
        track.consumed_segments.retain(|&num| num >= min_msn);
        track.missing_attempts.retain(|&num, _| num >= min_msn);
    }

    if is_live && !ll_cte && tpl.availability_time_complete == Some(false) {
        // In standard non-CTE mode, avoid blocking on the still-active trailing CTE segment.
        available.pop();
    }

    let start_idx = if !track.initial_sync_done && is_live {
        if ll_cte {
            available.len().saturating_sub(1)
        } else {
            available.len().saturating_sub(2)
        }
    } else {
        0
    };

    let mut segments = Vec::new();
    let last_idx = available.len().saturating_sub(1);
    for (offset, (number, seg_time)) in available[start_idx..].iter().enumerate() {
        let abs_idx = start_idx + offset;
        let is_newer = track.last_consumed_number.is_none_or(|last| *number > last);
        if is_newer
            && !track.consumed_segments.contains(number)
            && let Some(media_rel) =
                tpl.resolve_media(&rep.id, Some(rep.bandwidth), *number, *seg_time)?
        {
            track.next_expected_number.get_or_insert(*number);
            let seg_url = join_preserving_query(&base, &media_rel)?;
            let chunked = ll_cte && abs_idx == last_idx;
            segments.push(DashAction::FetchSegment {
                role,
                url: seg_url,
                number: *number,
                chunked,
            });
        }
    }

    if !available.is_empty() || !is_live {
        track.initial_sync_done = true;
    }
    Ok(TrackSchedulePlan {
        init_url,
        segments,
        ll_cte,
        target_seg_secs,
    })
}

fn is_muxed_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Muxed))
}

fn is_video_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Video))
        || a.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("video/"))
        || a.representations.iter().any(|r| {
            r.mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("video/"))
                || r.width.is_some()
                || r.height.is_some()
        })
}

fn is_audio_aset(a: &AdaptationSet) -> bool {
    matches!(a.content_type, Some(ContentType::Audio))
        || a.mime_type
            .as_deref()
            .is_some_and(|m| m.starts_with("audio/"))
        || a.representations.iter().any(|r| {
            r.mime_type
                .as_deref()
                .is_some_and(|m| m.starts_with("audio/"))
                || r.audio_sampling_rate.is_some()
        })
}

fn is_pure_audio_aset(a: &AdaptationSet) -> bool {
    is_audio_aset(a) && !is_video_aset(a) && !is_muxed_aset(a)
}

fn pick_representation<'a>(aset: &'a AdaptationSet, preferred: Option<&str>) -> &'a Representation {
    if let Some(wanted) = preferred {
        let needle = format!("layers/{wanted}/");
        aset.representations
            .iter()
            .find(|r| {
                r.id == wanted
                    || r.base_url
                        .as_deref()
                        .is_some_and(|u| u.contains(&needle) || u == wanted)
            })
            .or_else(|| aset.representations.iter().max_by_key(|r| r.bandwidth))
            .unwrap_or(&aset.representations[0])
    } else {
        aset.representations
            .iter()
            .max_by_key(|r| r.bandwidth)
            .unwrap_or(&aset.representations[0])
    }
}

fn estimate_target_seg_secs(tpl: &SegmentTemplate) -> f64 {
    let ts = tpl.timescale.max(1) as f64;
    if let Some(dur) = tpl.duration.filter(|&d| d > 0) {
        return ((dur as f64) / ts).max(0.1);
    }
    if let Some(last) = tpl.timeline.last().filter(|e| e.d > 0) {
        return ((last.d as f64) / ts).max(0.1);
    }
    2.0
}

fn effective_period_start_secs(mpd: &Mpd, period_idx: usize) -> f64 {
    let mut acc = 0.0f64;
    for (idx, p) in mpd.periods.iter().enumerate() {
        if let Some(start) = p.start {
            acc = start.as_secs_f64();
        }
        if idx == period_idx {
            return acc;
        }
        if let Some(dur) = p.duration {
            acc += dur.as_secs_f64();
        }
    }
    acc
}

fn period_bound_duration_secs(mpd: &Mpd, period_idx: usize) -> Option<f64> {
    let period = mpd.periods.get(period_idx)?;
    if let Some(dur) = period.duration {
        return Some(dur.as_secs_f64());
    }
    let start_secs = effective_period_start_secs(mpd, period_idx);
    if let Some(next_p) = mpd.periods.get(period_idx + 1)
        && let Some(next_start) = next_p.start
    {
        let diff = next_start.as_secs_f64() - start_secs;
        if diff > 0.0 {
            return Some(diff);
        }
    }
    if let Some(total) = mpd.media_presentation_duration {
        let diff = total.as_secs_f64() - start_secs;
        if diff > 0.0 {
            return Some(diff);
        }
    }
    None
}

fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn live_period_elapsed_secs(
    mpd: &Mpd,
    period_idx: usize,
    tpl: &SegmentTemplate,
    ll_cte: bool,
    now_unix_ms: i64,
) -> Option<f64> {
    let ast_ms = mpd
        .availability_start_time
        .as_deref()
        .and_then(parse_rfc3339_ms)?;
    let ref_ms = if now_unix_ms > 0 {
        now_unix_ms
    } else {
        mpd.publish_time
            .as_deref()
            .and_then(parse_rfc3339_ms)
            .unwrap_or(ast_ms)
    };
    let period_start = effective_period_start_secs(mpd, period_idx);
    let ato = if ll_cte {
        tpl.availability_time_offset.unwrap_or(0.0).max(0.0)
    } else {
        0.0
    };
    let elapsed = ((ref_ms - ast_ms) as f64) / 1000.0 - period_start + ato;
    Some(elapsed)
}

const TWO_POW_64_F64: f64 = 18_446_744_073_709_551_616.0;

fn checked_secs_to_ticks_floor(secs: f64, timescale: u64) -> DashClientResult<u64> {
    if !secs.is_finite() || secs <= 0.0 {
        return Ok(0);
    }
    let prod = (secs * (timescale as f64)).floor();
    if !prod.is_finite() || prod >= TWO_POW_64_F64 {
        return Err(DashClientError::InvalidManifest(
            "DASH segment timeline tick conversion overflow",
        ));
    }
    Ok(prod as u64)
}

fn checked_secs_to_ticks_ceil(secs: f64, timescale: u64) -> DashClientResult<u64> {
    if !secs.is_finite() || secs <= 0.0 {
        return Ok(0);
    }
    let prod = (secs * (timescale as f64)).ceil();
    if !prod.is_finite() || prod >= TWO_POW_64_F64 {
        return Err(DashClientError::InvalidManifest(
            "DASH segment timeline tick conversion overflow",
        ));
    }
    Ok(prod as u64)
}

fn checked_secs_to_ticks_round(secs: f64, timescale: u64) -> DashClientResult<u64> {
    if !secs.is_finite() || secs <= 0.0 {
        return Ok(0);
    }
    let prod = (secs * (timescale as f64)).round();
    if !prod.is_finite() || prod >= TWO_POW_64_F64 {
        return Err(DashClientError::InvalidManifest(
            "DASH segment timeline tick conversion overflow",
        ));
    }
    Ok(prod as u64)
}

fn consume_expansion_budget(remaining_budget: &mut usize, count: u64) -> DashClientResult<usize> {
    let count_usize =
        usize::try_from(count).map_err(|_| DashClientError::ManifestBudgetExceeded {
            limit: MAX_MANIFEST_EXPANDED_SEGMENTS,
        })?;
    *remaining_budget = remaining_budget.checked_sub(count_usize).ok_or(
        DashClientError::ManifestBudgetExceeded {
            limit: MAX_MANIFEST_EXPANDED_SEGMENTS,
        },
    )?;
    Ok(count_usize)
}

#[derive(Clone, Copy)]
struct TimelineEvalContext {
    first_t0: u64,
    pto: u64,
    timescale: u64,
    period_dur: Option<f64>,
    live_elapsed: Option<f64>,
}

fn resolve_timeline_entry_count(
    tpl: &SegmentTemplate,
    idx: usize,
    t0: u64,
    ctx: TimelineEvalContext,
) -> DashClientResult<u64> {
    let entry = &tpl.timeline[idx];
    if entry.d == 0 {
        return Err(DashClientError::InvalidManifest(
            "<SegmentTimeline> <S> entry has zero duration `d`",
        ));
    }
    match entry.r {
        None | Some(0) => Ok(1),
        Some(r) if r > 0 => (r as u64)
            .checked_add(1)
            .ok_or(DashClientError::InvalidManifest(
                "<SegmentTimeline> @r repeat count overflow",
            )),
        Some(_) => {
            // ISO/IEC 23009-1 §5.3.9.6.1: negative `@r` (typically `r="-1"`) repeats `d`
            // up to the next `<S t="...">` start time, Period end, or current live edge.
            let next_t = tpl.timeline.get(idx + 1).and_then(|n| n.t);
            let end_ticks = if let Some(nt) = next_t {
                if nt < t0 {
                    return Err(DashClientError::InvalidManifest(
                        "<SegmentTimeline> negative @r followed by decreasing @t",
                    ));
                }
                Some(nt)
            } else {
                let period_end = match ctx.period_dur {
                    Some(p_dur) => {
                        let dur_ticks = checked_secs_to_ticks_round(p_dur, ctx.timescale)?;
                        let base_t = if ctx
                            .pto
                            .checked_add(dur_ticks)
                            .is_some_and(|pto_end| ctx.first_t0 <= pto_end)
                        {
                            ctx.pto
                        } else {
                            ctx.first_t0
                        };
                        Some(base_t.checked_add(dur_ticks).ok_or(
                            DashClientError::InvalidManifest(
                                "<SegmentTimeline> Period duration ticks overflow",
                            ),
                        )?)
                    }
                    None => None,
                };
                let live_end = match ctx.live_elapsed {
                    Some(el) => {
                        let el_ticks = checked_secs_to_ticks_floor(el, ctx.timescale)?;
                        Some(ctx.pto.checked_add(el_ticks).ok_or(
                            DashClientError::InvalidManifest(
                                "<SegmentTimeline> live elapsed ticks overflow",
                            ),
                        )?)
                    }
                    None => None,
                };
                match (period_end, live_end) {
                    (Some(pe), Some(le)) => Some(pe.min(le)),
                    (Some(pe), None) => Some(pe),
                    (None, Some(le)) => Some(le),
                    (None, None) => Some(t0.checked_add(entry.d).ok_or(
                        DashClientError::InvalidManifest("<SegmentTimeline> @t + @d overflow"),
                    )?),
                }
            };
            Ok(match end_ticks {
                Some(end_t) if end_t > t0 => (end_t - t0) / entry.d,
                _ => 0,
            })
        }
    }
}

fn expand_available_segments(
    mpd: &Mpd,
    period_idx: usize,
    tpl: &SegmentTemplate,
    ll_cte: bool,
    last_consumed: Option<u64>,
    now_unix_ms: i64,
    remaining_budget: &mut usize,
) -> DashClientResult<Vec<(u64, Option<u64>)>> {
    if tpl.timescale == 0 {
        return Err(DashClientError::InvalidManifest(
            "<SegmentTemplate> timescale must be non-zero",
        ));
    }
    let is_live = mpd.mpd_type == MpdType::Dynamic;
    let timescale = tpl.timescale;
    let timescale_f = timescale as f64;
    let pto = tpl.presentation_time_offset.unwrap_or(0);
    let period_dur = period_bound_duration_secs(mpd, period_idx);
    let live_elapsed = if is_live {
        live_period_elapsed_secs(mpd, period_idx, tpl, ll_cte, now_unix_ms)
    } else {
        None
    };

    if !tpl.timeline.is_empty() {
        let first_t0 = tpl.timeline[0].t.unwrap_or(pto);
        let eval_ctx = TimelineEvalContext {
            first_t0,
            pto,
            timescale,
            period_dur,
            live_elapsed,
        };

        // Pass 1: O(timeline.len()), zero heap allocations — validate checked arithmetic across
        // every `<S>` entry and compute the exact timeline end tick for dynamic window clipping.
        let mut scan_num = tpl.start_number;
        let mut scan_cur_t: Option<u64> = None;
        let mut timeline_end_ticks = first_t0;
        for (idx, entry) in tpl.timeline.iter().enumerate() {
            let t0 = entry.t.or(scan_cur_t).unwrap_or(pto);
            let count = resolve_timeline_entry_count(tpl, idx, t0, eval_ctx)?;
            if count == 0 {
                scan_cur_t = Some(t0);
                timeline_end_ticks = timeline_end_ticks.max(t0);
                continue;
            }
            let span = count
                .checked_mul(entry.d)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTimeline> segment duration multiplication overflow",
                ))?;
            let next_cur_t = t0
                .checked_add(span)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTimeline> segment timestamp overflow",
                ))?;
            scan_num = scan_num
                .checked_add(count)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTimeline> segment number overflow",
                ))?;
            scan_cur_t = Some(next_cur_t);
            timeline_end_ticks = timeline_end_ticks.max(next_cur_t);
        }

        let window_start_ticks = if is_live {
            if let Some(tsbd) = mpd.time_shift_buffer_depth {
                let tsbd_ticks = checked_secs_to_ticks_ceil(tsbd.as_secs_f64(), timescale)?;
                Some(timeline_end_ticks.saturating_sub(tsbd_ticks))
            } else {
                None
            }
        } else {
            None
        };

        // Pass 2: mathematically clip every `<S>` entry to the active dynamic window in O(1)
        // before charging `remaining_budget` or allocating/iterating segments.
        let mut out = Vec::new();
        let mut num = tpl.start_number;
        let mut cur_t: Option<u64> = None;
        for (idx, entry) in tpl.timeline.iter().enumerate() {
            let t0 = entry.t.or(cur_t).unwrap_or(pto);
            let count = resolve_timeline_entry_count(tpl, idx, t0, eval_ctx)?;
            if count == 0 {
                cur_t = Some(t0);
                continue;
            }
            let next_cur_t = t0 + count * entry.d;
            let next_num = num + count;

            let first_i = match window_start_ticks {
                Some(ws) if ws > t0 => {
                    if next_cur_t <= ws {
                        count
                    } else {
                        ((ws - t0) / entry.d).min(count)
                    }
                }
                _ => 0,
            };

            let emit_count = count - first_i;
            if emit_count > 0 {
                let reserve_n = consume_expansion_budget(remaining_budget, emit_count)?;
                out.reserve(reserve_n);
                for i in first_i..count {
                    out.push((num + i, Some(t0 + i * entry.d)));
                }
            }
            num = next_num;
            cur_t = Some(next_cur_t);
        }
        return Ok(out);
    }

    if tpl.duration == Some(0) {
        return Err(DashClientError::InvalidManifest(
            "<SegmentTemplate> duration must be non-zero",
        ));
    }
    let Some(dur) = tpl.duration else {
        return Ok(Vec::new());
    };
    let seg_dur_secs = (dur as f64) / timescale_f;

    if is_live {
        if let Some(elapsed) = live_elapsed {
            if elapsed < seg_dur_secs {
                return Ok(Vec::new());
            }
            let elapsed_ticks = checked_secs_to_ticks_floor(elapsed, timescale)?;
            let mut avail_count = elapsed_ticks / dur;
            if let Some(p_dur) = period_dur {
                let period_ticks = checked_secs_to_ticks_ceil(p_dur, timescale)?;
                let max_period_count = period_ticks.div_ceil(dur).max(1);
                avail_count = avail_count.min(max_period_count);
            }
            if avail_count == 0 {
                return Ok(Vec::new());
            }
            let latest_k = avail_count - 1;
            let tsbd_first_k = if let Some(tsbd) = mpd.time_shift_buffer_depth {
                let min_elapsed = (elapsed - tsbd.as_secs_f64()).max(0.0);
                let min_ticks = checked_secs_to_ticks_floor(min_elapsed, timescale)?;
                min_ticks / dur
            } else {
                latest_k.saturating_sub(MAX_DYNAMIC_WINDOW_SEGMENTS - 1)
            };
            let consumed_first_k = last_consumed
                .filter(|&last| last >= tpl.start_number)
                .map(|last| (last - tpl.start_number).min(latest_k))
                .unwrap_or(0);
            let first_k = tsbd_first_k.max(consumed_first_k).min(latest_k);

            let _ =
                tpl.start_number
                    .checked_add(latest_k)
                    .ok_or(DashClientError::InvalidManifest(
                        "<SegmentTemplate> segment number overflow",
                    ))?;
            let last_span = latest_k
                .checked_mul(dur)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTemplate> segment timestamp overflow",
                ))?;
            let _ = pto
                .checked_add(last_span)
                .ok_or(DashClientError::InvalidManifest(
                    "<SegmentTemplate> segment timestamp overflow",
                ))?;

            let emit_count = latest_k - first_k + 1;
            let cap = consume_expansion_budget(remaining_budget, emit_count)?;
            let mut out = Vec::with_capacity(cap);
            for k in first_k..=latest_k {
                out.push((tpl.start_number + k, Some(pto + k * dur)));
            }
            return Ok(out);
        }
        let _ = consume_expansion_budget(remaining_budget, 1)?;
        return Ok(vec![(tpl.start_number, Some(pto))]);
    }

    let Some(total_secs) = period_dur else {
        let _ = consume_expansion_budget(remaining_budget, 1)?;
        return Ok(vec![(tpl.start_number, Some(pto))]);
    };
    let total_ticks = checked_secs_to_ticks_ceil(total_secs, timescale)?;
    let count = total_ticks.div_ceil(dur).max(1);
    let _ = tpl
        .start_number
        .checked_add(count)
        .ok_or(DashClientError::InvalidManifest(
            "<SegmentTemplate> segment number overflow",
        ))?;
    let total_span = count
        .checked_mul(dur)
        .ok_or(DashClientError::InvalidManifest(
            "<SegmentTemplate> segment duration overflow",
        ))?;
    let _ = pto
        .checked_add(total_span)
        .ok_or(DashClientError::InvalidManifest(
            "<SegmentTemplate> segment timestamp overflow",
        ))?;

    let cap = consume_expansion_budget(remaining_budget, count)?;
    let mut out = Vec::with_capacity(cap);
    for i in 0..count {
        out.push((tpl.start_number + i, Some(pto + i * dur)));
    }
    Ok(out)
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host() == b.host()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn join_preserving_query(base: &Url, rel: &str) -> DashClientResult<Url> {
    let mut joined = base.join(rel)?;
    if base.query().is_none() || !same_origin(base, &joined) {
        return Ok(joined);
    }
    let existing_keys: HashSet<String> =
        joined.query_pairs().map(|(k, _)| k.into_owned()).collect();
    let inherited: Vec<(String, String)> = base
        .query_pairs()
        .filter(|(k, _)| !existing_keys.contains(k.as_ref()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if !inherited.is_empty() {
        let mut pairs: Vec<(String, String)> = joined
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.extend(inherited);
        let mut qp = joined.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
    }
    Ok(joined)
}

fn map_httpfmp4_err(err: httpfmp4_client::errors::HttpFmp4ClientError) -> DashClientError {
    match err {
        httpfmp4_client::errors::HttpFmp4ClientError::Mp4Adapter(e) => {
            DashClientError::Mp4Adapter(e)
        }
        httpfmp4_client::errors::HttpFmp4ClientError::ClientUtils(e) => {
            DashClientError::ClientUtils(e)
        }
        other => DashClientError::ClientUtils(
            client_utils::errors::ClientUtilsError::HttpProtocol(other.to_string()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::tap::{TapEvent, TapQosEvent, TapTransportKind, TapUnitId};
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use media_core::MediaFrame;
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];

    #[derive(Default)]
    struct CollectTap(Vec<TapEvent>);

    impl WireTap for CollectTap {
        const ENABLED: bool = true;
        fn on_event(&mut self, _now: Instant, event: TapEvent) {
            self.0.push(event);
        }
    }

    #[test]
    fn dash_engine_selects_representation_and_prunes_consumed_window() {
        let mut engine = DashPullEngine::new(
            DashPullMode::AutoLowLatency,
            Some("l".to_owned()),
            Fmp4StreamDemuxConfig::default(),
        );
        engine.note_segment_fetched(DashTrackRole::Primary, 1);
        engine.note_segment_fetched(DashTrackRole::Primary, 10);

        let url =
            Url::parse("http://127.0.0.1:8000/dash/v1/live/s/manifest.mpd?token=abc").unwrap();
        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT0.5S" availabilityStartTime="2026-01-01T00:00:00Z" minimumUpdatePeriod="PT5S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" initialization="init.mp4" media="seg_$Number$.m4s" startNumber="10" availabilityTimeComplete="false">
        <SegmentTimeline>
          <S t="10000" d="1000"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="h" bandwidth="2000000" codecs="vp08">
        <BaseURL>layers/h/</BaseURL>
      </Representation>
      <Representation id="l" bandwidth="800000" codecs="vp08">
        <BaseURL>layers/l/</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let first = engine.ingest_manifest(&url, mpd).unwrap();
        let expected_init =
            Url::parse("http://127.0.0.1:8000/dash/v1/live/s/layers/l/init.mp4?token=abc").unwrap();
        assert_eq!(
            first,
            DashAction::FetchInit {
                role: DashTrackRole::Primary,
                url: expected_init.clone(),
            }
        );
        assert!(!engine.primary.consumed_segments.contains(&1));
        assert!(engine.primary.consumed_segments.contains(&10));
        // `minimumUpdatePeriod="PT5S"` is respected without clamping down to 2.0s!
        assert_eq!(engine.reload_delay, Duration::from_secs(5));
        // `committed_init_url` is NOT committed until `note_init_fetched` succeeds!
        assert!(engine.primary.committed_init_url.is_none());
        engine.note_init_fetched(DashTrackRole::Primary, &expected_init, 128);
        assert_eq!(
            engine.primary.committed_init_url.as_ref(),
            Some(&expected_init)
        );
    }

    #[test]
    fn dash_engine_dynamic_number_template_advances_across_wall_clock() {
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let url = Url::parse("http://127.0.0.1:8000/live/manifest.mpd?token=t1").unwrap();
        // availabilityStartTime = 2026-01-01T00:00:00Z = 1_767_225_600_000 ms
        let ast_ms = parse_rfc3339_ms("2026-01-01T00:00:00Z").unwrap();
        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT10S" minimumUpdatePeriod="PT2S">
  <Period id="p0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1500000" codecs="avc1.42c01e"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        // At AST + 6.5s: segments 1 ([0,2s)), 2 ([2,4s)), 3 ([4,6s)) are complete; initial sync picks last 2 (#2, #3).
        let a0 = engine
            .ingest_manifest_at(&url, mpd, ast_ms + 6_500)
            .unwrap();
        let init_url = Url::parse("http://127.0.0.1:8000/live/init.mp4?token=t1").unwrap();
        assert_eq!(
            a0,
            DashAction::FetchInit {
                role: DashTrackRole::Primary,
                url: init_url.clone(),
            }
        );
        engine.note_init_fetched(DashTrackRole::Primary, &init_url, 100);

        let s2 = engine.next_action().unwrap();
        assert_eq!(
            s2,
            DashAction::FetchSegment {
                role: DashTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/live/seg_2.m4s?token=t1").unwrap(),
                number: 2,
                chunked: false,
            }
        );
        engine.note_segment_fetched(DashTrackRole::Primary, 2);

        let s3 = engine.next_action().unwrap();
        assert_eq!(
            s3,
            DashAction::FetchSegment {
                role: DashTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/live/seg_3.m4s?token=t1").unwrap(),
                number: 3,
                chunked: false,
            }
        );
        engine.note_segment_fetched(DashTrackRole::Primary, 3);
        assert!(matches!(
            engine.next_action().unwrap(),
            DashAction::WaitThenReload { .. }
        ));

        // At AST + 10.5s: segments #4 and #5 are now available!
        let s4 = engine
            .ingest_manifest_at(&url, mpd, ast_ms + 10_500)
            .unwrap();
        assert_eq!(
            s4,
            DashAction::FetchSegment {
                role: DashTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/live/seg_4.m4s?token=t1").unwrap(),
                number: 4,
                chunked: false,
            }
        );
        engine.note_segment_fetched(DashTrackRole::Primary, 4);
        let s5 = engine.next_action().unwrap();
        assert_eq!(
            s5,
            DashAction::FetchSegment {
                role: DashTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/live/seg_5.m4s?token=t1").unwrap(),
                number: 5,
                chunked: false,
            }
        );
    }

    #[test]
    fn dash_engine_expands_negative_repeat_timeline_and_multi_period() {
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let url = Url::parse("http://127.0.0.1:8000/vod/manifest.mpd").unwrap();
        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT10S">
  <Period id="p0" start="PT0S" duration="PT6S">
    <BaseURL>p0/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$_$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="1000" r="-1"/>
          <S t="4000" d="2000" r="0"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
  <Period id="p1" start="PT6S" duration="PT4S">
    <BaseURL>p1/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          <S t="0" d="2000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        // Period 0: <S t="0" d="1000" r="-1"/> repeats up to next @t=4000 -> 4 segments (0,1000,2000,3000), plus 1 segment at 4000 = 5 segments.
        let mut action = engine.ingest_manifest_at(&url, mpd, 0).unwrap();
        let mut fetched_urls = Vec::new();
        while action != DashAction::Finished {
            match action {
                DashAction::FetchInit { role, url: u } => {
                    fetched_urls.push(u.path().to_owned());
                    engine.note_init_fetched(role, &u, 64);
                }
                DashAction::FetchSegment {
                    role,
                    url: u,
                    number,
                    ..
                } => {
                    fetched_urls.push(u.path().to_owned());
                    engine.note_segment_fetched(role, number);
                }
                other => panic!("unexpected action in static multi-period MPD: {other:?}"),
            }
            action = engine.next_action().unwrap();
        }

        assert_eq!(
            fetched_urls,
            vec![
                "/vod/p0/init.mp4",
                "/vod/p0/seg_1_0.m4s",
                "/vod/p0/seg_2_1000.m4s",
                "/vod/p0/seg_3_2000.m4s",
                "/vod/p0/seg_4_3000.m4s",
                "/vod/p0/seg_5_4000.m4s",
                "/vod/p1/init.mp4",
                "/vod/p1/seg_1.m4s",
                "/vod/p1/seg_2.m4s",
            ]
        );
    }

    #[test]
    fn dash_engine_demuxes_separate_video_and_audio_adaptation_sets_without_moov_clobber() {
        // Build separate video-only fMP4 (init + 1 segment) and audio-only fMP4 (init + 1 segment).
        let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
        let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
        let avcc = AvcDecoderConfigurationRecord::try_from((
            &Sps::try_from(&sps).unwrap(),
            &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
        ))
        .unwrap();
        let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();

        let mut vmux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        assert!(
            vmux.push_frame_traced(&MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc)),
                layer_id: None,
            })
            .unwrap()
            .into_chunks()
            .is_empty()
        );
        let mut v_chunks = vmux
            .push_frame_traced(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr],
                },
            })
            .unwrap()
            .into_chunks();
        v_chunks.extend(vmux.flush_traced().unwrap());
        let v_init = v_chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
        let v_seg: Vec<u8> = v_chunks
            .iter()
            .filter(|c| !c.is_init)
            .flat_map(|c| c.bytes.iter().copied())
            .collect();

        let acfg = AudioConfig::Opus(OpusConfig::default());
        let afmt = acfg.audio_format().unwrap();
        let mut amux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: false,
            expect_audio: true,
            ..Default::default()
        })
        .unwrap();
        assert!(
            amux.push_frame_traced(&MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(acfg),
            })
            .unwrap()
            .into_chunks()
            .is_empty()
        );
        let mut a_chunks = amux
            .push_frame_traced(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    0,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap()
            .into_chunks();
        a_chunks.extend(amux.flush_traced().unwrap());
        let a_init = a_chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
        let a_seg: Vec<u8> = a_chunks
            .iter()
            .filter(|c| !c.is_init)
            .flat_map(|c| c.bytes.iter().copied())
            .collect();

        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let url = Url::parse("http://127.0.0.1:8000/cmaf/manifest.mpd").unwrap();
        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" mediaPresentationDuration="PT2S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="v_init.mp4" media="v_seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1500000" codecs="avc1.42c01e"/>
    </AdaptationSet>
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="a_init.mp4" media="a_seg_$Number$.m4s"/>
      <Representation id="a0" bandwidth="128000" codecs="opus"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let mut tap = CollectTap::default();
        let mut out = Vec::new();
        let now = Instant::now();

        let mut action = engine.ingest_manifest_at(&url, mpd, 0).unwrap();
        while action != DashAction::Finished {
            match action {
                DashAction::FetchInit { role, url: u } => {
                    let payload = match role {
                        DashTrackRole::Primary => &v_init,
                        DashTrackRole::Audio => &a_init,
                    };
                    engine
                        .push_media_bytes_for(role, payload, now, &mut tap, &mut out)
                        .unwrap();
                    assert!(engine.is_at_box_boundary(role));
                    engine.note_init_fetched(role, &u, payload.len());
                }
                DashAction::FetchSegment { role, number, .. } => {
                    let payload = match role {
                        DashTrackRole::Primary => &v_seg,
                        DashTrackRole::Audio => &a_seg,
                    };
                    engine
                        .push_media_bytes_for(role, payload, now, &mut tap, &mut out)
                        .unwrap();
                    assert!(engine.is_at_box_boundary(role));
                    engine.note_segment_fetched(role, number);
                }
                other => panic!("unexpected action: {other:?}"),
            }
            action = engine.next_action().unwrap();
        }
        engine.finish_eof().unwrap();

        let info = engine.combined_file_info().unwrap();
        assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
        assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));
        assert!(
            out.iter()
                .any(|f| matches!(f.frame, MediaFrame::Video { .. }))
        );
        assert!(
            out.iter()
                .any(|f| matches!(f.frame, MediaFrame::Audio { .. }))
        );

        // Verify session-monotonic frame_seq and TapUnitId across both tracks!
        let seqs: Vec<u64> = out.iter().map(|f| f.frame_seq).collect();
        assert_eq!(seqs, (0..out.len() as u64).collect::<Vec<_>>());
        let unit_ids: Vec<TapUnitId> = tap
            .0
            .iter()
            .filter_map(|ev| match ev {
                TapEvent::TransportUnit {
                    id,
                    kind: TapTransportKind::IsobmffBox { .. },
                    ..
                } => Some(*id),
                _ => None,
            })
            .collect();
        for pair in unit_ids.windows(2) {
            assert!(pair[0].0 < pair[1].0);
        }
        let lineage_seqs: Vec<u64> = tap
            .0
            .iter()
            .filter_map(|ev| match ev {
                TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) => Some(*frame_seq),
                _ => None,
            })
            .collect();
        assert_eq!(lineage_seqs, seqs);
    }

    #[test]
    fn dash_engine_missing_segment_backs_off_and_skips_repeated_404() {
        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let url = Url::parse("http://127.0.0.1:8000/live/manifest.mpd").unwrap();
        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" minimumUpdatePeriod="PT1S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="10" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          <S t="0" d="1000" r="1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let init = engine.ingest_manifest_at(&url, mpd, 0).unwrap();
        let DashAction::FetchInit { role, url: init_u } = init else {
            panic!("expected FetchInit");
        };
        engine.note_init_fetched(role, &init_u, 64);

        let DashAction::FetchSegment { number, .. } = engine.next_action().unwrap() else {
            panic!("expected FetchSegment 10");
        };
        assert_eq!(number, 10);

        // First 404 backs off via WaitThenReload (not zero-delay FetchManifest!).
        let backoff1 = engine
            .handle_missing_segment(DashTrackRole::Primary, 10)
            .unwrap();
        assert!(
            matches!(backoff1, DashAction::WaitThenReload { delay, .. } if delay >= Duration::from_millis(150))
        );

        // Reloading unchanged MPD retries segment 10 once; second 404 marks segment 10 skipped!
        let retry10 = engine.ingest_manifest_at(&url, mpd, 0).unwrap();
        assert!(matches!(
            retry10,
            DashAction::FetchSegment { number: 10, .. }
        ));
        let backoff2 = engine
            .handle_missing_segment(DashTrackRole::Primary, 10)
            .unwrap();
        assert!(matches!(backoff2, DashAction::WaitThenReload { .. }));

        // Next reload skips permanently missing segment 10 and moves on to segment 11!
        let next = engine.ingest_manifest_at(&url, mpd, 0).unwrap();
        assert!(matches!(next, DashAction::FetchSegment { number: 11, .. }));
    }

    #[test]
    fn dash_segment_timeline_enforces_cumulative_budget_checked_arithmetic_and_o1_dynamic_clipping()
    {
        let url = Url::parse("http://127.0.0.1:8000/dash/manifest.mpd").unwrap();

        // 1. Multi-entry cumulative overflow (10 <S> entries x 1,001 segments = 10,010 > 4,096 budget).
        let mut ten_entries = String::new();
        for i in 0..10u64 {
            let t = i * 1_001_000;
            ten_entries.push_str(&format!("<S t=\"{t}\" d=\"1000\" r=\"1000\"/>\n"));
        }
        let multi_entry_mpd = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT10010S">
  <Period id="0" duration="PT10010S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          {ten_entries}
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
        );
        let mut eng1 = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let err1 = eng1
            .ingest_manifest_at(&url, &multi_entry_mpd, 0)
            .unwrap_err();
        assert!(
            matches!(
                err1,
                DashClientError::ManifestBudgetExceeded {
                    limit: MAX_MANIFEST_EXPANDED_SEGMENTS
                }
            ),
            "expected ManifestBudgetExceeded, got {err1:?}"
        );

        // Cross-AdaptationSet cumulative budget (Video 2,500 + Audio 2,500 = 5,000 > 4,096).
        let cross_aset_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT2500S">
  <Period id="0" duration="PT2500S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="v_init.mp4" media="v_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="2499"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="a_init.mp4" media="a_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="2499"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="a0" bandwidth="128000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let mut eng_cross = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        assert!(matches!(
            eng_cross
                .ingest_manifest_at(&url, cross_aset_mpd, 0)
                .unwrap_err(),
            DashClientError::ManifestBudgetExceeded {
                limit: MAX_MANIFEST_EXPANDED_SEGMENTS
            }
        ));

        // 2. Negative `@r` (`r="-1"`) exceeding budget on huge static Period -> explicit ManifestBudgetExceeded!
        let huge_neg_r_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT10000S">
  <Period id="0" duration="PT10000S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="-1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let mut eng2 = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        assert!(matches!(
            eng2.ingest_manifest_at(&url, huge_neg_r_mpd, 0)
                .unwrap_err(),
            DashClientError::ManifestBudgetExceeded {
                limit: MAX_MANIFEST_EXPANDED_SEGMENTS
            }
        ));

        // Negative `@r` (`r="-1"`) in dynamic MPD after 10 hours uptime with `timeShiftBufferDepth="PT10S"` clips in O(1)!
        let ast_ms = parse_rfc3339_ms("2026-01-01T00:00:00Z").unwrap();
        let dyn_neg_r_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT10S" minimumUpdatePeriod="PT2S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline><S t="0" d="2000" r="-1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let mut eng_dyn_neg = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let act = eng_dyn_neg
            .ingest_manifest_at(&url, dyn_neg_r_mpd, ast_ms + 36_000_000)
            .unwrap();
        assert!(matches!(act, DashAction::FetchInit { .. }));
        eng_dyn_neg.note_init_fetched(
            DashTrackRole::Primary,
            &Url::parse("http://127.0.0.1:8000/dash/init.mp4").unwrap(),
            64,
        );
        // 10 hours / 2s = 18,000 segments; initial live sync picks last 2 (#17999, #18000)!
        assert!(matches!(
            eng_dyn_neg.next_action().unwrap(),
            DashAction::FetchSegment { number: 17_999, .. }
        ));
        assert!(matches!(
            eng_dyn_neg.next_action().unwrap(),
            DashAction::FetchSegment { number: 18_000, .. }
        ));

        // 3. Near-`u64::MAX` `@t` / `@d` / `startNumber` boundary arithmetic -> explicit error without panic or wrap!
        for overflow_s in [
            format!("<S t=\"{}\" d=\"100\" r=\"1\"/>", u64::MAX - 50),
            format!("<S t=\"0\" d=\"{}\" r=\"2\"/>", u64::MAX / 2 + 10),
            "<S t=\"0\" d=\"0\" r=\"1\"/>".to_owned(),
        ] {
            let overflow_mpd = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>{overflow_s}</SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
            );
            let mut eng_ovf = DashPullEngine::new(
                DashPullMode::StandardSegments,
                None,
                Fmp4StreamDemuxConfig::default(),
            );
            assert!(matches!(
                eng_ovf
                    .ingest_manifest_at(&url, &overflow_mpd, 0)
                    .unwrap_err(),
                DashClientError::InvalidManifest(_)
            ));
        }

        // 4. Normal dynamic window refresh after hours of uptime (`r = 500_000`, `timeShiftBufferDepth = PT10S`) -> O(window) success!
        let uptime_mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT2S" availabilityStartTime="2026-01-01T00:00:00Z" timeShiftBufferDepth="PT10S" minimumUpdatePeriod="PT2S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$_$Time$.m4s">
        <SegmentTimeline>
          <S t="0" d="2000" r="500000"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let mut eng_uptime = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let init_act = eng_uptime.ingest_manifest_at(&url, uptime_mpd, 0).unwrap();
        assert!(matches!(init_act, DashAction::FetchInit { .. }));
        eng_uptime.note_init_fetched(
            DashTrackRole::Primary,
            &Url::parse("http://127.0.0.1:8000/dash/init.mp4").unwrap(),
            64,
        );
        // Out of 500,001 total segments (1..=500,001), only the 5 segments in PT10S were expanded,
        // and live join selects the last 2 (#500,000 and #500,001)!
        assert_eq!(
            eng_uptime.next_action().unwrap(),
            DashAction::FetchSegment {
                role: DashTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/dash/seg_500000_999998000.m4s").unwrap(),
                number: 500_000,
                chunked: false,
            }
        );
        assert_eq!(
            eng_uptime.next_action().unwrap(),
            DashAction::FetchSegment {
                role: DashTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/dash/seg_500001_1000000000.m4s").unwrap(),
                number: 500_001,
                chunked: false,
            }
        );
        assert!(matches!(
            eng_uptime.next_action().unwrap(),
            DashAction::WaitThenReload { .. }
        ));
    }

    #[test]
    fn static_mpd_layer_switch_enforces_same_cross_period_cumulative_budget() {
        let url = Url::parse("http://127.0.0.1:8000/dash/multi_period.mpd").unwrap();
        // Two 2500s Periods:
        // - `low`: 1250 x 2s segments per Period = 2500 total (<= 4096)
        // - `high`: 2500 x 1s segments per Period = 5000 total (> 4096)
        let mpd_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT5000S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S">
  <Period id="p0" duration="PT2500S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <Representation id="low" bandwidth="500000" width="640" height="360">
        <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="p0_low_init.mp4" media="p0_low_$Number$.m4s"/>
      </Representation>
      <Representation id="high" bandwidth="2000000" width="1280" height="720">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="p0_high_init.mp4" media="p0_high_$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT2500S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <Representation id="low" bandwidth="500000" width="640" height="360">
        <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="p1_low_init.mp4" media="p1_low_$Number$.m4s"/>
      </Representation>
      <Representation id="high" bandwidth="2000000" width="1280" height="720">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="p1_high_init.mp4" media="p1_high_$Number$.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

        // 1. Direct initial selection of `high` rejects with `ManifestBudgetExceeded { limit: 4096 }`.
        let mut direct_high = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("high".into()),
            Fmp4StreamDemuxConfig::default(),
        );
        let direct_err = direct_high
            .ingest_manifest_at(&url, mpd_xml, 0)
            .unwrap_err();
        assert!(
            matches!(
                direct_err,
                DashClientError::ManifestBudgetExceeded {
                    limit: MAX_MANIFEST_EXPANDED_SEGMENTS
                }
            ),
            "expected ManifestBudgetExceeded on direct high selection, got {direct_err:?}"
        );

        // 2. Selecting `low` initially succeeds (2500 <= 4096), and switching to `high` via
        //    `set_preferred_layer` MUST fail with the identical `ManifestBudgetExceeded` error
        //    without replacing the current layer or action queue!
        let mut switch_eng = DashPullEngine::new(
            DashPullMode::StandardSegments,
            Some("low".into()),
            Fmp4StreamDemuxConfig::default(),
        );
        let first_low = switch_eng.ingest_manifest_at(&url, mpd_xml, 0).unwrap();
        assert_eq!(
            first_low,
            DashAction::FetchInit {
                role: DashTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/dash/p0_low_init.mp4").unwrap(),
            }
        );

        let switch_err = switch_eng
            .set_preferred_layer(Some("high".into()))
            .unwrap_err();
        assert!(
            matches!(
                switch_err,
                DashClientError::ManifestBudgetExceeded {
                    limit: MAX_MANIFEST_EXPANDED_SEGMENTS
                }
            ),
            "expected ManifestBudgetExceeded on switch to high, got {switch_err:?}"
        );
        // Active layer and queued `low` actions remain intact after rejected candidate plan.
        assert_eq!(switch_eng.preferred_layer.as_deref(), Some("low"));
        assert!(matches!(
            switch_eng.next_action().unwrap(),
            DashAction::FetchSegment {
                number: 1,
                ref url,
                ..
            } if url.as_str().ends_with("p0_low_1.m4s")
        ));
    }

    #[test]
    fn multi_period_second_period_invalid_media_url_propagates_error_from_next_action() {
        let url = Url::parse("http://127.0.0.1:8000/dash/two_periods.mpd").unwrap();
        // Period 0 has valid URLs; Period 1 has an unparseable IPv6 host in `<BaseURL>`.
        let mpd_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S">
  <Period id="p0" duration="PT2S">
    <BaseURL>p0/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
  <Period id="p1" duration="PT2S">
    <BaseURL>http://[::invalid_ipv6]/p1/</BaseURL>
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="2000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

        let mut engine = DashPullEngine::new(
            DashPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let first = engine.ingest_manifest_at(&url, mpd_xml, 0).unwrap();
        let DashAction::FetchInit { role, url: init_u } = first else {
            panic!("expected Period 0 FetchInit, got {first:?}");
        };
        engine.note_init_fetched(role, &init_u, 64);

        let seg1 = engine.next_action().unwrap();
        let DashAction::FetchSegment { role, number, .. } = seg1 else {
            panic!("expected Period 0 FetchSegment, got {seg1:?}");
        };
        assert_eq!(number, 1);
        engine.note_segment_fetched(role, 1);

        // Advancing from Period 0 into Period 1 MUST return Err(DashClientError::Url(_)), NOT Finished!
        let err = engine
            .next_action()
            .expect_err("Period 1 URL parse failure must propagate from next_action()");
        assert!(
            matches!(err, DashClientError::Url(_)),
            "expected DashClientError::Url, got {err:?}"
        );
    }

    #[test]
    fn dash_live_sliding_window_large_sequence_jump_advances_watermark_in_o_window() {
        let url = Url::parse("http://127.0.0.1:8000/dash/live.mpd").unwrap();
        let init_url = Url::parse("http://127.0.0.1:8000/dash/init.mp4").unwrap();
        let make_window = |start_num: u64| -> String {
            let t0 = (start_num - 1) * 1_000;
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="dynamic" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" availabilityStartTime="2026-01-01T00:00:00Z" minimumUpdatePeriod="PT1S">
  <Period id="0" start="PT0S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="{start_num}" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline>
          <S t="{t0}" d="1000" r="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v0" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#
            )
        };

        for gap in [10u64, 10_000_000u64] {
            // 1. Live mode: fixed 3-segment window jumps across `gap` missing segment numbers in O(window).
            let mut live = DashPullEngine::new(
                DashPullMode::StandardSegments,
                None,
                Fmp4StreamDemuxConfig::default(),
            );
            let w0 = make_window(1);
            assert!(matches!(
                live.ingest_manifest_at(&url, &w0, 100_000).unwrap(),
                DashAction::FetchInit { .. }
            ));
            live.note_init_fetched(DashTrackRole::Primary, &init_url, 64);
            while let DashAction::FetchSegment { number, .. } = live.next_action().unwrap() {
                live.note_segment_fetched(DashTrackRole::Primary, number);
            }
            assert!(live.primary.consumed_segments.len() <= 3);

            // Initial live sync picked segments 2 and 3 -> next_expected_number is 4; jump to `4 + gap`.
            let jumped_start = 4 + gap;
            let w1 = make_window(jumped_start);
            let next = live
                .ingest_manifest_at(&url, &w1, (jumped_start + 10) as i64 * 1_000)
                .unwrap();
            assert!(matches!(
                next,
                DashAction::FetchSegment { number, .. } if number == jumped_start
            ));
            assert_eq!(live.segments_skipped(), gap);
            assert!(
                live.primary.consumed_segments.len() <= 3,
                "consumed_segments size ({}) must remain bounded by window size",
                live.primary.consumed_segments.len()
            );

            // 2. Ordered mode: reports the exact earliest missing segment (`4`) in O(window).
            let mut ordered = DashPullEngine::new(
                DashPullMode::StandardSegments,
                None,
                Fmp4StreamDemuxConfig::default(),
            )
            .with_require_complete(true);
            let _ = ordered.ingest_manifest_at(&url, &w0, 100_000).unwrap();
            ordered.note_init_fetched(DashTrackRole::Primary, &init_url, 64);
            while let DashAction::FetchSegment { number, .. } = ordered.next_action().unwrap() {
                ordered.note_segment_fetched(DashTrackRole::Primary, number);
            }
            let err = ordered
                .ingest_manifest_at(&url, &w1, (jumped_start + 10) as i64 * 1_000)
                .unwrap_err();
            assert!(
                matches!(err, DashClientError::MissingSegment { number: 4 }),
                "expected MissingSegment {{ number: 4 }}, got {err:?}"
            );
        }
    }
}
