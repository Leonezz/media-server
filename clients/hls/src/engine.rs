//! Sans-I/O HLS & Low-Latency HLS pull scheduler + fMP4/CMAF demux engine with `WireTap`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapSequencer, WireTap},
};
use hls_formats::{
    parser::parse_playlist,
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{ByteRange, InitMap, MediaRendition, MediaType, PreloadHintType, VariantStream},
};
use httpfmp4_client::engine::HttpFmp4DemuxEngine;
use media_core::MediaFrame;
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig};
use url::Url;

use crate::errors::{HlsClientError, HlsClientResult};

const MIN_RELOAD_FLOOR_SECS: f64 = 0.15;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlsAction {
    FetchInit {
        role: HlsTrackRole,
        url: Url,
        byte_range: Option<ByteRange>,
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
    Finished,
}

impl HlsAction {
    #[inline]
    pub fn role(&self) -> Option<HlsTrackRole> {
        match self {
            Self::FetchInit { role, .. }
            | Self::FetchPart { role, .. }
            | Self::FetchSegment { role, .. }
            | Self::FetchPlaylist { role, .. }
            | Self::WaitThenReload { role, .. } => Some(*role),
            Self::Finished => None,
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

struct HlsTrackState {
    role: HlsTrackRole,
    demux: HttpFmp4DemuxEngine,
    media_url: Option<Url>,
    last_media: Option<(Url, MediaPlaylist)>,
    committed_init: Option<(Url, Option<ByteRange>)>,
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
    part_target: Option<f64>,
    blocking_reload_disabled: bool,
    reloaded_for_skip: bool,
    end_list_seen: bool,
    initial_sync_done: bool,
    awaiting_independent_part: bool,
    awaiting_video_keyframe: bool,
    generation: u64,
}

impl HlsTrackState {
    fn new(role: HlsTrackRole, demux_config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            role,
            demux: HttpFmp4DemuxEngine::new(demux_config),
            media_url: None,
            last_media: None,
            committed_init: None,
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
            part_target: None,
            blocking_reload_disabled: false,
            reloaded_for_skip: false,
            end_list_seen: false,
            initial_sync_done: false,
            awaiting_independent_part: false,
            awaiting_video_keyframe: false,
            generation: 0,
        }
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
        self.consumed_segments.insert(msn);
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

    fn has_consumed_any_part_of(&self, msn: u64) -> bool {
        self.consumed_parts.iter().any(|&(m, _)| m == msn)
            || self
                .last_consumed_part
                .is_some_and(|(pm, pp)| pm > msn || (pm == msn && pp < u32::MAX))
    }

    fn is_segment_fully_consumed(&self, msn: u64) -> bool {
        self.consumed_segments.contains(&msn)
            || self.last_consumed_msn.is_some_and(|last| msn <= last)
            || self
                .last_consumed_part
                .is_some_and(|(pm, pp)| pm > msn || (pm == msn && pp == u32::MAX))
    }

    fn unchanged_backoff_delay(&self) -> Duration {
        let secs = match self.part_target {
            Some(pt) if pt > 0.0 => (pt / 2.0).max(MIN_RELOAD_FLOOR_SECS),
            _ => (self.target_duration.max(1) as f64 / 2.0).max(MIN_RELOAD_FLOOR_SECS),
        };
        Duration::from_secs_f64(secs)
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
    queue: VecDeque<HlsAction>,
    layer_generation: u64,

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
            queue: VecDeque::new(),
            layer_generation: 0,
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

    #[inline]
    pub fn layer_generation(&self) -> u64 {
        self.layer_generation
    }

    #[inline]
    pub fn track_generation(&self, role: HlsTrackRole) -> u64 {
        self.track(role)
            .map_or(self.layer_generation, |t| t.generation)
    }

    /// Push a driver-resumed reload or retry action to the front of the engine queue so per-track
    /// state remains owned by [`HlsPullEngine`] across concurrent layer switches.
    pub fn enqueue_front(&mut self, action: HlsAction) {
        self.queue.push_front(action);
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

    #[inline]
    pub fn is_at_box_boundary(&self, role: HlsTrackRole) -> bool {
        match self.track(role) {
            Some(t) => t.demux.is_at_box_boundary(),
            None => true,
        }
    }

    /// Returns `(init_boxes_received, fragments_received, media_samples_received)` for `role`
    /// so the driver can verify an HTTP 200 response actually delivered valid container content
    /// before committing segment/part progress.
    #[inline]
    pub fn track_content_counters(&self, role: HlsTrackRole) -> (u64, u64, u64) {
        match self.track(role) {
            Some(t) => (
                t.demux.init_boxes_received(),
                t.demux.fragments_received(),
                t.demux.media_samples_received(),
            ),
            None => (0, 0, 0),
        }
    }

    /// Disable LL-HLS blocking playlist reloads across active tracks.
    pub fn disable_blocking_reload(&mut self) {
        self.primary.blocking_reload_disabled = true;
        if let Some(ref mut audio) = self.audio {
            audio.blocking_reload_disabled = true;
        }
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
            self.queue.push_front(HlsAction::FetchPlaylist {
                role,
                url: strip_hls_query(&base),
            });
        }
    }

    /// Fallback when a server rejects `_HLS_msn` / `_HLS_part` blocking reload with HTTP `400`/`501`.
    pub fn handle_blocking_reload_rejected(&mut self, role: HlsTrackRole) -> HlsAction {
        self.schedule_blocking_reload_fallback(role);
        self.next_action()
    }

    /// Switch preferred variant/simulcast layer on master-playlist streams (`ClientControl::SelectLayer`).
    /// Returns `true` if a variant switch was scheduled immediately.
    pub fn set_preferred_layer(&mut self, layer: Option<String>) -> bool {
        if self.preferred_layer == layer {
            return false;
        }
        self.preferred_layer = layer;
        let (Some(master), Some(master_url)) = (self.master.clone(), self.master_url.clone())
        else {
            return false;
        };
        let Ok((new_primary, new_audio)) = self.resolve_master_targets(&master_url, &master) else {
            return false;
        };

        let mut switched = false;
        if self.primary.media_url.as_ref() != Some(&new_primary) {
            self.primary.media_url = Some(new_primary.clone());
            self.primary.last_media = None;
            self.primary.committed_init = None;
            self.primary.missing_segment_attempts.clear();
            self.primary.missing_part_attempts.clear();
            self.primary.last_progress = None;
            self.primary.pending_reload = None;
            self.primary.blocking_reload_disabled = false;
            self.primary.end_list_seen = false;
            self.primary.awaiting_independent_part = false;
            self.primary.awaiting_video_keyframe = false;
            self.primary.generation = self.primary.generation.wrapping_add(1);
            self.queue
                .retain(|a| a.role() != Some(HlsTrackRole::Primary));
            self.queue.push_front(HlsAction::FetchPlaylist {
                role: HlsTrackRole::Primary,
                url: new_primary,
            });
            switched = true;
        }

        match new_audio {
            Some(audio_url) => {
                let needs_fetch = self
                    .audio
                    .as_ref()
                    .and_then(|a| a.media_url.as_ref())
                    .is_none_or(|cur| cur != &audio_url);
                if needs_fetch {
                    let audio_track = self.audio.get_or_insert_with(|| {
                        HlsTrackState::new(HlsTrackRole::Audio, self.demux_config.clone())
                    });
                    audio_track.media_url = Some(audio_url.clone());
                    audio_track.last_media = None;
                    audio_track.committed_init = None;
                    audio_track.missing_segment_attempts.clear();
                    audio_track.missing_part_attempts.clear();
                    audio_track.last_progress = None;
                    audio_track.pending_reload = None;
                    audio_track.blocking_reload_disabled = false;
                    audio_track.end_list_seen = false;
                    audio_track.awaiting_independent_part = false;
                    audio_track.awaiting_video_keyframe = false;
                    audio_track.generation = audio_track.generation.wrapping_add(1);
                    self.queue.retain(|a| a.role() != Some(HlsTrackRole::Audio));
                    self.queue.push_back(HlsAction::FetchPlaylist {
                        role: HlsTrackRole::Audio,
                        url: audio_url,
                    });
                    switched = true;
                } else if self
                    .audio
                    .as_ref()
                    .is_some_and(|a| a.committed_init.is_none() && a.last_media.is_some())
                {
                    let has_audio_media_without_init = !self.queue.iter().any(|a| {
                        matches!(
                            a,
                            HlsAction::FetchInit {
                                role: HlsTrackRole::Audio,
                                ..
                            }
                        )
                    }) && self.queue.iter().any(|a| {
                        matches!(
                            a,
                            HlsAction::FetchSegment {
                                role: HlsTrackRole::Audio,
                                ..
                            } | HlsAction::FetchPart {
                                role: HlsTrackRole::Audio,
                                ..
                            }
                        )
                    });
                    if has_audio_media_without_init
                        && let Some((saved_url, saved_media)) =
                            self.audio.as_ref().and_then(|a| a.last_media.clone())
                    {
                        let _ = self.schedule_media_playlist(
                            HlsTrackRole::Audio,
                            &saved_url,
                            &saved_media,
                        );
                    }
                }
            }
            None if self.audio.is_some() => {
                self.audio = None;
                self.queue.retain(|a| a.role() != Some(HlsTrackRole::Audio));
                switched = true;
            }
            None => {}
        }

        if switched {
            self.layer_generation = self.layer_generation.wrapping_add(1);
        }
        switched
    }

    /// Parse a fetched `.m3u8` response (inferring role from `fetched_url` when called directly)
    /// and return the next scheduled [`HlsAction`].
    pub fn ingest_playlist(&mut self, fetched_url: &Url, body: &str) -> HlsClientResult<HlsAction> {
        let stripped = strip_hls_query(fetched_url);
        let role = if self
            .audio
            .as_ref()
            .and_then(|a| a.media_url.as_ref())
            .is_some_and(|u| u == &stripped)
        {
            HlsTrackRole::Audio
        } else {
            HlsTrackRole::Primary
        };
        self.ingest_playlist_for(role, fetched_url, body)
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
                self.queue.push_back(HlsAction::FetchPlaylist {
                    role: HlsTrackRole::Primary,
                    url: primary_url,
                });
                if let Some(a_url) = audio_url {
                    let mut a_track =
                        HlsTrackState::new(HlsTrackRole::Audio, self.demux_config.clone());
                    a_track.media_url = Some(a_url.clone());
                    self.audio = Some(a_track);
                    self.queue.push_back(HlsAction::FetchPlaylist {
                        role: HlsTrackRole::Audio,
                        url: a_url,
                    });
                } else {
                    self.audio = None;
                }
                Ok(())
            }
            HlsPlaylist::Media(media) => self.schedule_media_playlist(role, fetched_url, &media),
        }
    }

    /// Parse a fetched `.m3u8` response for a specific [`HlsTrackRole`] and return the next action.
    pub fn ingest_playlist_for(
        &mut self,
        role: HlsTrackRole,
        fetched_url: &Url,
        body: &str,
    ) -> HlsClientResult<HlsAction> {
        self.schedule_playlist_for(role, fetched_url, body)?;
        Ok(self.next_action())
    }

    pub fn next_action(&mut self) -> HlsAction {
        if let Some(next) = self.queue.pop_front() {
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

    pub fn note_init_fetched(
        &mut self,
        role: HlsTrackRole,
        url: &Url,
        byte_range: Option<ByteRange>,
        bytes_len: usize,
    ) {
        let _ = bytes_len;
        if let Some(track) = self.track_mut(role) {
            track.committed_init = Some((url.clone(), byte_range));
        }
    }

    pub fn note_segment_fetched(&mut self, role: HlsTrackRole, msn: u64) {
        self.segments_fetched += 1;
        if let Some(track) = self.track_mut(role) {
            track.missing_segment_attempts.remove(&msn);
            track.mark_segment_consumed(msn);
        }
    }

    pub fn note_part_fetched(&mut self, role: HlsTrackRole, msn: u64, part: u32) {
        self.parts_fetched += 1;
        if let Some(track) = self.track_mut(role) {
            track.missing_part_attempts.remove(&(msn, part));
            track.mark_part_consumed(msn, part);
        }
    }

    /// Record a missing full segment (`404` or empty body) for `role` and enqueue its per-track
    /// retry/recovery inside [`HlsPullEngine`] so concurrent switches on another track preserve it.
    pub fn schedule_missing_segment(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
    ) -> HlsClientResult<()> {
        let require_complete = self.require_complete;
        let (attempts, end_list_seen, backoff_delay, media_base, saved_media) = {
            let Some(track) = self.track_mut(role) else {
                return Ok(());
            };
            track.pending_reload = None;
            let attempts = {
                let slot = track.missing_segment_attempts.entry(msn).or_insert(0);
                *slot = slot.saturating_add(1);
                *slot
            };
            if attempts >= 2 && !require_complete {
                track.missing_segment_attempts.remove(&msn);
                track.mark_segment_consumed(msn);
                track.awaiting_independent_part = true;
                track.awaiting_video_keyframe = track
                    .demux
                    .file_info()
                    .is_some_and(|i| i.video_codec.is_some());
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
                self.queue.push_front(HlsAction::WaitThenReload {
                    role,
                    delay: MISSING_RETRY_DELAY,
                    url: strip_hls_query(&base),
                });
            }
            return Ok(());
        }

        if require_complete {
            self.queue.retain(|a| a.role() != Some(role));
            return Err(HlsClientError::MissingSegment { msn });
        }

        self.segments_skipped += 1;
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
            self.queue.push_front(HlsAction::WaitThenReload {
                role,
                delay: backoff_delay,
                url: strip_hls_query(&base),
            });
        }
        Ok(())
    }

    /// Recover gracefully with bounded retry + backoff when a full segment returns HTTP `404`
    /// (or return [`HlsClientError::MissingSegment`] when complete ordered delivery is required).
    pub fn handle_missing_segment(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
    ) -> HlsClientResult<HlsAction> {
        self.schedule_missing_segment(role, msn)?;
        Ok(self.next_action())
    }

    /// Record a missing partial segment (`404` or empty body) for `role` and enqueue its per-track
    /// retry/recovery inside [`HlsPullEngine`].
    pub fn schedule_missing_part(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
        part: u32,
    ) -> HlsClientResult<()> {
        let require_complete = self.require_complete;
        let (attempts, end_list_seen, backoff_delay, media_base, saved_media) = {
            let Some(track) = self.track_mut(role) else {
                return Ok(());
            };
            track.pending_reload = None;
            let attempts = {
                let slot = track.missing_part_attempts.entry((msn, part)).or_insert(0);
                *slot = slot.saturating_add(1);
                *slot
            };
            if attempts >= 2 && !require_complete {
                track.missing_part_attempts.remove(&(msn, part));
                track.mark_part_consumed(msn, part);
                track.awaiting_independent_part = true;
                track.awaiting_video_keyframe = track
                    .demux
                    .file_info()
                    .is_some_and(|i| i.video_codec.is_some());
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
                self.queue.push_front(HlsAction::WaitThenReload {
                    role,
                    delay: MISSING_RETRY_DELAY,
                    url: strip_hls_query(&base),
                });
            }
            return Ok(());
        }

        if require_complete {
            self.queue.retain(|a| a.role() != Some(role));
            return Err(HlsClientError::MissingPart { msn, part });
        }

        self.parts_skipped += 1;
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
            self.queue.push_front(HlsAction::WaitThenReload {
                role,
                delay: backoff_delay,
                url: strip_hls_query(&base),
            });
        }
        Ok(())
    }

    /// Recover gracefully with bounded retry + backoff when a partial segment returns HTTP `404`
    /// (or return [`HlsClientError::MissingPart`] when complete ordered delivery is required).
    pub fn handle_missing_part(
        &mut self,
        role: HlsTrackRole,
        msn: u64,
        part: u32,
    ) -> HlsClientResult<HlsAction> {
        self.schedule_missing_part(role, msn, part)?;
        Ok(self.next_action())
    }

    pub fn push_media_bytes<T: WireTap>(
        &mut self,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HlsClientResult<()> {
        self.push_media_bytes_for(HlsTrackRole::Primary, chunk, now, tap, out)
    }

    pub fn push_media_bytes_for<T: WireTap>(
        &mut self,
        role: HlsTrackRole,
        chunk: &[u8],
        now: Instant,
        tap: &mut T,
        out: &mut Vec<SequencedMediaFrame>,
    ) -> HlsClientResult<()> {
        let start_len = out.len();
        let sequencer = &mut self.sequencer;
        let track = match role {
            HlsTrackRole::Primary => &mut self.primary,
            HlsTrackRole::Audio => match self.audio.as_mut() {
                Some(a) => a,
                None => &mut self.primary,
            },
        };
        track
            .demux
            .push_bytes_with_sequencer(chunk, now, sequencer, tap, out)
            .map_err(map_demux_err)?;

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
        self.primary.demux.finish_eof().map_err(map_demux_err)?;
        if let Some(ref audio) = self.audio {
            audio.demux.finish_eof().map_err(map_demux_err)?;
        }
        Ok(())
    }

    fn track(&self, role: HlsTrackRole) -> Option<&HlsTrackState> {
        match role {
            HlsTrackRole::Primary => Some(&self.primary),
            HlsTrackRole::Audio => self.audio.as_ref(),
        }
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

    fn schedule_media_playlist(
        &mut self,
        role: HlsTrackRole,
        fetched_url: &Url,
        media: &MediaPlaylist,
    ) -> HlsClientResult<()> {
        let mode = self.mode;
        let require_complete = self.require_complete;
        let mut newly_skipped_segments = 0u64;
        let mut newly_skipped_parts = 0u64;
        let schedule_res: HlsClientResult<Option<Vec<HlsAction>>> = (|| {
            let Some(track) = self.track_mut(role) else {
                return Ok(None);
            };
            let cleaned_base = strip_hls_query(fetched_url);
            if track.media_url.is_none() {
                track.media_url = Some(cleaned_base.clone());
            }
            track.last_media = Some((fetched_url.clone(), media.clone()));

            // Remove any previously queued actions for this role before re-planning from the playlist.
            let mut new_actions: Vec<HlsAction> = Vec::new();
            track.end_list_seen = media.end_list;
            track.target_duration = media.target_duration.max(1);
            track.part_target = media.part_inf.map(|p| p.part_target);

            let min_window_msn = media.segments.first().map_or(media.media_sequence, |s| {
                s.sequence.min(media.media_sequence)
            });
            let trailing_msn = compute_trailing_msn(media);
            let first_present_msn = media.segments.first().map_or(trailing_msn, |s| s.sequence);

            // If a server returned an `#EXT-X-SKIP` delta playlist that omitted the `#EXT-X-MAP` we still
            // need or skipped past unconsumed segments, perform one full non-skip playlist reload
            // BEFORE evaluating missing/evicted segments or pruning retry records.
            if media.skip.is_some() {
                let missed_unconsumed = track.initial_sync_done
                    && (track
                        .next_expected_msn
                        .is_some_and(|exp| exp < first_present_msn)
                        || track
                            .last_consumed_msn
                            .is_some_and(|last| last.saturating_add(1) < first_present_msn));
                let missing_init = track.committed_init.is_none()
                    && media.init_map.is_none()
                    && media
                        .segments
                        .first()
                        .and_then(|s| s.init_map.as_ref())
                        .is_none();
                if (missed_unconsumed || missing_init) && !track.reloaded_for_skip {
                    track.reloaded_for_skip = true;
                    let reload_url = track
                        .media_url
                        .clone()
                        .unwrap_or_else(|| cleaned_base.clone());
                    track.pending_reload =
                        Some(PendingReload::Immediate(strip_hls_query(&reload_url)));
                    return Ok(Some(Vec::new()));
                }
            } else {
                track.reloaded_for_skip = false;
            }

            for seg in &media.segments {
                if !seg.parts.is_empty() {
                    let cnt = seg.parts.len() as u32;
                    track.known_segment_part_counts.insert(seg.sequence, cnt);
                    if track.next_expected_part == Some((seg.sequence, cnt)) {
                        track.mark_segment_consumed(seg.sequence);
                    }
                }
            }

            let has_video = track
                .demux
                .file_info()
                .is_some_and(|i| i.video_codec.is_some());

            // Detect uncompleted segments or partial segments that slid out of the reloaded
            // playlist window BEFORE pruning retry state!
            if track.initial_sync_done {
                let mut evicted_parts: Vec<(u64, u32)> = track
                    .missing_part_attempts
                    .keys()
                    .copied()
                    .filter(|&(pm, pp)| !playlist_contains_part(media, trailing_msn, pm, pp))
                    .collect();
                evicted_parts.sort_unstable();
                for (pm, pp) in evicted_parts {
                    if require_complete {
                        return Err(HlsClientError::MissingPart { msn: pm, part: pp });
                    }
                    track.missing_part_attempts.remove(&(pm, pp));
                    track.mark_part_consumed(pm, pp);
                    newly_skipped_parts += 1;
                    track.awaiting_independent_part = true;
                    track.awaiting_video_keyframe = has_video;
                }

                let mut evicted_segs: Vec<u64> = track
                    .missing_segment_attempts
                    .keys()
                    .copied()
                    .filter(|&m| !media.segments.iter().any(|s| s.sequence == m))
                    .collect();
                evicted_segs.sort_unstable();

                if let Some((pm, pp)) = track.next_expected_part
                    && pm < first_present_msn
                {
                    if let Some(&cnt) = track.known_segment_part_counts.get(&pm)
                        && pp < cnt
                    {
                        if require_complete {
                            return Err(HlsClientError::MissingPart { msn: pm, part: pp });
                        }
                        newly_skipped_parts += u64::from(cnt - pp);
                        track.consumed_segments.insert(pm);
                        track.awaiting_independent_part = true;
                        track.awaiting_video_keyframe = has_video;
                    } else if pp > 0 {
                        track.consumed_segments.insert(pm);
                    }
                }

                let accounted_floor = match (
                    track.last_consumed_msn,
                    track.last_consumed_part.map(|(pm, _)| pm),
                ) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let gap_start = track
                    .next_expected_msn
                    .map(|exp_msn| match accounted_floor {
                        Some(floor) => exp_msn.max(floor.saturating_add(1)),
                        None => exp_msn,
                    });

                if require_complete {
                    let mut earliest_missing = evicted_segs.first().copied();
                    if let Some(start) = gap_start
                        && start < first_present_msn
                    {
                        let mut accounted_above: Vec<u64> = track
                            .consumed_segments
                            .iter()
                            .copied()
                            .chain(track.consumed_parts.iter().map(|&(pm, _)| pm))
                            .filter(|&m| m >= start && m < first_present_msn)
                            .collect();
                        accounted_above.sort_unstable();
                        accounted_above.dedup();
                        if (accounted_above.len() as u64) < (first_present_msn - start) {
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
                    if let Some(msn) = earliest_missing {
                        return Err(HlsClientError::MissingSegment { msn });
                    }
                } else {
                    for m in evicted_segs {
                        track.missing_segment_attempts.remove(&m);
                        track.consumed_segments.insert(m);
                        newly_skipped_segments += 1;
                        track.awaiting_independent_part = true;
                        track.awaiting_video_keyframe = has_video;
                    }
                    if let Some(start) = gap_start
                        && start < first_present_msn
                    {
                        let mut accounted_above: Vec<u64> = track
                            .consumed_segments
                            .iter()
                            .copied()
                            .chain(track.consumed_parts.iter().map(|&(pm, _)| pm))
                            .filter(|&m| m >= start && m < first_present_msn)
                            .collect();
                        accounted_above.sort_unstable();
                        accounted_above.dedup();
                        let skipped_in_gap = (first_present_msn - start)
                            .saturating_sub(accounted_above.len() as u64);
                        if skipped_in_gap > 0 {
                            newly_skipped_segments += skipped_in_gap;
                            track.awaiting_independent_part = true;
                            track.awaiting_video_keyframe = has_video;
                        }
                        track.advance_consumed_watermark_to(first_present_msn - 1);
                    }
                }
            }

            track.consumed_segments.retain(|&seq| seq >= min_window_msn);
            track
                .consumed_parts
                .retain(|&(msn, _)| msn >= min_window_msn);
            track
                .known_segment_part_counts
                .retain(|&seq, _| seq >= min_window_msn);
            track
                .missing_segment_attempts
                .retain(|&seq, _| seq >= min_window_msn);
            track
                .missing_part_attempts
                .retain(|&(msn, _), _| msn >= min_window_msn);

            let current_progress = PlaylistProgress {
                trailing_msn,
                trailing_parts_len: media.trailing_parts.len(),
                last_seg_parts_len: media.segments.last().map_or(0, |s| s.parts.len()),
                end_list: media.end_list,
            };
            let advanced = track.last_progress != Some(current_progress);
            track.last_progress = Some(current_progress);

            let use_ll = mode == HlsPullMode::AutoLowLatency
                && (!media.trailing_parts.is_empty()
                    || media.segments.iter().any(|s| !s.parts.is_empty()));

            let mut active_map = media
                .init_map
                .as_ref()
                .map(|m| resolve_init_map(fetched_url, m))
                .transpose()?;
            let mut planned_init = track.committed_init.clone();

            if use_ll {
                schedule_ll_track(
                    track,
                    fetched_url,
                    media,
                    trailing_msn,
                    &mut active_map,
                    &mut planned_init,
                    &mut newly_skipped_parts,
                    &mut new_actions,
                )?;
            } else {
                schedule_standard_track(
                    track,
                    fetched_url,
                    media,
                    &mut active_map,
                    &mut planned_init,
                    &mut new_actions,
                )?;
            }

            let queued_media_count = new_actions.len();
            if !media.segments.is_empty() || !media.trailing_parts.is_empty() || media.end_list {
                track.initial_sync_done = true;
            }

            if media.end_list {
                track.pending_reload = None;
            } else {
                let base = track.media_url.as_ref().unwrap_or(&cleaned_base);
                track.pending_reload = Some(build_reload_plan(
                    mode,
                    track,
                    base,
                    media,
                    trailing_msn,
                    use_ll,
                    advanced,
                    queued_media_count,
                ));
            }
            Ok(Some(new_actions))
        })();

        self.segments_skipped += newly_skipped_segments;
        self.parts_skipped += newly_skipped_parts;
        match schedule_res {
            Ok(Some(new_actions)) => {
                self.queue.retain(|a| a.role() != Some(role));
                self.queue.extend(new_actions);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => {
                self.queue.retain(|a| a.role() != Some(role));
                Err(err)
            }
        }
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

fn compute_trailing_msn(media: &MediaPlaylist) -> u64 {
    match media.segments.last() {
        Some(last) => last.sequence.saturating_add(1),
        None => media
            .media_sequence
            .saturating_add(media.skip.as_ref().map_or(0, |s| s.skipped_segments)),
    }
}

fn playlist_contains_part(media: &MediaPlaylist, trailing_msn: u64, msn: u64, part: u32) -> bool {
    if msn == trailing_msn {
        return (part as usize) < media.trailing_parts.len();
    }
    media
        .segments
        .iter()
        .find(|s| s.sequence == msn)
        .is_some_and(|s| (part as usize) < s.parts.len())
}

fn resolve_init_map(base_url: &Url, map: &InitMap) -> HlsClientResult<(Url, Option<ByteRange>)> {
    let url = resolve_hls_url(base_url, &map.uri)?;
    let byte_range = match map.byte_range {
        Some(br) => {
            if br.length == 0 {
                return Err(HlsClientError::InvalidPlaylist(
                    "EXT-X-MAP BYTERANGE length must be non-zero",
                ));
            }
            Some(ByteRange {
                length: br.length,
                offset: Some(br.offset.unwrap_or(0)),
            })
        }
        None => None,
    };
    Ok((url, byte_range))
}

fn resolve_subrange(
    uri: &str,
    raw: Option<ByteRange>,
    cursor: &mut Option<(String, u64)>,
) -> HlsClientResult<Option<ByteRange>> {
    let Some(br) = raw else {
        *cursor = None;
        return Ok(None);
    };
    if br.length == 0 {
        return Err(HlsClientError::InvalidPlaylist(
            "HLS BYTERANGE length must be non-zero",
        ));
    }
    let start = match br.offset {
        Some(off) => off,
        None => match cursor {
            Some((prev_uri, next_off)) if prev_uri == uri => *next_off,
            _ => {
                return Err(HlsClientError::InvalidPlaylist(
                    "HLS BYTERANGE missing explicit offset without preceding sub-range on same URI",
                ));
            }
        },
    };
    let next_end = start
        .checked_add(br.length)
        .ok_or(HlsClientError::InvalidPlaylist("HLS BYTERANGE overflow"))?;
    *cursor = Some((uri.to_owned(), next_end));
    Ok(Some(ByteRange {
        length: br.length,
        offset: Some(start),
    }))
}

fn maybe_push_init(
    role: HlsTrackRole,
    active_map: &Option<(Url, Option<ByteRange>)>,
    planned_init: &mut Option<(Url, Option<ByteRange>)>,
    out: &mut Vec<HlsAction>,
) {
    if let Some(target) = active_map
        && planned_init.as_ref() != Some(target)
    {
        out.push(HlsAction::FetchInit {
            role,
            url: target.0.clone(),
            byte_range: target.1,
        });
        *planned_init = Some(target.clone());
    }
}

#[allow(clippy::too_many_arguments)]
fn schedule_ll_track(
    track: &mut HlsTrackState,
    base_url: &Url,
    media: &MediaPlaylist,
    trailing_msn: u64,
    active_map: &mut Option<(Url, Option<ByteRange>)>,
    planned_init: &mut Option<(Url, Option<ByteRange>)>,
    skipped_dependent_parts: &mut u64,
    out: &mut Vec<HlsAction>,
) -> HlsClientResult<()> {
    #[derive(Clone)]
    enum LlItem {
        FullSegment {
            msn: u64,
            url: Url,
            byte_range: Option<ByteRange>,
            map: Option<(Url, Option<ByteRange>)>,
        },
        Part {
            msn: u64,
            part: u32,
            url: Url,
            byte_range: Option<ByteRange>,
            independent: bool,
            gap: bool,
            map: Option<(Url, Option<ByteRange>)>,
        },
    }

    let mut items: Vec<LlItem> = Vec::new();
    let mut seg_range_cursor: Option<(String, u64)> = None;
    let mut part_range_cursor: Option<(String, u64)> = None;

    for seg in &media.segments {
        if let Some(ref m) = seg.init_map {
            *active_map = Some(resolve_init_map(base_url, m)?);
        }
        let seg_br = resolve_subrange(&seg.uri, seg.byte_range, &mut seg_range_cursor)?;
        if seg.parts.is_empty() {
            items.push(LlItem::FullSegment {
                msn: seg.sequence,
                url: resolve_hls_url(base_url, &seg.uri)?,
                byte_range: seg_br,
                map: active_map.clone(),
            });
        } else {
            for (idx, p) in seg.parts.iter().enumerate() {
                let p_br = resolve_subrange(&p.uri, p.byte_range, &mut part_range_cursor)?;
                items.push(LlItem::Part {
                    msn: seg.sequence,
                    part: idx as u32,
                    url: resolve_hls_url(base_url, &p.uri)?,
                    byte_range: p_br,
                    independent: p.independent,
                    gap: p.gap,
                    map: active_map.clone(),
                });
            }
        }
    }

    if let Some(ref m) = media.trailing_init_map {
        *active_map = Some(resolve_init_map(base_url, m)?);
    }
    for (idx, p) in media.trailing_parts.iter().enumerate() {
        let p_br = resolve_subrange(&p.uri, p.byte_range, &mut part_range_cursor)?;
        items.push(LlItem::Part {
            msn: trailing_msn,
            part: idx as u32,
            url: resolve_hls_url(base_url, &p.uri)?,
            byte_range: p_br,
            independent: p.independent,
            gap: p.gap,
            map: active_map.clone(),
        });
    }

    if items.is_empty() {
        return Ok(());
    }

    let start_pos = if !track.initial_sync_done && !media.end_list {
        // On live join, start from the newest independent partial segment (IDR) for immediate decode,
        // falling back to the latest item if none is marked independent.
        items
            .iter()
            .rposition(|it| match it {
                LlItem::Part {
                    independent, gap, ..
                } => *independent && !*gap,
                LlItem::FullSegment { .. } => false,
            })
            .unwrap_or_else(|| items.len().saturating_sub(1))
    } else {
        0
    };

    for item in &items[start_pos..] {
        match item {
            LlItem::FullSegment {
                msn,
                url,
                byte_range,
                map,
            } => {
                if !track.is_segment_fully_consumed(*msn) && !track.has_consumed_any_part_of(*msn) {
                    track.next_expected_msn.get_or_insert(*msn);
                    track.awaiting_independent_part = false;
                    maybe_push_init(track.role, map, planned_init, out);
                    out.push(HlsAction::FetchSegment {
                        role: track.role,
                        url: url.clone(),
                        msn: *msn,
                        byte_range: *byte_range,
                    });
                }
            }
            LlItem::Part {
                msn,
                part,
                url,
                byte_range,
                independent,
                gap,
                map,
            } => {
                let is_newer = !track.is_segment_fully_consumed(*msn)
                    && track
                        .last_consumed_part
                        .is_none_or(|last| (*msn, *part) > last);
                if !is_newer || track.consumed_parts.contains(&(*msn, *part)) {
                    continue;
                }
                if *gap {
                    track.mark_part_consumed(*msn, *part);
                    track.awaiting_independent_part = true;
                    continue;
                }
                if track.awaiting_independent_part && !*independent {
                    track.mark_part_consumed(*msn, *part);
                    *skipped_dependent_parts += 1;
                    continue;
                }
                track.next_expected_msn.get_or_insert(*msn);
                track.next_expected_part.get_or_insert((*msn, *part));
                track.awaiting_independent_part = false;
                maybe_push_init(track.role, map, planned_init, out);
                out.push(HlsAction::FetchPart {
                    role: track.role,
                    url: url.clone(),
                    msn: *msn,
                    part: *part,
                    byte_range: *byte_range,
                });
            }
        }
    }

    Ok(())
}

fn schedule_standard_track(
    track: &mut HlsTrackState,
    base_url: &Url,
    media: &MediaPlaylist,
    active_map: &mut Option<(Url, Option<ByteRange>)>,
    planned_init: &mut Option<(Url, Option<ByteRange>)>,
    out: &mut Vec<HlsAction>,
) -> HlsClientResult<()> {
    let start_idx = if !track.initial_sync_done && !media.end_list && media.segments.len() > 2 {
        media.segments.len() - 2
    } else {
        0
    };

    let mut seg_range_cursor: Option<(String, u64)> = None;
    for (idx, seg) in media.segments.iter().enumerate() {
        if let Some(ref m) = seg.init_map {
            *active_map = Some(resolve_init_map(base_url, m)?);
        }
        let seg_br = resolve_subrange(&seg.uri, seg.byte_range, &mut seg_range_cursor)?;
        if idx < start_idx {
            continue;
        }
        if !track.is_segment_fully_consumed(seg.sequence)
            && !track.has_consumed_any_part_of(seg.sequence)
        {
            track.next_expected_msn.get_or_insert(seg.sequence);
            maybe_push_init(track.role, active_map, planned_init, out);
            out.push(HlsAction::FetchSegment {
                role: track.role,
                url: resolve_hls_url(base_url, &seg.uri)?,
                msn: seg.sequence,
                byte_range: seg_br,
            });
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_reload_plan(
    mode: HlsPullMode,
    track: &HlsTrackState,
    base: &Url,
    media: &MediaPlaylist,
    trailing_msn: u64,
    use_ll: bool,
    advanced: bool,
    queued_media_count: usize,
) -> PendingReload {
    let can_block = mode == HlsPullMode::AutoLowLatency
        && !track.blocking_reload_disabled
        && media.server_control.is_some_and(|sc| sc.can_block_reload);
    let has_parts = media.part_inf.is_some()
        || !media.trailing_parts.is_empty()
        || media.segments.iter().any(|s| !s.parts.is_empty())
        || media
            .preload_hints
            .iter()
            .any(|h| h.hint_type == PreloadHintType::Part);

    let blocking_url = if can_block {
        let part_param = has_parts.then_some(media.trailing_parts.len() as u32);
        Some(with_ll_hls_query(base, trailing_msn, part_param))
    } else {
        None
    };

    // Never emit a zero-delay playlist reload when the playlist neither advanced nor queued any
    // media work (protects against servers that ignore `_HLS_msn` or return an unchanged snapshot).
    if !advanced && queued_media_count == 0 {
        return PendingReload::Delayed {
            delay: track.unchanged_backoff_delay(),
            url: blocking_url.unwrap_or_else(|| strip_hls_query(base)),
        };
    }

    if let Some(url) = blocking_url {
        return PendingReload::Immediate(url);
    }

    // RFC 8216 §6.3.4: wait target_duration when playlist advanced, or target_duration / 2 when
    // unchanged (or part_target / (part_target / 2) for non-blocking LL-HLS partial playlists).
    let delay_secs = if use_ll {
        let pt = media.part_inf.map_or(0.5, |p| p.part_target);
        if advanced { pt } else { pt / 2.0 }
    } else {
        let td = media.target_duration.max(1) as f64;
        if advanced { td } else { td / 2.0 }
    }
    .max(MIN_RELOAD_FLOOR_SECS);

    PendingReload::Delayed {
        delay: Duration::from_secs_f64(delay_secs),
        url: strip_hls_query(base),
    }
}

fn map_demux_err(err: httpfmp4_client::errors::HttpFmp4ClientError) -> HlsClientError {
    match err {
        httpfmp4_client::errors::HttpFmp4ClientError::Mp4Adapter(e) => {
            HlsClientError::Mp4Adapter(e)
        }
        httpfmp4_client::errors::HttpFmp4ClientError::ClientUtils(e) => {
            HlsClientError::ClientUtils(e)
        }
        other => HlsClientError::ClientUtils(client_utils::errors::ClientUtilsError::HttpProtocol(
            other.to_string(),
        )),
    }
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
mod tests {
    use super::*;

    #[test]
    fn hls_engine_selects_layer_preserves_query_tokens_and_prunes_consumed_window() {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some("l".to_owned()),
            Fmp4StreamDemuxConfig::default(),
        );
        let master_url =
            Url::parse("http://127.0.0.1:8000/hls/v1/live/s/master.m3u8?token=sec123").unwrap();
        let master_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"vp08\"\n\
layers/h/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"vp08\"\n\
layers/l/index.m3u8\n";
        assert_eq!(
            engine.ingest_playlist(&master_url, master_m3u8).unwrap(),
            HlsAction::FetchPlaylist {
                role: HlsTrackRole::Primary,
                url: Url::parse(
                    "http://127.0.0.1:8000/hls/v1/live/s/layers/l/index.m3u8?token=sec123"
                )
                .unwrap(),
            }
        );

        let media_url =
            Url::parse("http://127.0.0.1:8000/hls/v1/live/s/layers/l/index.m3u8?token=sec123")
                .unwrap();
        engine.note_segment_fetched(HlsTrackRole::Primary, 1);
        engine.note_part_fetched(HlsTrackRole::Primary, 2, 0);
        engine.note_segment_fetched(HlsTrackRole::Primary, 10);
        let media_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:6\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:6.0,\n\
seg_10.m4s\n\
#EXTINF:6.0,\n\
seg_11.m4s\n";
        let first = engine.ingest_playlist(&media_url, media_m3u8).unwrap();
        let expected_init =
            Url::parse("http://127.0.0.1:8000/hls/v1/live/s/layers/l/init.mp4?token=sec123")
                .unwrap();
        assert_eq!(
            first,
            HlsAction::FetchInit {
                role: HlsTrackRole::Primary,
                url: expected_init.clone(),
                byte_range: None,
            }
        );
        engine.note_init_fetched(HlsTrackRole::Primary, &expected_init, None, 128);
        assert_eq!(
            engine.next_action(),
            HlsAction::FetchSegment {
                role: HlsTrackRole::Primary,
                url: Url::parse(
                    "http://127.0.0.1:8000/hls/v1/live/s/layers/l/seg_11.m4s?token=sec123"
                )
                .unwrap(),
                msn: 11,
                byte_range: None,
            }
        );
        engine.note_segment_fetched(HlsTrackRole::Primary, 11);
        // RFC 8216 §6.3.4: advanced standard playlist waits full target_duration (6s, NOT clamped to 2s!),
        // while unchanged reload waits target_duration / 2 (3s).
        assert_eq!(
            engine.next_action(),
            HlsAction::WaitThenReload {
                role: HlsTrackRole::Primary,
                delay: Duration::from_secs(6),
                url: media_url.clone(),
            }
        );
        assert_eq!(
            engine.ingest_playlist(&media_url, media_m3u8).unwrap(),
            HlsAction::WaitThenReload {
                role: HlsTrackRole::Primary,
                delay: Duration::from_secs(3),
                url: media_url.clone(),
            }
        );
        assert!(!engine.primary.consumed_segments.contains(&1));
        assert!(!engine.primary.consumed_parts.contains(&(2, 0)));
        assert!(engine.primary.consumed_segments.contains(&10));

        // SelectLayer switches variant immediately to `h` and re-fetches `layers/h/init.mp4`.
        assert!(engine.set_preferred_layer(Some("h".to_owned())));
        assert_eq!(
            engine.next_action(),
            HlsAction::FetchPlaylist {
                role: HlsTrackRole::Primary,
                url: Url::parse(
                    "http://127.0.0.1:8000/hls/v1/live/s/layers/h/index.m3u8?token=sec123"
                )
                .unwrap(),
            }
        );
    }

    #[test]
    fn ll_hls_blocking_query_omits_part_when_no_parts_and_prevents_spin_loops() {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let url = Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8?token=t1").unwrap();

        // 1. CAN-BLOCK-RELOAD=YES without #EXT-X-PART-INF -> _HLS_msn only, NO _HLS_part!
        let m3u8_no_parts = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n\
#EXT-X-MEDIA-SEQUENCE:5\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_5.m4s\n";
        let _init = engine.ingest_playlist(&url, m3u8_no_parts).unwrap();
        let init_url = Url::parse("http://127.0.0.1:8000/hls/live/init.mp4?token=t1").unwrap();
        engine.note_init_fetched(HlsTrackRole::Primary, &init_url, None, 64);
        let _seg = engine.next_action();
        engine.note_segment_fetched(HlsTrackRole::Primary, 5);
        let reload = engine.next_action();
        assert_eq!(
            reload,
            HlsAction::FetchPlaylist {
                role: HlsTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8?token=t1&_HLS_msn=6")
                    .unwrap(),
            }
        );

        // 2. If server returns identical playlist immediately on blocking reload -> MUST emit WaitThenReload!
        let blocking_url =
            Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8?token=t1&_HLS_msn=6").unwrap();
        match engine
            .ingest_playlist(&blocking_url, m3u8_no_parts)
            .unwrap()
        {
            HlsAction::WaitThenReload { delay, .. } => {
                assert!(delay >= Duration::from_millis(150));
            }
            other => panic!("expected WaitThenReload on unchanged playlist, got {other:?}"),
        }

        // 3. HTTP 400/501 fallback disables blocking reload and strips _HLS_* params.
        let fallback = engine.handle_blocking_reload_rejected(HlsTrackRole::Primary);
        assert_eq!(
            fallback,
            HlsAction::FetchPlaylist {
                role: HlsTrackRole::Primary,
                url: url.clone(),
            }
        );

        // 4. Repeated 404 on same part/segment backs off and skips on second 404 instead of spinning.
        let m3u8_next = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:5\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_5.m4s\n\
#EXTINF:2.0,\n\
seg_6.m4s\n";
        let act1 = engine.ingest_playlist(&url, m3u8_next).unwrap();
        assert!(matches!(act1, HlsAction::FetchSegment { msn: 6, .. }));
        let retry1 = engine
            .handle_missing_segment(HlsTrackRole::Primary, 6)
            .unwrap();
        assert!(matches!(retry1, HlsAction::WaitThenReload { .. }));
        // Reload still lists seg_6 -> fetches once more -> second 404 marks seg_6 skipped!
        let act2 = engine.ingest_playlist(&url, m3u8_next).unwrap();
        assert!(matches!(act2, HlsAction::FetchSegment { msn: 6, .. }));
        let retry2 = engine
            .handle_missing_segment(HlsTrackRole::Primary, 6)
            .unwrap();
        assert!(matches!(retry2, HlsAction::WaitThenReload { .. }));
        let act3 = engine.ingest_playlist(&url, m3u8_next).unwrap();
        assert!(
            matches!(act3, HlsAction::WaitThenReload { .. }),
            "seg_6 must be skipped after second 404, got {act3:?}"
        );
    }

    #[test]
    fn vod_endlist_missing_middle_segment_and_part_handle_ordered_vs_live_recovery() {
        let url = Url::parse("http://127.0.0.1:8000/vod/index.m3u8").unwrap();
        let vod_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:1\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:1.0,\n\
seg_0.m4s\n\
#EXTINF:1.0,\n\
seg_1.m4s\n\
#EXTINF:1.0,\n\
seg_2.m4s\n\
#EXTINF:1.0,\n\
seg_3.m4s\n\
#EXT-X-ENDLIST\n";
        let init_url = Url::parse("http://127.0.0.1:8000/vod/init.mp4").unwrap();

        // 1. Ordered (`require_complete = true`): second 404 on segment #2 (`msn = 1`) explicitly reports MissingSegment!
        let mut ordered = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        )
        .with_require_complete(true);
        assert!(matches!(
            ordered.ingest_playlist(&url, vod_m3u8).unwrap(),
            HlsAction::FetchInit { .. }
        ));
        ordered.note_init_fetched(HlsTrackRole::Primary, &init_url, None, 64);
        assert!(matches!(
            ordered.next_action(),
            HlsAction::FetchSegment { msn: 0, .. }
        ));
        ordered.note_segment_fetched(HlsTrackRole::Primary, 0);
        assert!(matches!(
            ordered.next_action(),
            HlsAction::FetchSegment { msn: 1, .. }
        ));
        assert!(matches!(
            ordered
                .handle_missing_segment(HlsTrackRole::Primary, 1)
                .unwrap(),
            HlsAction::WaitThenReload { .. }
        ));
        assert!(matches!(
            ordered.ingest_playlist(&url, vod_m3u8).unwrap(),
            HlsAction::FetchSegment { msn: 1, .. }
        ));
        let err = ordered
            .handle_missing_segment(HlsTrackRole::Primary, 1)
            .unwrap_err();
        assert!(matches!(err, HlsClientError::MissingSegment { msn: 1 }));

        // 2. Live (`require_complete = false`): skips missing segment #2 (`msn = 1`) and delivers segments #3 and #4!
        let mut live = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let _ = live.ingest_playlist(&url, vod_m3u8).unwrap();
        live.note_init_fetched(HlsTrackRole::Primary, &init_url, None, 64);
        assert!(matches!(
            live.next_action(),
            HlsAction::FetchSegment { msn: 0, .. }
        ));
        live.note_segment_fetched(HlsTrackRole::Primary, 0);
        assert!(matches!(
            live.next_action(),
            HlsAction::FetchSegment { msn: 1, .. }
        ));
        assert!(matches!(
            live.handle_missing_segment(HlsTrackRole::Primary, 1)
                .unwrap(),
            HlsAction::WaitThenReload { .. }
        ));
        assert!(matches!(
            live.ingest_playlist(&url, vod_m3u8).unwrap(),
            HlsAction::FetchSegment { msn: 1, .. }
        ));
        let after_skip = live
            .handle_missing_segment(HlsTrackRole::Primary, 1)
            .unwrap();
        assert!(
            matches!(after_skip, HlsAction::FetchSegment { msn: 2, .. }),
            "expected segment 2 after skipping missing segment 1, got {after_skip:?}"
        );
        live.note_segment_fetched(HlsTrackRole::Primary, 2);
        assert!(matches!(
            live.next_action(),
            HlsAction::FetchSegment { msn: 3, .. }
        ));
        live.note_segment_fetched(HlsTrackRole::Primary, 3);
        assert_eq!(live.next_action(), HlsAction::Finished);
        assert_eq!(live.segments_skipped(), 1);

        // 3. Missing EXT-X-PART in ENDLIST playlist: Ordered fails with MissingPart; Live skips dependent part and recovers at next INDEPENDENT=YES part!
        let ll_vod_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-PART-INF:PART-TARGET=0.5\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_1.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_2.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_3.m4s\",INDEPENDENT=YES\n\
#EXTINF:2.0,\n\
seg_0.m4s\n\
#EXT-X-ENDLIST\n";

        let mut ll_ordered = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            None,
            Fmp4StreamDemuxConfig::default(),
        )
        .with_require_complete(true);
        let _ = ll_ordered.ingest_playlist(&url, ll_vod_m3u8).unwrap();
        ll_ordered.note_init_fetched(HlsTrackRole::Primary, &init_url, None, 64);
        assert!(matches!(
            ll_ordered.next_action(),
            HlsAction::FetchPart {
                msn: 0,
                part: 0,
                ..
            }
        ));
        ll_ordered.note_part_fetched(HlsTrackRole::Primary, 0, 0);
        assert!(matches!(
            ll_ordered.next_action(),
            HlsAction::FetchPart {
                msn: 0,
                part: 1,
                ..
            }
        ));
        let _ = ll_ordered
            .handle_missing_part(HlsTrackRole::Primary, 0, 1)
            .unwrap();
        let _ = ll_ordered.ingest_playlist(&url, ll_vod_m3u8).unwrap();
        let part_err = ll_ordered
            .handle_missing_part(HlsTrackRole::Primary, 0, 1)
            .unwrap_err();
        assert!(matches!(
            part_err,
            HlsClientError::MissingPart { msn: 0, part: 1 }
        ));

        let mut ll_live = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let _ = ll_live.ingest_playlist(&url, ll_vod_m3u8).unwrap();
        ll_live.note_init_fetched(HlsTrackRole::Primary, &init_url, None, 64);
        let _ = ll_live.next_action(); // part 0
        ll_live.note_part_fetched(HlsTrackRole::Primary, 0, 0);
        let _ = ll_live.next_action(); // part 1
        let _ = ll_live
            .handle_missing_part(HlsTrackRole::Primary, 0, 1)
            .unwrap();
        let _ = ll_live.ingest_playlist(&url, ll_vod_m3u8).unwrap();
        // Second 404 on part 1 skips part 1 AND dependent non-independent part 2, recovering at INDEPENDENT=YES part 3!
        let recovered = ll_live
            .handle_missing_part(HlsTrackRole::Primary, 0, 1)
            .unwrap();
        assert!(
            matches!(
                recovered,
                HlsAction::FetchPart {
                    msn: 0,
                    part: 3,
                    ..
                }
            ),
            "expected recovery at independent part (0, 3), got {recovered:?}"
        );
        ll_live.note_part_fetched(HlsTrackRole::Primary, 0, 3);
        assert_eq!(ll_live.next_action(), HlsAction::Finished);
        assert_eq!(ll_live.parts_skipped(), 2);
    }

    #[test]
    fn ll_hls_schedules_older_full_segments_before_tail_parts_and_handles_byterange_map_and_audio()
    {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let master_url = Url::parse("http://127.0.0.1:8000/hls/master.m3u8").unwrap();
        let master = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1500000,CODECS=\"avc1.42c01e,mp4a.40.2\",AUDIO=\"aud\"\n\
video/index.m3u8\n";
        assert_eq!(
            engine.ingest_playlist(&master_url, master).unwrap(),
            HlsAction::FetchPlaylist {
                role: HlsTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/hls/video/index.m3u8").unwrap(),
            }
        );

        // Video playlist: VOD/catch-up with full segment 10 (no parts, byte-range), mid-stream
        // EXT-X-MAP change before segment 11 (which has parts with arbitrary names), plus trailing part 12.0!
        let video_url = Url::parse("http://127.0.0.1:8000/hls/video/index.m3u8").unwrap();
        let video_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-PART-INF:PART-TARGET=0.5\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init1.mp4\",BYTERANGE=\"500@0\"\n\
#EXT-X-BYTERANGE:1000@500\n\
#EXTINF:2.0,\n\
archive.cmfv\n\
#EXT-X-MAP:URI=\"init2.mp4\"\n\
#EXT-X-PART:DURATION=1.0,URI=\"seg11.cmfv\",INDEPENDENT=YES,BYTERANGE=\"400@0\"\n\
#EXT-X-PART:DURATION=1.0,URI=\"seg11.cmfv\",BYTERANGE=\"600\"\n\
#EXTINF:2.0,\n\
seg11.cmfv\n\
#EXT-X-PART:DURATION=0.5,URI=\"tail_0.cmfv\",INDEPENDENT=YES\n\
#EXT-X-ENDLIST\n";

        // Next action right after ingesting Primary is Audio's initial FetchPlaylist!
        let next = engine
            .ingest_playlist_for(HlsTrackRole::Primary, &video_url, video_m3u8)
            .unwrap();
        assert_eq!(
            next,
            HlsAction::FetchPlaylist {
                role: HlsTrackRole::Audio,
                url: Url::parse("http://127.0.0.1:8000/hls/audio/index.m3u8").unwrap(),
            }
        );

        let audio_url = Url::parse("http://127.0.0.1:8000/hls/audio/index.m3u8").unwrap();
        let audio_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n\
#EXTINF:2.0,\n\
aseg10.cmfa\n\
#EXT-X-ENDLIST\n";

        let mut actions = Vec::new();
        let mut cur = engine
            .ingest_playlist_for(HlsTrackRole::Audio, &audio_url, audio_m3u8)
            .unwrap();
        while cur != HlsAction::Finished {
            actions.push(cur);
            cur = engine.next_action();
        }

        assert_eq!(
            actions,
            vec![
                HlsAction::FetchInit {
                    role: HlsTrackRole::Primary,
                    url: Url::parse("http://127.0.0.1:8000/hls/video/init1.mp4").unwrap(),
                    byte_range: Some(ByteRange {
                        length: 500,
                        offset: Some(0),
                    }),
                },
                HlsAction::FetchSegment {
                    role: HlsTrackRole::Primary,
                    url: Url::parse("http://127.0.0.1:8000/hls/video/archive.cmfv").unwrap(),
                    msn: 10,
                    byte_range: Some(ByteRange {
                        length: 1000,
                        offset: Some(500),
                    }),
                },
                HlsAction::FetchInit {
                    role: HlsTrackRole::Primary,
                    url: Url::parse("http://127.0.0.1:8000/hls/video/init2.mp4").unwrap(),
                    byte_range: None,
                },
                HlsAction::FetchPart {
                    role: HlsTrackRole::Primary,
                    url: Url::parse("http://127.0.0.1:8000/hls/video/seg11.cmfv").unwrap(),
                    msn: 11,
                    part: 0,
                    byte_range: Some(ByteRange {
                        length: 400,
                        offset: Some(0),
                    }),
                },
                HlsAction::FetchPart {
                    role: HlsTrackRole::Primary,
                    url: Url::parse("http://127.0.0.1:8000/hls/video/seg11.cmfv").unwrap(),
                    msn: 11,
                    part: 1,
                    byte_range: Some(ByteRange {
                        length: 600,
                        offset: Some(400),
                    }),
                },
                HlsAction::FetchPart {
                    role: HlsTrackRole::Primary,
                    url: Url::parse("http://127.0.0.1:8000/hls/video/tail_0.cmfv").unwrap(),
                    msn: 12,
                    part: 0,
                    byte_range: None,
                },
                HlsAction::FetchInit {
                    role: HlsTrackRole::Audio,
                    url: Url::parse("http://127.0.0.1:8000/hls/audio/ainit.mp4").unwrap(),
                    byte_range: None,
                },
                HlsAction::FetchSegment {
                    role: HlsTrackRole::Audio,
                    url: Url::parse("http://127.0.0.1:8000/hls/audio/aseg10.cmfa").unwrap(),
                    msn: 10,
                    byte_range: None,
                },
            ]
        );
    }

    #[test]
    fn live_sliding_window_large_sequence_jump_advances_watermark_in_o_window() {
        let url = Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8").unwrap();
        let make_window = |start_msn: u64| -> String {
            format!(
                "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:{start_msn}\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_{}.m4s\n\
#EXTINF:2.0,\n\
seg_{}.m4s\n\
#EXTINF:2.0,\n\
seg_{}.m4s\n",
                start_msn,
                start_msn + 1,
                start_msn + 2
            )
        };
        let init_url = Url::parse("http://127.0.0.1:8000/hls/live/init.mp4").unwrap();

        for gap in [10u64, 10_000_000u64] {
            // 1. Live mode: fixed 3-segment window jumps across `gap` missing MSNs in O(window).
            let mut live = HlsPullEngine::new(
                HlsPullMode::StandardSegments,
                None,
                Fmp4StreamDemuxConfig::default(),
            );
            let w0 = make_window(0);
            assert!(matches!(
                live.ingest_playlist(&url, &w0).unwrap(),
                HlsAction::FetchInit { .. }
            ));
            live.note_init_fetched(HlsTrackRole::Primary, &init_url, None, 64);
            while let HlsAction::FetchSegment { msn, .. } = live.next_action() {
                live.note_segment_fetched(HlsTrackRole::Primary, msn);
            }
            assert!(live.primary.consumed_segments.len() <= 3);

            // Next expected MSN is 3; reload jumps to `3 + gap`.
            let jumped_start = 3 + gap;
            let w1 = make_window(jumped_start);
            let next = live.ingest_playlist(&url, &w1).unwrap();
            assert!(matches!(
                next,
                HlsAction::FetchSegment { msn, .. } if msn == jumped_start
            ));
            assert_eq!(live.segments_skipped(), gap);
            assert!(
                live.primary.consumed_segments.len() <= 3,
                "consumed_segments size ({}) must remain bounded by window size",
                live.primary.consumed_segments.len()
            );

            // 2. Ordered mode: reports the exact earliest missing MSN (`3`) in O(window).
            let mut ordered = HlsPullEngine::new(
                HlsPullMode::StandardSegments,
                None,
                Fmp4StreamDemuxConfig::default(),
            )
            .with_require_complete(true);
            let _ = ordered.ingest_playlist(&url, &w0).unwrap();
            ordered.note_init_fetched(HlsTrackRole::Primary, &init_url, None, 64);
            while let HlsAction::FetchSegment { msn, .. } = ordered.next_action() {
                ordered.note_segment_fetched(HlsTrackRole::Primary, msn);
            }
            let err = ordered.ingest_playlist(&url, &w1).unwrap_err();
            assert!(
                matches!(err, HlsClientError::MissingSegment { msn: 3 }),
                "expected MissingSegment {{ msn: 3 }}, got {err:?}"
            );
        }
    }
}
