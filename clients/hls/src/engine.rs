//! Sans-I/O HLS & Low-Latency HLS pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

use client_utils::tap::TapSequencer;
use hls_formats::{
    parser::parse_playlist,
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{ByteRange, MediaRendition, MediaType, VariantStream},
};
use httpfmp4_client::{
    engine::HttpFmp4DemuxEngine,
    segmented::{MediaProgress, SegmentContinuation, TrackInput},
};
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use url::Url;

use crate::errors::{HlsClientError, HlsClientResult};

mod playlist;
mod segments;
mod switch;

use switch::PendingVariant;

const MIN_RELOAD_DELAY: Duration = Duration::from_millis(150);
const MISSING_RETRY_DELAY: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsPullMode {
    AutoLowLatency,
    StandardSegments,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlsTrackRole {
    Primary,
    Audio,
}

/// The same URI and range can carry a different initialization segment
/// after a discontinuity, even if its tag has left the live window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsInit {
    pub url: Url,
    pub byte_range: Option<ByteRange>,
    pub discontinuity_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsAction {
    FetchInit {
        role: HlsTrackRole,
        init: HlsInit,
    },
    FetchPart {
        role: HlsTrackRole,
        url: Url,
        msn: u64,
        part: u32,
        byte_range: Option<ByteRange>,
    },
    FetchSegment {
        role: HlsTrackRole,
        url: Url,
        msn: u64,
        byte_range: Option<ByteRange>,
    },
    FetchPlaylist {
        role: HlsTrackRole,
        url: Url,
    },
    WaitThenReload {
        role: HlsTrackRole,
        delay: Duration,
        url: Url,
    },
    /// A declared gap in ordered playback, after the valid prefix.
    MissingPart {
        role: HlsTrackRole,
        msn: u64,
        part: u32,
    },
    Finished,
}

impl HlsAction {
    #[inline]
    pub fn role(&self) -> Option<HlsTrackRole> {
        match self {
            Self::FetchInit { role, .. }
            | Self::FetchPart { role, .. }
            | Self::MissingPart { role, .. }
            | Self::FetchSegment { role, .. }
            | Self::FetchPlaylist { role, .. }
            | Self::WaitThenReload { role, .. } => Some(*role),
            Self::Finished => None,
        }
    }
}

/// Skip a part at its position in playback order. A failed request ahead
/// of it can still invalidate the entire plan.
enum Step {
    Request(HlsAction),
    Segment {
        role: HlsTrackRole,
        msn: u64,
        url: Url,
        byte_range: Option<ByteRange>,
        discontinuity_sequence: u64,
    },
    Part {
        role: HlsTrackRole,
        msn: u64,
        part: u32,
        url: Url,
        byte_range: Option<ByteRange>,
        independent: bool,
        gap: bool,
        discontinuity_sequence: u64,
    },
}

impl Step {
    pub(super) fn role(&self) -> Option<HlsTrackRole> {
        match self {
            Self::Request(action) => action.role(),
            Self::Segment { role, .. } | Self::Part { role, .. } => Some(*role),
        }
    }

    pub(super) fn msn(&self) -> Option<u64> {
        match self {
            Self::Segment { msn, .. } | Self::Part { msn, .. } => Some(*msn),
            Self::Request(
                HlsAction::FetchSegment { msn, .. }
                | HlsAction::FetchPart { msn, .. }
                | HlsAction::MissingPart { msn, .. },
            ) => Some(*msn),
            Self::Request(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlaylistProgress {
    trailing_msn: u64,
    trailing_parts_len: usize,
    last_seg_parts_len: usize,
    end_list: bool,
}

#[derive(Debug, Clone)]
enum PendingReload {
    Immediate(Url),
    Delayed { delay: Duration, url: Url },
}

pub(crate) enum MediaRequest {
    Init,
    Part(u64),
    Full(u64),
}

struct HlsTrackState {
    role: HlsTrackRole,
    demux: HttpFmp4DemuxEngine,
    media_url: Option<Url>,
    last_media: Option<(Url, MediaPlaylist)>,
    committed_init: Option<HlsInit>,
    committed_init_msn: Option<u64>,
    planned_init_msns: Vec<(HlsInit, u64)>,
    latest_observed_map: Option<(u64, HlsInit)>,
    partial: Option<(u64, u64, MediaProgress)>,
    audio_watermark: Option<(u64, MediaProgress)>,
    audio_floor: Option<(u64, u64, MediaProgress)>,
    consumed_segments: HashSet<u64>,
    consumed_parts: HashSet<(u64, u32)>,
    last_consumed_msn: Option<u64>,
    last_consumed_part: Option<(u64, u32)>,
    next_expected_msn: Option<u64>,
    next_expected_part: Option<(u64, u32)>,
    known_segment_part_counts: HashMap<u64, u32>,
    missing_segment_attempts: HashMap<u64, u8>,
    missing_part_attempts: HashMap<(u64, u32), u8>,
    last_progress: Option<PlaylistProgress>,
    pending_reload: Option<PendingReload>,
    target_duration: u64,
    reload_interval: Duration,
    blocking_reload_disabled: bool,
    reloaded_for_skip: bool,
    end_list_seen: bool,
    initial_sync_done: bool,
    observed_discontinuity_sequence: u64,
    active_discontinuity_sequence: Option<u64>,
    awaiting_independent_part: bool,
    awaiting_video_keyframe: bool,
}

impl HlsTrackState {
    fn new(role: HlsTrackRole, demux_config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            role,
            demux: HttpFmp4DemuxEngine::new(demux_config),
            media_url: None,
            last_media: None,
            committed_init: None,
            committed_init_msn: None,
            planned_init_msns: Vec::new(),
            latest_observed_map: None,
            partial: None,
            audio_watermark: None,
            audio_floor: None,
            consumed_segments: HashSet::new(),
            consumed_parts: HashSet::new(),
            last_consumed_msn: None,
            last_consumed_part: None,
            next_expected_msn: None,
            next_expected_part: None,
            known_segment_part_counts: HashMap::new(),
            missing_segment_attempts: HashMap::new(),
            missing_part_attempts: HashMap::new(),
            last_progress: None,
            pending_reload: None,
            target_duration: 2,
            reload_interval: Duration::from_secs(2),
            blocking_reload_disabled: false,
            reloaded_for_skip: false,
            end_list_seen: false,
            initial_sync_done: false,
            observed_discontinuity_sequence: 0,
            active_discontinuity_sequence: None,
            awaiting_independent_part: false,
            awaiting_video_keyframe: false,
        }
    }

    fn may_have_video(&self) -> bool {
        self.role == HlsTrackRole::Primary
            && self
                .demux
                .file_info()
                .is_none_or(|info| info.video_codec.is_some())
    }

    fn require_random_access(&mut self) {
        let video = self.may_have_video();
        self.awaiting_independent_part = video;
        self.awaiting_video_keyframe = video;
    }

    fn note_discontinuity_sequence(&mut self, disc_seq: u64) {
        if self
            .active_discontinuity_sequence
            .is_some_and(|prev| prev != disc_seq)
        {
            self.require_random_access();
        }
        self.active_discontinuity_sequence = Some(disc_seq);
    }

    fn switch_variant(&mut self, url: Url) {
        let had_progress = self.has_consumed_or_partial_media();
        self.media_url = Some(url);
        self.last_media = None;
        self.committed_init = None;
        self.committed_init_msn = None;
        self.planned_init_msns.clear();
        self.latest_observed_map = None;
        if !had_progress {
            self.partial = None;
            self.audio_watermark = None;
            self.audio_floor = None;
            self.consumed_segments.clear();
            self.consumed_parts.clear();
            self.next_expected_msn = None;
            self.next_expected_part = None;
            self.initial_sync_done = false;
        }
        // The new rendition may divide the same segment into different parts.
        self.known_segment_part_counts.clear();
        self.missing_segment_attempts.clear();
        self.missing_part_attempts.clear();
        self.last_progress = None;
        self.pending_reload = None;
        self.blocking_reload_disabled = false;
        self.end_list_seen = false;
        self.reloaded_for_skip = false;
        self.observed_discontinuity_sequence = 0;
        self.active_discontinuity_sequence = None;
        // A new primary may have different tracks. Only its own moov can
        // establish that a random access point is unnecessary.
        self.awaiting_independent_part = self.role == HlsTrackRole::Primary;
        self.awaiting_video_keyframe = self.awaiting_independent_part;
    }

    pub(super) fn uses_ll_parts(&self) -> bool {
        self.next_expected_part.is_some()
            || self.last_media.as_ref().is_some_and(|(_, m)| {
                !m.trailing_parts.is_empty() || m.segments.iter().any(|s| !s.parts.is_empty())
            })
    }

    pub(super) fn has_consumed_or_partial_media(&self) -> bool {
        self.last_consumed_msn.is_some()
            || self.last_consumed_part.is_some()
            || self.partial.is_some()
    }

    pub(super) fn has_partial_progress_on(&self, msn: u64) -> bool {
        self.partial.is_some_and(|(m, _, _)| m == msn)
            || self
                .last_consumed_part
                .is_some_and(|(pm, pp)| pm == msn && pp != u32::MAX)
            || self.consumed_parts.iter().any(|&(pm, _)| pm == msn)
    }

    pub(super) fn has_exhausted_endlist(&self) -> bool {
        if !self.end_list_seen || self.has_pending_retry() {
            return false;
        }
        let Some((_, media)) = &self.last_media else {
            return true;
        };
        for seg in &media.segments {
            if !self.is_segment_fully_consumed(seg.sequence) {
                if seg.parts.is_empty() {
                    return false;
                }
                let last_part = (seg.parts.len() - 1) as u32;
                let all_parts_done = self
                    .last_consumed_part
                    .is_some_and(|last| last >= (seg.sequence, last_part));
                if !all_parts_done {
                    return false;
                }
            }
        }
        if !media.trailing_parts.is_empty() {
            let trailing_msn = playlist::compute_trailing_msn(media);
            if !self.is_segment_fully_consumed(trailing_msn) {
                let last_part = (media.trailing_parts.len() - 1) as u32;
                let all_parts_done = self
                    .last_consumed_part
                    .is_some_and(|last| last >= (trailing_msn, last_part));
                if !all_parts_done {
                    return false;
                }
            }
        }
        true
    }

    #[inline]
    fn has_pending_retry(&self) -> bool {
        !self.missing_segment_attempts.is_empty() || !self.missing_part_attempts.is_empty()
    }

    #[inline]
    fn is_finished(&self) -> bool {
        self.end_list_seen && !self.has_pending_retry() && self.pending_reload.is_none()
    }

    /// Advance consumed segment/part watermarks across an evicted gap without inserting every
    /// skipped sequence number into `consumed_segments`.
    fn advance_consumed_watermark_to(&mut self, msn: u64) {
        self.last_consumed_msn = Some(self.last_consumed_msn.map_or(msn, |prev| prev.max(msn)));
        self.last_consumed_part = Some(match self.last_consumed_part {
            Some((pm, pp)) if pm > msn => (pm, pp),
            _ => (msn, u32::MAX),
        });
        let next_msn = msn.saturating_add(1);
        self.next_expected_msn = Some(
            self.next_expected_msn
                .map_or(next_msn, |prev| prev.max(next_msn)),
        );
        if self.next_expected_part.is_some_and(|(pm, _)| pm <= msn) {
            self.next_expected_part = None;
        }
    }

    fn mark_segment_consumed(&mut self, msn: u64) {
        if let Some((m, d, prog)) = self.partial
            && m <= msn
        {
            if self.role == HlsTrackRole::Audio && m == msn {
                self.audio_watermark = Some((d, prog));
            }
            self.partial = None;
        }
        if self.audio_floor.is_some_and(|(m, _, _)| m <= msn) {
            self.audio_floor = None;
        }
        self.consumed_segments.insert(msn);
        self.advance_consumed_watermark_to(msn);
    }

    fn mark_part_consumed(&mut self, msn: u64, part: u32) {
        self.consumed_parts.insert((msn, part));
        self.last_consumed_part = Some(match self.last_consumed_part {
            Some(prev) if prev > (msn, part) => prev,
            _ => (msn, part),
        });
        if msn > 0 {
            let prev_full = msn - 1;
            self.last_consumed_msn = Some(
                self.last_consumed_msn
                    .map_or(prev_full, |p| p.max(prev_full)),
            );
        }
        self.next_expected_msn = Some(self.next_expected_msn.map_or(msn, |prev| prev.max(msn)));
        let next_part = part.saturating_add(1);
        if let Some(&cnt) = self.known_segment_part_counts.get(&msn)
            && next_part >= cnt
        {
            self.mark_segment_consumed(msn);
        } else {
            self.next_expected_part = Some(match self.next_expected_part {
                Some(prev) if prev > (msn, next_part) => prev,
                _ => (msn, next_part),
            });
        }
    }

    fn is_segment_fully_consumed(&self, msn: u64) -> bool {
        self.consumed_segments.contains(&msn)
            || self.last_consumed_msn.is_some_and(|last| msn <= last)
            || self
                .last_consumed_part
                .is_some_and(|(pm, pp)| pm > msn || (pm == msn && pp == u32::MAX))
    }

    fn unchanged_backoff_delay(&self) -> Duration {
        (self.reload_interval / 2).max(MIN_RELOAD_DELAY)
    }
}

pub struct HlsPullEngine {
    mode: HlsPullMode,
    preferred_layer: Option<String>,
    require_complete: bool,
    demux_config: Fmp4StreamDemuxConfig,
    sequencer: TapSequencer,

    master_url: Option<Url>,
    master: Option<MasterPlaylist>,
    primary: HlsTrackState,
    audio: Option<HlsTrackState>,
    last_reloaded_role: Option<HlsTrackRole>,
    pending_variant: Option<PendingVariant>,
    queue: VecDeque<Step>,

    playlists_fetched: u64,
    segments_fetched: u64,
    parts_fetched: u64,
    segments_skipped: u64,
    parts_skipped: u64,
}

impl HlsPullEngine {
    pub fn new(
        mode: HlsPullMode,
        preferred_layer: Option<String>,
        demux_config: Fmp4StreamDemuxConfig,
    ) -> Self {
        Self {
            mode,
            preferred_layer,
            require_complete: false,
            primary: HlsTrackState::new(HlsTrackRole::Primary, demux_config.clone()),
            demux_config,
            sequencer: TapSequencer::new(),
            master_url: None,
            master: None,
            audio: None,
            last_reloaded_role: None,
            pending_variant: None,
            queue: VecDeque::new(),
            playlists_fetched: 0,
            segments_fetched: 0,
            parts_fetched: 0,
            segments_skipped: 0,
            parts_skipped: 0,
        }
    }

    /// Require complete ordered delivery without segment or partial-segment gaps (`DeliveryPolicy::Ordered`).
    pub fn with_require_complete(mut self, require_complete: bool) -> Self {
        self.require_complete = require_complete;
        self
    }

    /// Push a driver-resumed reload or retry action to the front of the engine queue so per-track
    /// state remains owned by [`HlsPullEngine`] across concurrent layer switches.
    pub(crate) fn enqueue_front(&mut self, action: HlsAction) {
        self.queue.push_front(Step::Request(action));
    }

    fn enqueue_back(&mut self, action: HlsAction) {
        self.queue.push_back(Step::Request(action));
    }

    #[inline]
    pub fn segments_skipped(&self) -> u64 {
        self.segments_skipped
    }

    #[inline]
    pub fn parts_skipped(&self) -> u64 {
        self.parts_skipped
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.primary
            .demux
            .file_info()
            .or_else(|| self.audio.as_ref().and_then(|a| a.demux.file_info()))
    }

    /// Returns merged track info across the primary and optional external audio demuxers.
    pub fn combined_file_info(&self) -> Option<Mp4FileInfo> {
        match (
            self.primary.demux.file_info(),
            self.audio.as_ref().and_then(|a| a.demux.file_info()),
        ) {
            (Some(p), Some(a)) => {
                let mut merged = p.clone();
                if merged.audio_codec.is_none() {
                    merged.audio_codec = a.audio_codec;
                    merged.audio_track_id = a.audio_track_id;
                    merged.sample_rate = a.sample_rate;
                    merged.channels = a.channels;
                }
                if merged.video_codec.is_none() {
                    merged.video_codec = a.video_codec;
                    merged.video_track_id = a.video_track_id;
                    merged.width = a.width;
                    merged.height = a.height;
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
    pub fn playlists_fetched(&self) -> u64 {
        self.playlists_fetched
    }

    #[inline]
    pub fn segments_fetched(&self) -> u64 {
        self.segments_fetched
    }

    #[inline]
    pub fn parts_fetched(&self) -> u64 {
        self.parts_fetched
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
    pub fn media_url(&self) -> Option<&Url> {
        self.primary.media_url.as_ref()
    }

    #[inline]
    pub fn media_target_duration(&self) -> u64 {
        let p = self.primary.target_duration;
        let a = self.audio.as_ref().map_or(0, |t| t.target_duration);
        p.max(a).max(1)
    }

    /// Schedule a non-blocking playlist reload at the front of the queue after a server rejects
    /// `_HLS_msn` / `_HLS_part` blocking reload with HTTP `400`/`501`.
    pub fn schedule_blocking_reload_fallback(&mut self, role: HlsTrackRole) {
        let Some(track) = self.track_mut(role) else {
            return;
        };
        track.blocking_reload_disabled = true;
        track.pending_reload = None;
        if let Some(base) = track.media_url.clone() {
            self.enqueue_front(HlsAction::FetchPlaylist {
                role,
                url: strip_hls_query(&base),
            });
        }
    }

    /// Parse a fetched `.m3u8` response for a specific [`HlsTrackRole`] and schedule next steps
    /// into the action queue without popping the first action.
    pub fn schedule_playlist_for(
        &mut self,
        role: HlsTrackRole,
        fetched_url: &Url,
        body: &str,
    ) -> HlsClientResult<()> {
        self.playlists_fetched += 1;
        match parse_playlist(body)? {
            HlsPlaylist::Master(master) => {
                if role != HlsTrackRole::Primary {
                    return Err(HlsClientError::InvalidPlaylist(
                        "unexpected master playlist on audio rendition URI",
                    ));
                }
                let (primary_url, audio_url) = self.resolve_master_targets(fetched_url, &master)?;
                self.master_url = Some(fetched_url.clone());
                self.master = Some(master);
                self.primary.media_url = Some(primary_url.clone());
                self.queue.clear();
                self.enqueue_back(HlsAction::FetchPlaylist {
                    role: HlsTrackRole::Primary,
                    url: primary_url,
                });
                if let Some(a_url) = audio_url {
                    let mut a_track =
                        HlsTrackState::new(HlsTrackRole::Audio, self.demux_config.clone());
                    a_track.media_url = Some(a_url.clone());
                    self.audio = Some(a_track);
                    self.enqueue_back(HlsAction::FetchPlaylist {
                        role: HlsTrackRole::Audio,
                        url: a_url,
                    });
                } else {
                    self.audio = None;
                }
                Ok(())
            }
            HlsPlaylist::Media(media) => {
                if role == HlsTrackRole::Primary && !self.accept_variant(&media) {
                    return Ok(());
                }
                self.schedule_media_playlist(role, fetched_url, &media)
            }
        }
    }

    pub fn next_action(&mut self) -> HlsAction {
        while let Some(step) = self.queue.pop_front() {
            let next = match step {
                Step::Segment {
                    role,
                    msn,
                    url,
                    byte_range,
                    discontinuity_sequence,
                } => {
                    let Some(track) = self.track_mut(role) else {
                        continue;
                    };
                    track.note_discontinuity_sequence(discontinuity_sequence);
                    HlsAction::FetchSegment {
                        role,
                        url,
                        msn,
                        byte_range,
                    }
                }
                Step::Part {
                    role,
                    msn,
                    part,
                    url,
                    byte_range,
                    independent,
                    gap,
                    discontinuity_sequence,
                } => {
                    let ordered = self.require_complete;
                    let Some(track) = self.track_mut(role) else {
                        continue;
                    };
                    track.note_discontinuity_sequence(discontinuity_sequence);
                    if gap && ordered {
                        return HlsAction::MissingPart { role, msn, part };
                    }
                    if gap || (!ordered && track.awaiting_independent_part && !independent) {
                        track.missing_part_attempts.remove(&(msn, part));
                        track.mark_part_consumed(msn, part);
                        track.require_random_access();
                        self.parts_skipped += 1;
                        continue;
                    }
                    HlsAction::FetchPart {
                        role,
                        msn,
                        part,
                        url,
                        byte_range,
                    }
                }
                Step::Request(action) => action,
            };
            if matches!(
                next,
                HlsAction::FetchPlaylist { .. } | HlsAction::WaitThenReload { .. }
            ) {
                self.last_reloaded_role = next.role();
            }
            return next;
        }

        let primary_done = self.primary.is_finished();
        let audio_done = self.audio.as_ref().is_none_or(HlsTrackState::is_finished);
        if primary_done && audio_done {
            return HlsAction::Finished;
        }

        // Fairly alternate reloads between Primary and Audio when both tracks are active.
        let candidate_roles: [HlsTrackRole; 2] =
            if self.last_reloaded_role == Some(HlsTrackRole::Primary) {
                [HlsTrackRole::Audio, HlsTrackRole::Primary]
            } else {
                [HlsTrackRole::Primary, HlsTrackRole::Audio]
            };

        for role in candidate_roles {
            let next_act = {
                let Some(track) = self.track_mut(role) else {
                    continue;
                };
                if track.is_finished() {
                    continue;
                }
                let Some(base) = track.media_url.clone() else {
                    continue;
                };
                let fallback_delay = if track.has_pending_retry() {
                    MISSING_RETRY_DELAY
                } else {
                    track.unchanged_backoff_delay()
                };
                match track.pending_reload.take() {
                    Some(PendingReload::Immediate(url)) => HlsAction::FetchPlaylist { role, url },
                    Some(PendingReload::Delayed { delay, url }) => {
                        HlsAction::WaitThenReload { role, delay, url }
                    }
                    None => HlsAction::WaitThenReload {
                        role,
                        delay: fallback_delay,
                        url: strip_hls_query(&base),
                    },
                }
            };
            self.last_reloaded_role = Some(role);
            return next_act;
        }

        HlsAction::Finished
    }

    pub fn note_init_fetched(&mut self, role: HlsTrackRole, init: HlsInit) {
        if let Some(track) = self.track_mut(role) {
            if track
                .committed_init
                .as_ref()
                .is_some_and(|prev| prev.discontinuity_sequence != init.discontinuity_sequence)
            {
                track.require_random_access();
            }
            track.note_discontinuity_sequence(init.discontinuity_sequence);
            if !track.may_have_video() {
                track.awaiting_independent_part = false;
                track.awaiting_video_keyframe = false;
            }
            if track
                .partial
                .is_some_and(|(_, d, _)| d != init.discontinuity_sequence)
            {
                track.partial = None;
            }
            if track
                .audio_watermark
                .is_some_and(|(d, _)| d != init.discontinuity_sequence)
            {
                track.audio_watermark = None;
            }
            if track
                .audio_floor
                .is_some_and(|(_, d, _)| d != init.discontinuity_sequence)
            {
                track.audio_floor = None;
            }
            let map_msn = track
                .planned_init_msns
                .iter()
                .rev()
                .find_map(|(planned, msn)| (planned == &init).then_some(*msn))
                .or(track.next_expected_msn);
            track.committed_init = Some(init);
            track.committed_init_msn = map_msn;
        }
    }

    pub fn note_segment_fetched(&mut self, role: HlsTrackRole, msn: u64) {
        self.segments_fetched += 1;
        if let Some(track) = self.track_mut(role) {
            track.missing_segment_attempts.remove(&msn);
            track.missing_part_attempts.retain(|&(m, _), _| m != msn);
            track.mark_segment_consumed(msn);
            track.awaiting_independent_part = false;
        }
        self.recheck_variant(role);
        self.promote_audio_reload_if_starved();
    }

    pub fn note_part_fetched(&mut self, role: HlsTrackRole, msn: u64, part: u32) {
        self.parts_fetched += 1;
        let mut segment_completed = false;
        if let Some(track) = self.track_mut(role) {
            let prev_msn = track.last_consumed_msn;
            track.missing_part_attempts.remove(&(msn, part));
            track.mark_part_consumed(msn, part);
            track.awaiting_independent_part = false;
            segment_completed = track.last_consumed_msn != prev_msn;
        }
        self.recheck_variant(role);
        if role == HlsTrackRole::Audio || segment_completed {
            self.promote_audio_reload_if_starved();
        }
    }

    /// Record a missing full segment (`404` or empty body) for `role` and enqueue its per-track
    /// retry/recovery inside [`HlsPullEngine`] so concurrent switches on another track preserve it.
    pub fn schedule_missing_segment(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
    ) -> HlsClientResult<()> {
        self.schedule_missing_media(role, msn, None)
    }

    pub fn schedule_missing_part(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
        part: u32,
    ) -> HlsClientResult<()> {
        self.schedule_missing_media(role, msn, Some(part))
    }

    fn schedule_missing_media(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
        part: Option<u32>,
    ) -> HlsClientResult<()> {
        let require_complete = self.require_complete;
        let (attempts, end_list_seen, backoff_delay, media_base, saved_media) = {
            let Some(track) = self.track_mut(role) else {
                return Ok(());
            };
            track.pending_reload = None;
            let attempts = {
                let slot = match part {
                    Some(part) => track.missing_part_attempts.entry((msn, part)).or_default(),
                    None => track.missing_segment_attempts.entry(msn).or_default(),
                };
                *slot = slot.saturating_add(1);
                *slot
            };
            if attempts >= 2 && !require_complete {
                if let Some(part) = part {
                    track.missing_part_attempts.remove(&(msn, part));
                    track.mark_part_consumed(msn, part);
                } else {
                    track.missing_segment_attempts.remove(&msn);
                    track.mark_segment_consumed(msn);
                }
                track.require_random_access();
            }
            (
                attempts,
                track.end_list_seen,
                track.unchanged_backoff_delay(),
                track.media_url.clone(),
                track.last_media.clone(),
            )
        };

        if attempts < 2 {
            self.queue.retain(|a| a.role() != Some(role));
            if let Some(base) = media_base {
                self.enqueue_front(HlsAction::WaitThenReload {
                    role,
                    delay: MISSING_RETRY_DELAY,
                    url: strip_hls_query(&base),
                });
            }
            return Ok(());
        }

        if require_complete {
            self.queue.retain(|a| a.role() != Some(role));
            return Err(match part {
                Some(part) => HlsClientError::MissingPart { msn, part },
                None => HlsClientError::MissingSegment { msn },
            });
        }

        if part.is_some() {
            self.parts_skipped += 1;
        } else {
            self.segments_skipped += 1;
        }
        if let Some((saved_url, saved_playlist)) = saved_media {
            self.schedule_media_playlist(role, &saved_url, &saved_playlist)?;
            if self.queue.iter().any(|a| a.role() == Some(role)) || end_list_seen {
                return Ok(());
            }
        } else {
            self.queue.retain(|a| a.role() != Some(role));
            if end_list_seen {
                return Ok(());
            }
        }

        if let Some(track) = self.track_mut(role) {
            track.pending_reload = None;
        }
        if let Some(base) = media_base {
            self.enqueue_front(HlsAction::WaitThenReload {
                role,
                delay: backoff_delay,
                url: strip_hls_query(&base),
            });
        }
        Ok(())
    }

    pub(crate) fn track_input(
        &mut self,
        role: HlsTrackRole,
        request: MediaRequest,
    ) -> TrackInput<'_> {
        let track = match role {
            HlsTrackRole::Primary => &mut self.primary,
            HlsTrackRole::Audio => self
                .audio
                .as_mut()
                .expect("only selected audio tracks have scheduled requests"),
        };
        let disc_seq = track.active_discontinuity_sequence.unwrap_or(0);
        let continuation = match request {
            MediaRequest::Init => SegmentContinuation::Fresh,
            MediaRequest::Part(msn) => {
                if let Some((floor_msn, floor_disc, floor_prog)) = track.audio_floor
                    && msn <= floor_msn
                    && floor_disc == disc_seq
                {
                    SegmentContinuation::Resume(floor_prog)
                } else {
                    if track
                        .partial
                        .is_some_and(|(m, d, _)| m != msn || d != disc_seq)
                    {
                        track.partial = None;
                    }
                    let (_, _, progress) =
                        track
                            .partial
                            .get_or_insert((msn, disc_seq, MediaProgress::default()));
                    SegmentContinuation::Partial(progress)
                }
            }
            MediaRequest::Full(msn) => {
                if let Some((_, _, p)) =
                    track.partial.filter(|&(m, d, _)| m == msn && d == disc_seq)
                {
                    SegmentContinuation::Resume(p)
                } else if let Some((floor_msn, floor_disc, floor_prog)) = track.audio_floor
                    && msn <= floor_msn
                    && floor_disc == disc_seq
                {
                    SegmentContinuation::Resume(floor_prog)
                } else if role == HlsTrackRole::Audio {
                    if track.audio_watermark.is_some_and(|(d, _)| d != disc_seq) {
                        track.audio_watermark = None;
                    }
                    let (_, progress) = track
                        .audio_watermark
                        .get_or_insert((disc_seq, MediaProgress::default()));
                    SegmentContinuation::Partial(progress)
                } else {
                    SegmentContinuation::Fresh
                }
            }
        };
        TrackInput {
            primary: role == HlsTrackRole::Primary,
            require_complete: self.require_complete,
            continuation,
            demux: &mut track.demux,
            sequencer: &mut self.sequencer,
            awaiting_video_keyframe: &mut track.awaiting_video_keyframe,
            chunk_counter: None,
        }
    }

    pub fn finish_eof(&self) -> HlsClientResult<()> {
        if self.require_complete {
            for track in [Some(&self.primary), self.audio.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Some(&msn) = track.missing_segment_attempts.keys().min() {
                    return Err(HlsClientError::MissingSegment { msn });
                }
                if let Some(&(msn, part)) = track.missing_part_attempts.keys().min() {
                    return Err(HlsClientError::MissingPart { msn, part });
                }
            }
        }
        self.primary.demux.finish_eof()?;
        if let Some(ref audio) = self.audio {
            audio.demux.finish_eof()?;
        }
        Ok(())
    }

    fn track_mut(&mut self, role: HlsTrackRole) -> Option<&mut HlsTrackState> {
        match role {
            HlsTrackRole::Primary => Some(&mut self.primary),
            HlsTrackRole::Audio => self.audio.as_mut(),
        }
    }

    fn resolve_master_targets(
        &self,
        master_url: &Url,
        master: &MasterPlaylist,
    ) -> HlsClientResult<(Url, Option<Url>)> {
        let variant = self.select_variant(master)?;
        let primary_url = resolve_hls_url(master_url, &variant.uri)?;
        let audio_url = if let Some(ref group_id) = variant.audio
            && let Some(rendition) = select_audio_rendition(master, group_id)
            && let Some(ref uri) = rendition.uri
        {
            let resolved = resolve_hls_url(master_url, uri)?;
            (resolved != primary_url).then_some(resolved)
        } else {
            None
        };
        Ok((primary_url, audio_url))
    }

    fn select_variant<'a>(&self, master: &'a MasterPlaylist) -> HlsClientResult<&'a VariantStream> {
        if master.variants.is_empty() {
            return Err(HlsClientError::NoVariants);
        }
        if let Some(ref wanted) = self.preferred_layer {
            let needle = format!("layers/{wanted}/");
            if let Some(found) = master
                .variants
                .iter()
                .find(|v| v.uri.contains(&needle) || v.uri == *wanted)
            {
                return Ok(found);
            }
        }
        Ok(master
            .variants
            .iter()
            .max_by_key(|v| v.bandwidth)
            .unwrap_or(&master.variants[0]))
    }
}

fn select_audio_rendition<'a>(
    master: &'a MasterPlaylist,
    group_id: &str,
) -> Option<&'a MediaRendition> {
    let mut candidates = master
        .media
        .iter()
        .filter(|r| r.media_type == MediaType::Audio && r.group_id == group_id);
    let first = candidates.next()?;
    if first.default {
        return Some(first);
    }
    let mut auto = first.autoselect.then_some(first);
    for r in candidates {
        if r.default {
            return Some(r);
        }
        if auto.is_none() && r.autoselect {
            auto = Some(r);
        }
    }
    Some(auto.unwrap_or(first))
}

/// Resolve a relative HLS URI against `base` while preserving non-`_HLS_*` query parameters
/// (e.g. `?token=...`, `?tracks=...`) on same-origin targets when not already present.
pub fn resolve_hls_url(base: &Url, uri_ref: &str) -> HlsClientResult<Url> {
    let mut resolved = base.join(uri_ref)?;
    if resolved.origin() == base.origin() && base.query().is_some() {
        let existing: HashSet<String> = resolved
            .query_pairs()
            .map(|(k, _)| k.into_owned())
            .collect();
        let inherited: Vec<(String, String)> = base
            .query_pairs()
            .filter(|(k, _)| !is_hls_directive_param(k) && !existing.contains(k.as_ref()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if !inherited.is_empty() {
            let mut pairs = resolved.query_pairs_mut();
            for (k, v) in inherited {
                pairs.append_pair(&k, &v);
            }
        }
    }
    Ok(resolved)
}

#[inline]
fn is_hls_directive_param(key: &str) -> bool {
    matches!(key, "_HLS_msn" | "_HLS_part" | "_HLS_skip") || key.starts_with("_HLS_")
}

#[inline]
pub fn has_ll_hls_blocking_query(url: &Url) -> bool {
    url.query_pairs()
        .any(|(k, _)| matches!(k.as_ref(), "_HLS_msn" | "_HLS_part"))
}

pub fn strip_hls_query(url: &Url) -> Url {
    let mut cleaned = url.clone();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_hls_directive_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        cleaned.set_query(None);
    } else {
        let mut pairs = cleaned.query_pairs_mut();
        pairs.clear();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    cleaned
}

fn with_ll_hls_query(base: &Url, msn: u64, part: Option<u32>) -> Url {
    let mut url = strip_hls_query(base);
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("_HLS_msn", &msn.to_string());
        if let Some(p) = part {
            pairs.append_pair("_HLS_part", &p.to_string());
        }
    }
    url
}

#[cfg(test)]
mod tests;
