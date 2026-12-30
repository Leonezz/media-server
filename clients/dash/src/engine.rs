//! Sans-I/O MPEG-DASH & LL-DASH CTE pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    time::Duration,
};

use base64::Engine as _;
use client_utils::{http::CredentialScope, tap::TapSequencer};
use dash_formats::{mpd::Mpd, parser::parse_mpd, types::MpdType};
use httpfmp4_client::{
    engine::HttpFmp4DemuxEngine,
    segmented::{
        ByteSliceRange, LayerFailures, MediaProgress, SegmentContinuation, SegmentPurpose,
        TrackInput, TrackResponse,
    },
};
use media_core::{MediaFrame, StreamMetadata, TimedStreamEvent};
use mp4_adapter::{
    demux::Mp4FileInfo,
    live::Fmp4StreamDemuxConfig,
    track::{ManifestCodecs, MpegAudioDeclaration},
};
use mp4_formats::{boxes::SegmentIndexBox, fourcc::FourCC, header::BoxHeader};
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

use crate::errors::{DashClientError, DashClientResult, ManifestError};

mod period;
mod plan;
mod selection;
mod switch;
mod timeline;

const MIN_RELOAD_FLOOR_SECS: f64 = 0.15;
const MISSING_RETRY_DELAY: Duration = Duration::from_millis(200);
const MAX_DYNAMIC_WINDOW_SEGMENTS: u64 = 256;
const MAX_SEEN_EVENT_KEYS: usize = 1024;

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
    FetchRangedInit {
        role: DashTrackRole,
        url: Url,
        byte_range: ByteSliceRange,
    },
    FetchSegmentIndex {
        role: DashTrackRole,
        url: Url,
        byte_range: ByteSliceRange,
    },
    FetchSegment {
        role: DashTrackRole,
        url: Url,
        number: u64,
        chunked: bool,
    },
    FetchRangedSegment {
        role: DashTrackRole,
        url: Url,
        number: u64,
        byte_range: ByteSliceRange,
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
            Self::FetchRangedInit {
                role, byte_range, ..
            } => f
                .debug_struct("FetchRangedInit")
                .field("role", role)
                .field("byte_range", byte_range)
                .finish_non_exhaustive(),
            Self::FetchSegmentIndex {
                role, byte_range, ..
            } => f
                .debug_struct("FetchSegmentIndex")
                .field("role", role)
                .field("byte_range", byte_range)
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
            Self::FetchRangedSegment {
                role,
                number,
                byte_range,
                ..
            } => f
                .debug_struct("FetchRangedSegment")
                .field("role", role)
                .field("number", number)
                .field("byte_range", byte_range)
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

    fn commit_schedule(&mut self, schedule: TrackSchedule) {
        self.demux.set_manifest_codecs(schedule.codecs);
        self.demux.select_dash_mpeg_audio(schedule.mpeg_audio);
        self.schedule = schedule;
    }

    fn response(&mut self, primary: bool, require_complete: bool) -> TrackResponse<'_> {
        let progress = self.response_progress.insert(self.schedule.progress);
        TrackResponse {
            primary,
            require_complete,
            continuation: SegmentContinuation::resume_at(
                progress,
                self.schedule.timestamp_shift_ns,
            ),
            demux: &mut self.demux,
            awaiting_video_keyframe: &mut self.schedule.awaiting_video_keyframe,
        }
    }
}

/// Only the bounded scheduling state participates in a layer switch.
/// The demuxer and buffered samples stay owned by the active track.
#[derive(Clone, Default)]
struct TrackSchedule {
    codecs: ManifestCodecs,
    committed_init_url: Option<Url>,
    mpeg_audio: Option<MpegAudioDeclaration>,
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

struct DashSubtitleState {
    demux: HttpFmp4DemuxEngine,
    committed_init_url: Option<Url>,
    rendition: (Option<u32>, String),
    completed_through: Option<u64>,
    awaiting_video_keyframe: bool,
    progress: MediaProgress,
    pending: VecDeque<(bool, u64, Url)>,
}

struct SegmentBaseEntry {
    pts_ns: u128,
    role_order: u8,
    role: DashTrackRole,
    url: Url,
    number: u64,
    byte_range: ByteSliceRange,
}

#[derive(Default)]
struct DashEventState {
    failures: FailureCount,
    seen: HashSet<(String, String, u64)>,
    seen_order: VecDeque<(String, String, u64)>,
    pending_metadata: VecDeque<MediaFrame>,
}

pub struct DashPullEngine {
    mode: DashPullMode,
    preferred_layer: Option<String>,
    pending_layer: Option<switch::PendingLayer>,
    layer_failures: LayerFailures,
    http_scope: Option<CredentialScope>,
    require_complete: bool,
    pull_subtitles: bool,
    purpose: SegmentPurpose,
    demux_config: Fmp4StreamDemuxConfig,
    sequencer: TapSequencer,

    primary: DashTrackState,
    audio: Option<DashTrackState>,
    subtitle: Option<Box<DashSubtitleState>>,
    events: Option<Box<DashEventState>>,

    manifest_url: Option<Url>,
    last_mpd: Option<(Url, Mpd, i64)>,
    direct_utc: Option<timeline::DirectUtc>,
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
    pending_sidx_count: usize,
    pending_segment_base_entries: Vec<SegmentBaseEntry>,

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
            SegmentPurpose::Playback,
        )
    }

    pub(crate) fn for_source(
        mode: DashPullMode,
        preferred_layer: Option<String>,
        demux_config: Fmp4StreamDemuxConfig,
        purpose: SegmentPurpose,
    ) -> Self {
        let mut primary = DashTrackState::new(purpose.dash_demux(demux_config.clone()));
        primary.schedule.awaiting_video_keyframe = true;
        Self {
            mode,
            preferred_layer,
            pending_layer: None,
            layer_failures: LayerFailures::default(),
            http_scope: None,
            require_complete: false,
            pull_subtitles: false,
            purpose,
            demux_config,
            sequencer: TapSequencer::new(),
            primary,
            audio: None,
            subtitle: None,
            events: None,
            manifest_url: None,
            last_mpd: None,
            direct_utc: None,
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
            pending_sidx_count: 0,
            pending_segment_base_entries: Vec::new(),
            manifests_fetched: 0,
            segments_fetched: 0,
            segments_skipped: 0,
            chunks_received: 0,
        }
    }

    /// Enable pulling companion `contentType="text"` CMAF subtitle adaptation sets.
    pub fn with_pull_subtitles(mut self, pull_subtitles: bool) -> Self {
        self.pull_subtitles = pull_subtitles;
        self
    }

    #[inline]
    pub fn has_cenc_keys(&self) -> bool {
        !self.demux_config.demux.cenc_keys.is_empty()
    }

    pub(crate) fn sequencer_mut(&mut self) -> &mut TapSequencer {
        &mut self.sequencer
    }

    #[inline]
    pub fn has_pending_sidecars(&self) -> bool {
        self.events
            .as_deref()
            .is_some_and(|e| !e.pending_metadata.is_empty())
            || self
                .subtitle
                .as_deref()
                .is_some_and(|s| !s.pending.is_empty())
    }

    pub fn take_pending_metadata(&mut self) -> Option<MediaFrame> {
        self.events.as_deref_mut()?.pending_metadata.pop_front()
    }

    pub fn take_pending_subtitle_fetch(&mut self) -> Option<(bool, u64, Url)> {
        self.subtitle.as_mut()?.pending.pop_front()
    }

    pub fn note_subtitle_init_fetched(&mut self, url: &Url) {
        if let Some(sub) = &mut self.subtitle {
            sub.committed_init_url = Some(url.clone());
        }
    }

    pub fn note_subtitle_segment_fetched(&mut self, number: u64) {
        if let Some(sub) = &mut self.subtitle {
            sub.completed_through = sub.completed_through.max(Some(number));
        }
    }

    pub(crate) fn subtitle_track_input(&mut self) -> TrackInput<'_> {
        let sub = self
            .subtitle
            .as_mut()
            .expect("subtitle fetch only scheduled when subtitle state exists");
        TrackInput {
            track: TrackResponse {
                primary: false,
                require_complete: false,
                continuation: SegmentContinuation::resume(&mut sub.progress),
                demux: &mut sub.demux,
                awaiting_video_keyframe: &mut sub.awaiting_video_keyframe,
            },
            sequencer: &mut self.sequencer,
            chunk_counter: None,
        }
    }

    /// Decode an HTTP `206` `<SegmentBase>` `sidx` box and enqueue ranged subsegment fetches.
    #[inline(never)]
    pub fn schedule_segment_base_index(
        &mut self,
        role: DashTrackRole,
        url: &Url,
        index_range: ByteSliceRange,
        sidx_bytes: &[u8],
    ) -> DashClientResult<()> {
        let bytes = Bytes::copy_from_slice(sidx_bytes);
        let (header, rest) =
            BoxHeader::decode_prefix(bytes).ctx(DashClientError::DashFormat, |e| {
                frame!("dash.decode_sidx_header", bytes = sidx_bytes.len())
                    .with_reason(e.diagnostic())
            })?;
        if header.box_type != FourCC::SIDX {
            return Err(DashClientError::InvalidManifest(
                ManifestError::InvalidSegmentIndex,
            ));
        }
        let payload_len = header
            .payload_size
            .and_then(|v| usize::try_from(v).ok())
            .filter(|&len| len <= rest.len())
            .ok_or(DashClientError::InvalidManifest(
                ManifestError::InvalidSegmentIndex,
            ))?;
        let sidx = SegmentIndexBox::decode_exact(rest.slice(..payload_len))
            .ctx(DashClientError::DashFormat, |e| {
                frame!("dash.decode_sidx", bytes = payload_len).with_reason(e.diagnostic())
            })?;
        if sidx.timescale == 0 {
            return Err(DashClientError::InvalidManifest(
                ManifestError::ZeroTimescale,
            ));
        }
        let mut emitted_count = 0u64;
        for r in &sidx.references {
            if r.reference_type {
                return Err(DashClientError::InvalidManifest(
                    ManifestError::InvalidSegmentIndex,
                ));
            }
            if r.referenced_size > 0 {
                emitted_count += 1;
            }
        }
        let mut remaining_budget = self.mpd_remaining_budget;
        let reserve_n = timeline::consume_expansion_budget(&mut remaining_budget, emitted_count)?;
        let mut new_entries = Vec::with_capacity(reserve_n);
        let mut cursor = index_range
            .offset
            .checked_add(index_range.length)
            .and_then(|end| end.checked_add(sidx.first_offset))
            .ok_or(DashClientError::InvalidManifest(
                ManifestError::TemplateTimestampOverflow,
            ))?;
        let timescale = u128::from(sidx.timescale);
        let mut pts_ticks = u128::from(sidx.earliest_presentation_time);
        let role_order = u8::from(role == DashTrackRole::Audio);
        for (idx, r) in sidx.references.iter().enumerate() {
            let length = u64::from(r.referenced_size);
            if length > 0 {
                let pts_ns = pts_ticks.saturating_mul(1_000_000_000) / timescale;
                new_entries.push(SegmentBaseEntry {
                    pts_ns,
                    role_order,
                    role,
                    url: url.clone(),
                    number: (idx as u64) + 1,
                    byte_range: ByteSliceRange {
                        offset: cursor,
                        length,
                    },
                });
                cursor = cursor
                    .checked_add(length)
                    .ok_or(DashClientError::InvalidManifest(
                        ManifestError::TemplateTimestampOverflow,
                    ))?;
            }
            pts_ticks = pts_ticks.saturating_add(u128::from(r.subsegment_duration));
        }
        self.mpd_remaining_budget = remaining_budget;
        self.pending_segment_base_entries.extend(new_entries);
        self.pending_sidx_count = self.pending_sidx_count.saturating_sub(1);
        if self.pending_sidx_count == 0 {
            let mut entries = std::mem::take(&mut self.pending_segment_base_entries);
            entries.sort_by_key(|e| (e.pts_ns, e.role_order, e.number));
            for entry in entries {
                self.queue.push_back(DashAction::FetchRangedSegment {
                    role: entry.role,
                    url: entry.url,
                    number: entry.number,
                    byte_range: entry.byte_range,
                });
            }
            if !self.queue.iter().any(|a| matches!(a, DashAction::Finished)) {
                self.queue.push_back(DashAction::Finished);
            }
        }
        Ok(())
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
                DashAction::FetchInit { .. }
                    | DashAction::FetchRangedInit { .. }
                    | DashAction::FetchSegmentIndex { .. }
                    | DashAction::FetchSegment { .. }
                    | DashAction::FetchRangedSegment { .. }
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
        httpfmp4_client::segmented::combined_file_info(
            self.file_info(),
            self.audio.as_ref().and_then(|a| a.demux.file_info()),
        )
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

    /// Schedule a fetched MPD without popping the first action. `now_unix_ms`
    /// is the local observation time. A supported direct UTCTiming descriptor
    /// supplies the presentation clock for every track of a live MPD.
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
        if self.last_mpd.is_none()
            && mpd
                .periods
                .first()
                .and_then(|p| {
                    selection::select_segment_base_for(p, self.preferred_layer.as_deref())
                })
                .is_some()
        {
            return self.schedule_segment_base_mpd(fetched_url, mpd, now_unix_ms);
        }
        let (direct_utc, now_unix_ms) =
            timeline::DirectUtc::project(self.direct_utc, &mpd, now_unix_ms);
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
        if period_changed {
            self.subtitle = None;
        }
        let skipped_more = self.segments_skipped > prev_skipped;
        self.retry_pending_layer_on_manifest(
            fetched_url,
            &mpd,
            now_unix_ms,
            period_changed,
            skipped_more,
        )?;
        if let Some(period) = mpd.periods.get(self.active_period_idx) {
            self.record_period_events(period);
            if self.pull_subtitles {
                self.schedule_subtitle_period(fetched_url, &mpd, period, now_unix_ms)?;
            }
        }
        self.direct_utc = direct_utc;
        self.last_mpd = Some((fetched_url.clone(), mpd, now_unix_ms));
        Ok(())
    }

    #[inline(never)]
    fn schedule_segment_base_mpd(
        &mut self,
        fetched_url: &Url,
        mpd: Mpd,
        now_unix_ms: i64,
    ) -> DashClientResult<()> {
        if mpd.mpd_type != MpdType::Static {
            return Err(DashClientError::InvalidManifest(
                ManifestError::DynamicSegmentBase,
            ));
        }
        let first_period = &mpd.periods[0];
        let (primary_sb, audio_sb) =
            selection::select_segment_base_for(first_period, self.preferred_layer.as_deref())
                .expect("checked SegmentBase presence");
        if !self.has_cenc_keys()
            && (selection::has_content_protection(primary_sb.aset, primary_sb.rep)
                || audio_sb
                    .as_ref()
                    .is_some_and(|a| selection::has_content_protection(a.aset, a.rep)))
        {
            return Err(DashClientError::EncryptedStream);
        }
        let codecs =
            self.manifest_codecs(DashTrackRole::Primary, primary_sb.aset, primary_sb.rep)?;
        if let Some(audio) = &audio_sb {
            self.manifest_codecs(DashTrackRole::Audio, audio.aset, audio.rep)?;
        }
        self.primary.schedule.codecs = codecs;
        self.primary.demux.set_manifest_codecs(codecs);
        self.manifest_url = Some(fetched_url.clone());
        self.static_seen = true;
        self.mpd_remaining_budget = MAX_MANIFEST_EXPANDED_SEGMENTS;
        self.queue.clear();
        self.pending_sidx_count = 0;
        self.pending_segment_base_entries.clear();
        self.record_period_events(first_period);
        let roles = [
            Some((DashTrackRole::Primary, primary_sb)),
            audio_sb.map(|a| (DashTrackRole::Audio, a)),
        ];
        for (role, sel) in roles.into_iter().flatten() {
            let base_url = plan::resolve_representation_base_url(
                fetched_url,
                &mpd,
                first_period,
                sel.aset,
                sel.rep,
            )?;
            if let Some(scope) = &self.http_scope {
                scope.resolve(fetched_url, base_url.as_str())?;
            }
            if role == DashTrackRole::Audio && self.audio.is_none() {
                self.audio = Some(DashTrackState::new(
                    self.purpose.dash_demux(self.demux_config.clone()),
                ));
            }
            if let Some(init) = sel.base.initialization.as_ref() {
                let init_url = match init.source_url.as_deref() {
                    Some(rel) => {
                        let u = plan::join_preserving_query(&base_url, rel)?;
                        if let Some(scope) = &self.http_scope {
                            scope.resolve(fetched_url, u.as_str())?;
                        }
                        u
                    }
                    None => base_url.clone(),
                };
                if let Some(r) = init.range {
                    let length = r
                        .end
                        .checked_sub(r.start)
                        .and_then(|v| v.checked_add(1))
                        .ok_or(DashClientError::InvalidManifest(
                            ManifestError::TemplateTimestampOverflow,
                        ))?;
                    self.queue.push_back(DashAction::FetchRangedInit {
                        role,
                        url: init_url,
                        byte_range: ByteSliceRange {
                            offset: r.start,
                            length,
                        },
                    });
                } else {
                    self.queue.push_back(DashAction::FetchInit {
                        role,
                        url: init_url,
                    });
                }
            }
            if let Some(idx_range) = sel.base.index_range {
                let length = idx_range
                    .end
                    .checked_sub(idx_range.start)
                    .and_then(|v| v.checked_add(1))
                    .ok_or(DashClientError::InvalidManifest(
                        ManifestError::TemplateTimestampOverflow,
                    ))?;
                self.pending_sidx_count += 1;
                self.queue.push_back(DashAction::FetchSegmentIndex {
                    role,
                    url: base_url,
                    byte_range: ByteSliceRange {
                        offset: idx_range.start,
                        length,
                    },
                });
            }
        }
        self.last_mpd = Some((fetched_url.clone(), mpd, now_unix_ms));
        Ok(())
    }

    #[inline(never)]
    fn record_period_events(&mut self, period: &dash_formats::types::Period) {
        if period.event_streams.is_empty() {
            return;
        }
        for es in &period.event_streams {
            let timescale = u128::from(es.timescale.unwrap_or(1).max(1));
            for ev in &es.events {
                let Some(content) = ev.content.as_deref() else {
                    continue;
                };
                let events = self.events.get_or_insert_with(Box::default);
                let pts = ev.presentation_time.unwrap_or(0);
                let dedup_key = (
                    es.scheme_id_uri.clone(),
                    ev.id.clone().unwrap_or_default(),
                    pts,
                );
                if !events.seen.insert(dedup_key.clone()) {
                    continue;
                }
                events.seen_order.push_back(dedup_key);
                while events.seen_order.len() > MAX_SEEN_EVENT_KEYS {
                    if let Some(old) = events.seen_order.pop_front() {
                        events.seen.remove(&old);
                    }
                }
                let raw = match base64::engine::general_purpose::STANDARD.decode(content.trim()) {
                    Ok(raw) => Bytes::from(raw),
                    Err(err) => {
                        if let Some(count) = events.failures.record() {
                            log_failure!(
                                WARN,
                                "dash.decode_event_stream",
                                &err,
                                yams_diagnostics::reason!("dash.invalid_event_base64"),
                                "skipping malformed base64 DASH EventStream payload",
                                count = count
                            );
                        }
                        continue;
                    }
                };
                let ts_ns = (u128::from(pts).saturating_mul(1_000_000_000) / timescale)
                    .min(u128::from(u64::MAX)) as u64;
                let duration_ns = ev.duration.map(|d| {
                    (u128::from(d).saturating_mul(1_000_000_000) / timescale)
                        .min(u128::from(u64::MAX)) as u64
                });
                let id = ev
                    .id
                    .as_deref()
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                events.pending_metadata.push_back(MediaFrame::Metadata {
                    timestamp_nano: ts_ns,
                    metadata: Box::new(StreamMetadata {
                        timed_event: Some(TimedStreamEvent {
                            scheme_id_uri: es.scheme_id_uri.clone(),
                            value: es.value.clone().unwrap_or_default(),
                            id,
                            duration_ns,
                            message_data: raw,
                        }),
                        ..Default::default()
                    }),
                });
            }
        }
    }

    #[inline(never)]
    fn schedule_subtitle_period(
        &mut self,
        fetched_url: &Url,
        mpd: &Mpd,
        period: &dash_formats::types::Period,
        now_unix_ms: i64,
    ) -> DashClientResult<()> {
        let Some(sub_sel) = selection::select_subtitle_for(period) else {
            return Ok(());
        };
        let base = plan::resolve_representation_base_url(
            fetched_url,
            mpd,
            period,
            sub_sel.aset,
            sub_sel.rep,
        )?;
        let mut sub_demux_cfg = self.demux_config.clone();
        sub_demux_cfg.demux.include_subtitles = true;
        let clock = timeline::PeriodClock::new(
            mpd,
            self.active_period_idx,
            now_unix_ms,
            self.evicted_period_offset_secs,
            None,
        );
        let origin = timeline::resolve_period_origin(clock, &sub_sel, None, None);
        let mut remaining_budget = self.mpd_remaining_budget;
        let window = timeline::expand_available_segments(
            clock,
            &sub_sel,
            origin,
            false,
            None,
            None,
            &mut remaining_budget,
        )?;
        let mut init_to_queue = None;
        if let Some(init_rel) = sub_sel.initialization()? {
            let init_url = plan::join_preserving_query(&base, &init_rel)?;
            if let Some(scope) = &self.http_scope {
                scope.resolve(fetched_url, init_url.as_str())?;
            }
            init_to_queue = Some(init_url);
        }
        let mut segs_to_queue = Vec::with_capacity(window.available.len());
        for seg in window.available {
            let rel = sub_sel.media(seg.number, seg.raw_time)?;
            let seg_url = plan::join_preserving_query(&base, &rel)?;
            if let Some(scope) = &self.http_scope {
                scope.resolve(fetched_url, seg_url.as_str())?;
            }
            segs_to_queue.push((seg.number, seg_url));
        }
        self.mpd_remaining_budget = remaining_budget;
        // Period changes reset the entire subtitle state. A different selected
        // rendition in the same Period also has its own numbering and init.
        let rendition = (sub_sel.aset.id, sub_sel.rep.id.clone());
        if self
            .subtitle
            .as_ref()
            .is_some_and(|sub| sub.rendition != rendition)
        {
            self.subtitle = None;
        }
        let sub = self.subtitle.get_or_insert_with(|| {
            Box::new(DashSubtitleState {
                demux: HttpFmp4DemuxEngine::new(sub_demux_cfg),
                committed_init_url: None,
                rendition,
                completed_through: None,
                awaiting_video_keyframe: false,
                progress: MediaProgress::default(),
                pending: VecDeque::new(),
            })
        });
        if let Some(init_url) = init_to_queue
            && sub.committed_init_url.as_ref() != Some(&init_url)
            && !sub
                .pending
                .iter()
                .any(|(is_init, _, u)| *is_init && u == &init_url)
        {
            sub.pending.push_back((true, 0, init_url));
        }
        // The driver commits media in order. Init has no media number and
        // must not hide a valid segment zero. Do not rescan the growing queue.
        let through = sub
            .pending
            .iter()
            .rev()
            .find_map(|(init, n, _)| (!init).then_some(*n))
            .max(sub.completed_through);
        sub.pending.extend(
            segs_to_queue
                .into_iter()
                .filter(|(number, _)| Some(*number) > through)
                .map(|(number, url)| (false, number, url)),
        );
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

    /// Only pair the two trailing live requests from the same active plan.
    /// A probe owns a different primary and must leave the fallback queue intact.
    pub(crate) fn take_chunked_companion(&mut self, role: DashTrackRole) -> Option<(Url, u64)> {
        if self.audio.is_none()
            || matches!(self.pending_layer, Some(switch::PendingLayer::Probing(_)))
            || !matches!(self.queue.front(), Some(DashAction::FetchSegment {
                role: other, chunked: true, ..
            }) if *other != role)
        {
            return None;
        }
        let DashAction::FetchSegment { url, number, .. } = self.queue.pop_front()? else {
            unreachable!("validated adjacent chunked segment")
        };
        Some((url, number))
    }

    pub(crate) fn paired_input(&mut self) -> (TrackInput<'_>, TrackResponse<'_>) {
        let audio = self.audio.as_mut().expect("a companion was scheduled");
        (
            TrackInput {
                track: self.primary.response(true, self.require_complete),
                sequencer: &mut self.sequencer,
                chunk_counter: Some(&mut self.chunks_received),
            },
            audio.response(false, self.require_complete),
        )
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
        TrackInput {
            track: track.response(role == DashTrackRole::Primary, self.require_complete),
            sequencer: &mut self.sequencer,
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
