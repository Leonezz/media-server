//! Sans-I/O HLS and LL-HLS scheduler with CMAF and MPEG-TS demuxing and `WireTap`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    time::{Duration, Instant},
};

use client_utils::tap::TapSequencer;
use hls_formats::{
    parser::parse_playlist,
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{ByteRange, KeyMethod},
};
use httpfmp4_client::{
    engine::HttpFmp4DemuxEngine,
    segmented::{LayerFailures, MediaProgress, MpegTsVideoTail, SegmentPurpose},
};
use media_core::{
    MediaFrame, StreamMetadata, SubtitleFormat, TimedStreamEvent, TimedSubtitleSample,
};
use mp4_adapter::{demux::Mp4FileInfo, live::Fmp4StreamDemuxConfig, track::ManifestCodecs};
use scte35_formats::{SCTE35_SCHEME_ID_URI, SpliceCommand, SpliceInfoSection, decode_hex_0x};
use tokio_util::bytes::Bytes;
use url::Url;
use webvtt_formats::WebVttDocument;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

use crate::errors::{HlsClientError, HlsClientResult, PlaylistError};

mod playlist;
mod response;
mod segments;
mod selection;
mod switch;

use selection::{MasterTargets, with_ll_hls_query};
pub use selection::{has_ll_hls_blocking_query, resolve_hls_url, strip_hls_query};
use switch::PendingVariant;

const MIN_RELOAD_DELAY: Duration = Duration::from_millis(150);
// Bound successful but stale companion snapshots independently of HTTP timeouts.
const MAX_STALE_INIT_RELOADS: u8 = 3;
const MISSING_RETRY_DELAY: Duration = Duration::from_millis(150);
const MAX_SEEN_EVENT_IDS: usize = 1024;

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
#[derive(Clone, PartialEq, Eq)]
pub struct HlsInit {
    pub url: Url,
    pub byte_range: Option<ByteRange>,
    pub discontinuity_sequence: u64,
}

impl fmt::Debug for HlsInit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HlsInit")
            .field("byte_range", &self.byte_range)
            .field("discontinuity_sequence", &self.discontinuity_sequence)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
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
    /// Drain only pictures proven closed on the old timeline. The step
    /// belonging to the new sequence remains queued until acknowledged.
    FinishTimeline {
        role: HlsTrackRole,
        next_sequence: u64,
    },
    /// A declared full-segment gap (`#EXT-X-GAP`) in ordered playback, after the valid prefix.
    MissingSegment {
        role: HlsTrackRole,
        msn: u64,
    },
    /// A declared gap in ordered playback, after the valid prefix.
    MissingPart {
        role: HlsTrackRole,
        msn: u64,
        part: u32,
    },
    Finished,
}

// Child URLs can inherit a signed query or carry their own stream key.
impl fmt::Debug for HlsAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FetchInit { role, init } => f
                .debug_struct("FetchInit")
                .field("role", role)
                .field("init", init)
                .finish(),
            Self::FetchPart {
                role,
                msn,
                part,
                byte_range,
                ..
            } => f
                .debug_struct("FetchPart")
                .field("role", role)
                .field("msn", msn)
                .field("part", part)
                .field("byte_range", byte_range)
                .finish_non_exhaustive(),
            Self::FetchSegment {
                role,
                msn,
                byte_range,
                ..
            } => f
                .debug_struct("FetchSegment")
                .field("role", role)
                .field("msn", msn)
                .field("byte_range", byte_range)
                .finish_non_exhaustive(),
            Self::FetchPlaylist { role, .. } => f
                .debug_struct("FetchPlaylist")
                .field("role", role)
                .finish_non_exhaustive(),
            Self::WaitThenReload { role, delay, .. } => f
                .debug_struct("WaitThenReload")
                .field("role", role)
                .field("delay", delay)
                .finish_non_exhaustive(),
            Self::FinishTimeline {
                role,
                next_sequence,
            } => f
                .debug_struct("FinishTimeline")
                .field("role", role)
                .field("next_sequence", next_sequence)
                .finish(),
            Self::MissingSegment { role, msn } => f
                .debug_struct("MissingSegment")
                .field("role", role)
                .field("msn", msn)
                .finish(),
            Self::MissingPart { role, msn, part } => f
                .debug_struct("MissingPart")
                .field("role", role)
                .field("msn", msn)
                .field("part", part)
                .finish(),
            Self::Finished => f.write_str("Finished"),
        }
    }
}

impl HlsAction {
    #[inline]
    pub fn role(&self) -> Option<HlsTrackRole> {
        match self {
            Self::FetchInit { role, .. }
            | Self::FinishTimeline { role, .. }
            | Self::FetchPart { role, .. }
            | Self::MissingSegment { role, .. }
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
    Init {
        role: HlsTrackRole,
        init: HlsInit,
        map_msn: u64,
    },
    Segment {
        role: HlsTrackRole,
        msn: u64,
        url: Url,
        byte_range: Option<ByteRange>,
        duration_secs: f64,
        gap: bool,
        discontinuity_sequence: u64,
    },
    Part {
        role: HlsTrackRole,
        msn: u64,
        part: u32,
        url: Url,
        byte_range: Option<ByteRange>,
        independent: bool,
        duration_secs: f64,
        gap: bool,
        discontinuity_sequence: u64,
    },
}

impl Step {
    fn duration_secs(&self) -> f64 {
        match self {
            Self::Segment { duration_secs, .. } | Self::Part { duration_secs, .. } => {
                *duration_secs
            }
            Self::Request(_) | Self::Init { .. } => 0.0,
        }
    }

    pub(super) fn role(&self) -> Option<HlsTrackRole> {
        match self {
            Self::Request(action) => action.role(),
            Self::Init { role, .. } | Self::Segment { role, .. } | Self::Part { role, .. } => {
                Some(*role)
            }
        }
    }

    pub(super) fn msn(&self) -> Option<u64> {
        match self {
            Self::Segment { msn, .. } | Self::Part { msn, .. } => Some(*msn),
            Self::Request(
                HlsAction::FetchSegment { msn, .. }
                | HlsAction::FetchPart { msn, .. }
                | HlsAction::MissingSegment { msn, .. }
                | HlsAction::MissingPart { msn, .. },
            ) => Some(*msn),
            Self::Init { .. } | Self::Request(_) => None,
        }
    }

    pub(super) fn discontinuity_sequence(&self) -> Option<u64> {
        match self {
            Self::Init { init, .. } => Some(init.discontinuity_sequence),
            Self::Segment {
                discontinuity_sequence,
                ..
            }
            | Self::Part {
                discontinuity_sequence,
                ..
            } => Some(*discontinuity_sequence),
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
    Media(u64),
}

/// Sample watermarks for one segment, kept through part promotion and handoff.
/// The furthest covered MSN may be ahead of video after merging external audio.
#[derive(Clone, Copy)]
struct SampleProgress {
    msn: u64,
    discontinuity: u64,
    samples: MediaProgress,
}

/// Cross-rendition scheduling uses elapsed media, never another playlist's MSN.
/// At most one segment is open. Its covered prefix survives a handoff even
/// when the target's first request overlaps that prefix or replaces all parts.
#[derive(Clone, Copy, Default)]
struct RenditionProgress {
    elapsed: Duration,
    partial: Option<PartialDuration>,
}

#[derive(Clone, Copy)]
struct PartialDuration {
    msn: u64,
    covered: Duration,
    // The end of the last part on the current rendition's grid.
    cursor: Duration,
}

impl RenditionProgress {
    fn trails(&self, peer: &Self) -> bool {
        // Match the six-decimal rounding used for EXTINF and PART boundaries.
        self.elapsed.saturating_add(Duration::from_micros(1)) < peer.elapsed
    }

    fn part(&mut self, msn: u64, parts: &[hls_formats::types::PartialSegment], index: usize) {
        let mut segment = self.partial.filter(|p| p.msn == msn).unwrap_or_else(|| {
            // Live joins can start midway through a segment. The skipped
            // prefix is covered but it did not consume playback time.
            let start = playlist::prefix_duration(parts, index).expect("validated part prefix");
            PartialDuration {
                msn,
                covered: start,
                cursor: start,
            }
        });
        segment.cursor = segment
            .cursor
            .saturating_add(Duration::from_secs_f64(parts[index].duration));
        self.elapsed = self
            .elapsed
            .saturating_add(segment.cursor.saturating_sub(segment.covered));
        segment.covered = segment.covered.max(segment.cursor);
        self.partial = Some(segment);
    }

    fn complete(&mut self, msn: u64, duration: Duration) {
        let covered = self
            .partial
            .filter(|p| p.msn == msn)
            .map_or(Duration::ZERO, |p| p.covered);
        self.elapsed = self
            .elapsed
            .saturating_add(duration.saturating_sub(covered));
        self.partial = self.partial.filter(|p| p.msn > msn);
    }
}

/// Per-segment key metadata resolved from `#EXT-X-KEY` tags in playlist order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SegmentKey {
    pub(crate) method: KeyMethod,
    pub(crate) explicit_iv: Option<[u8; 16]>,
}

impl SegmentKey {
    /// RFC 8216 §4.3.2.4 defines MSN-derived IVs strictly for `METHOD=AES-128`.
    /// `SAMPLE-AES` / `SAMPLE-AES-CTR` must rely on explicit `IV=` or container `senc`/`tenc`.
    pub(crate) fn effective_iv(&self, msn: u64) -> Option<[u8; 16]> {
        self.explicit_iv.or_else(|| match self.method {
            KeyMethod::Aes128 => Some(u128::from(msn).to_be_bytes()),
            KeyMethod::None
            | KeyMethod::SampleAes
            | KeyMethod::SampleAesCtr
            | KeyMethod::Other(_) => None,
        })
    }
}

fn parse_key_kid(uri: Option<&str>) -> Option<[u8; 16]> {
    let raw = uri?.strip_prefix("urn:mpeg:cenc:kid:")?;
    mp4_adapter::cenc::parse_kid_uuid(raw).ok()
}

struct HlsTrackState {
    role: HlsTrackRole,
    demux: HttpFmp4DemuxEngine,
    codecs: ManifestCodecs,
    media_url: Option<Url>,
    last_media: Option<(Url, MediaPlaylist)>,
    committed_init: Option<HlsInit>,
    committed_init_msn: Option<u64>,
    dispatched_init_msn: Option<u64>,
    latest_observed_map: Option<(u64, HlsInit)>,
    progress: Option<SampleProgress>,
    response_progress: Option<SampleProgress>,
    ts_tail: MpegTsVideoTail,
    consumed_segments: HashSet<u64>,
    consumed_parts: HashSet<(u64, u32)>,
    last_consumed_msn: Option<u64>,
    last_consumed_part: Option<(u64, u32)>,
    next_expected_msn: Option<u64>,
    next_expected_part: Option<(u64, u32)>,
    known_segment_part_counts: HashMap<u64, u32>,
    segment_keys: HashMap<u64, SegmentKey>,
    playback: RenditionProgress,
    missing_segment_attempts: HashMap<u64, u8>,
    missing_part_attempts: HashMap<(u64, u32), u8>,
    last_progress: Option<PlaylistProgress>,
    pending_reload: Option<PendingReload>,
    // RFC 8216 §6.3.4. This follows the rendition across queued media,
    // interrupted waits and candidate handoffs.
    reload_deadline: Option<Instant>,
    waiting_for_init: Option<(u64, u8)>,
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
    fn new(role: HlsTrackRole, demux: HttpFmp4DemuxEngine) -> Self {
        Self {
            role,
            demux,
            codecs: ManifestCodecs::default(),
            media_url: None,
            last_media: None,
            committed_init: None,
            committed_init_msn: None,
            dispatched_init_msn: None,
            latest_observed_map: None,
            progress: None,
            response_progress: None,
            ts_tail: MpegTsVideoTail::default(),
            consumed_segments: HashSet::new(),
            consumed_parts: HashSet::new(),
            last_consumed_msn: None,
            last_consumed_part: None,
            next_expected_msn: None,
            next_expected_part: None,
            known_segment_part_counts: HashMap::new(),
            segment_keys: HashMap::new(),
            playback: RenditionProgress::default(),
            missing_segment_attempts: HashMap::new(),
            missing_part_attempts: HashMap::new(),
            last_progress: None,
            pending_reload: None,
            reload_deadline: None,
            waiting_for_init: None,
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

    fn timeline_epoch(&self) -> Option<u64> {
        self.committed_init
            .as_ref()
            .map(|init| init.discontinuity_sequence)
            .or_else(|| {
                self.demux
                    .has_committed_timeline()
                    .then_some(self.active_discontinuity_sequence)
                    .flatten()
            })
    }

    fn may_have_video(&self) -> bool {
        self.role == HlsTrackRole::Primary && self.demux.has_video_track().unwrap_or(true)
    }

    fn require_random_access(&mut self) {
        let video = self.may_have_video();
        self.awaiting_independent_part = video;
        self.awaiting_video_keyframe = video;
    }

    fn skip_media(&mut self) {
        // No continuity counter is guaranteed to expose a whole missing
        // segment. Never join a buffered PES or picture across that gap.
        self.demux.reset_transport();
        self.require_random_access();
    }

    fn note_discontinuity_sequence(&mut self, disc_seq: u64) {
        if self
            .active_discontinuity_sequence
            .is_some_and(|prev| prev != disc_seq)
        {
            self.demux.reset_timeline();
            self.require_random_access();
        }
        self.active_discontinuity_sequence = Some(disc_seq);
    }

    pub(super) fn has_consumed_or_partial_media(&self) -> bool {
        self.last_consumed_msn.is_some() || self.last_consumed_part.is_some()
    }

    pub(super) fn has_partial_progress_on(&self, msn: u64) -> bool {
        self.last_consumed_part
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

    fn commit_response_progress(&mut self) {
        if let Some(progress) = self.response_progress.take() {
            self.progress = Some(progress);
        }
    }

    fn mark_segment_consumed(&mut self, msn: u64) {
        if self.consumed_segments.insert(msn) {
            // An evicted segment has no advertised duration. Its already
            // delivered prefix remains counted, with no invented remainder.
            let duration = self
                .last_media
                .as_ref()
                .and_then(|(_, media)| {
                    let idx = media
                        .segments
                        .binary_search_by_key(&msn, |s| s.sequence)
                        .ok()?;
                    Some(Duration::from_secs_f64(media.segments[idx].duration))
                })
                .unwrap_or_default();
            self.playback.complete(msn, duration);
        }
        self.advance_consumed_watermark_to(msn);
    }

    fn mark_part_consumed(&mut self, msn: u64, part: u32) {
        if self.consumed_parts.insert((msn, part))
            && let Some((_, media)) = &self.last_media
            && let Some(parts) =
                playlist::parts_at(media, msn).filter(|parts| (part as usize) < parts.len())
        {
            self.playback.part(msn, parts, part as usize);
        }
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

    fn take_reload(&mut self) -> Option<HlsAction> {
        if self.is_finished() {
            return None;
        }
        let role = self.role;
        Some(match self.pending_reload.take() {
            Some(PendingReload::Immediate(url)) => HlsAction::FetchPlaylist { role, url },
            Some(PendingReload::Delayed { delay, url }) => {
                HlsAction::WaitThenReload { role, delay, url }
            }
            None => HlsAction::WaitThenReload {
                role,
                delay: if self.has_pending_retry() {
                    MISSING_RETRY_DELAY
                } else {
                    self.unchanged_backoff_delay()
                },
                url: strip_hls_query(self.media_url.as_ref()?),
            },
        })
    }

    fn unchanged_backoff_delay(&self) -> Duration {
        (self.reload_interval / 2).max(MIN_RELOAD_DELAY)
    }
}

#[derive(Default)]
struct HlsSidecarState {
    subtitles: Option<selection::SubtitleRendition>,
    subtitle_end_list: bool,
    pending_subtitle_playlist: Option<Url>,
    pending_subtitle_segments: VecDeque<(u64, Url)>,
    // Segments are fetched serially in playlist order. Keep the completed
    // prefix across reloads even when a DVR playlist exceeds the cue cache.
    subtitle_completed_through: Option<u64>,
    seen_subtitle_cues: HashSet<(u64, u64, Option<String>, String)>,
    seen_subtitle_cue_order: VecDeque<(u64, u64, Option<String>, String)>,
    seen_date_ranges: HashSet<String>,
    seen_date_range_order: VecDeque<String>,
    pending_metadata: VecDeque<MediaFrame>,
    event_failures: FailureCount,
}

pub struct HlsPullEngine {
    mode: HlsPullMode,
    preferred_layer: Option<String>,
    require_complete: bool,
    purpose: SegmentPurpose,
    demux_config: Fmp4StreamDemuxConfig,
    sequencer: TapSequencer,

    master_url: Option<Url>,
    master: Option<MasterPlaylist>,
    primary: HlsTrackState,
    audio: Option<HlsTrackState>,
    last_reloaded_role: Option<HlsTrackRole>,
    pending_variant: Option<PendingVariant>,
    layer_failures: LayerFailures,
    queue: VecDeque<Step>,

    playlists_fetched: u64,
    segments_fetched: u64,
    parts_fetched: u64,
    segments_skipped: u64,
    parts_skipped: u64,

    pull_subtitles: bool,
    sidecars: Box<HlsSidecarState>,
}

impl HlsPullEngine {
    pub fn new(
        mode: HlsPullMode,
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
        mode: HlsPullMode,
        preferred_layer: Option<String>,
        demux_config: Fmp4StreamDemuxConfig,
        purpose: SegmentPurpose,
    ) -> Self {
        Self {
            mode,
            preferred_layer,
            require_complete: false,
            purpose,
            primary: HlsTrackState::new(
                HlsTrackRole::Primary,
                purpose.hls_demux(demux_config.clone()),
            ),
            demux_config,
            sequencer: TapSequencer::new(),
            master_url: None,
            master: None,
            audio: None,
            last_reloaded_role: None,
            pending_variant: None,
            layer_failures: LayerFailures::default(),
            queue: VecDeque::new(),
            playlists_fetched: 0,
            segments_fetched: 0,
            parts_fetched: 0,
            segments_skipped: 0,
            parts_skipped: 0,
            pull_subtitles: false,
            sidecars: Box::default(),
        }
    }

    /// Enable pulling companion `TYPE=SUBTITLES` WebVTT renditions alongside audio/video.
    pub fn with_pull_subtitles(mut self, pull_subtitles: bool) -> Self {
        self.pull_subtitles = pull_subtitles;
        self
    }

    /// Require complete ordered delivery without segment or partial-segment gaps (`DeliveryPolicy::Ordered`).
    pub fn with_require_complete(mut self, require_complete: bool) -> Self {
        self.require_complete = require_complete;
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
        self.sidecars.pending_subtitle_playlist.is_some()
            || !self.sidecars.pending_subtitle_segments.is_empty()
            || !self.sidecars.pending_metadata.is_empty()
    }

    pub fn take_pending_metadata(&mut self) -> Option<MediaFrame> {
        self.sidecars.pending_metadata.pop_front()
    }

    fn commit_subtitles(&mut self, next: Option<selection::SubtitleRendition>) {
        let sc = &mut self.sidecars;
        if sc.subtitles == next {
            return;
        }
        sc.subtitle_completed_through = None;
        sc.subtitle_end_list = false;
        sc.pending_subtitle_segments.clear();
        sc.seen_subtitle_cues.clear();
        sc.seen_subtitle_cue_order.clear();
        sc.pending_subtitle_playlist = next.as_ref().map(|rendition| rendition.url.clone());
        sc.subtitles = next;
    }

    pub fn take_pending_subtitle_playlist(&mut self) -> Option<Url> {
        self.sidecars.pending_subtitle_playlist.take()
    }

    pub fn take_pending_subtitle_segment(&mut self) -> Option<(u64, Url)> {
        self.sidecars.pending_subtitle_segments.pop_front()
    }

    #[inline(never)]
    pub fn schedule_subtitle_playlist(
        &mut self,
        fetched_url: &Url,
        body: &str,
    ) -> HlsClientResult<()> {
        let parsed = parse_playlist(body).ctx(HlsClientError::HlsFormat, |e| {
            frame!("hls.parse_subtitle_playlist", bytes = body.len()).with_reason(e.diagnostic())
        })?;
        let HlsPlaylist::Media(media) = parsed else {
            return Err(HlsClientError::InvalidPlaylist(
                PlaylistError::MasterOnAudio,
            ));
        };
        for key in media
            .segments
            .iter()
            .flat_map(|s| s.keys.iter())
            .chain(media.trailing_keys.iter())
        {
            // Subtitle segments are fetched and parsed as plaintext WebVTT with no decryption path.
            validate_hls_key(key, None)?;
        }
        let sc = &mut *self.sidecars;
        let through = sc
            .pending_subtitle_segments
            .back()
            .map(|(seq, _)| *seq)
            .max(sc.subtitle_completed_through);
        let additions = media
            .segments
            .iter()
            .filter(|seg| Some(seg.sequence) > through)
            .map(|seg| Ok((seg.sequence, resolve_hls_url(fetched_url, &seg.uri)?)))
            .collect::<HlsClientResult<Vec<_>>>()?;
        sc.subtitle_end_list = media.end_list;
        sc.pending_subtitle_segments.extend(additions);
        Ok(())
    }

    pub(crate) fn note_subtitle_segment_fetched(&mut self, seq: u64) {
        let through = &mut self.sidecars.subtitle_completed_through;
        *through = (*through).max(Some(seq));
    }

    #[inline(never)]
    pub fn schedule_subtitle_vtt(&mut self, seq: u64, body: &str) -> HlsClientResult<()> {
        self.note_subtitle_segment_fetched(seq);
        let sc = &mut *self.sidecars;
        let doc = match WebVttDocument::parse(body) {
            Ok(doc) => doc,
            Err(err) => {
                if let Some(count) = sc.event_failures.record() {
                    log_failure!(
                        WARN,
                        "hls.parse_subtitle_vtt",
                        &err,
                        err.diagnostic_or("webvtt.invalid"),
                        "skipping malformed WebVTT subtitle segment",
                        count = count
                    );
                }
                return Ok(());
            }
        };
        for cue in doc.cues {
            let key = (
                cue.start_ms,
                cue.end_ms,
                cue.id.clone(),
                cue.payload.clone(),
            );
            if !sc.seen_subtitle_cues.insert(key.clone()) {
                continue;
            }
            sc.seen_subtitle_cue_order.push_back(key);
            while sc.seen_subtitle_cue_order.len() > MAX_SEEN_EVENT_IDS {
                if let Some(old) = sc.seen_subtitle_cue_order.pop_front() {
                    sc.seen_subtitle_cues.remove(&old);
                }
            }
            sc.pending_metadata.push_back(MediaFrame::Metadata {
                timestamp_nano: cue.start_ms.saturating_mul(1_000_000),
                metadata: Box::new(StreamMetadata {
                    subtitle: Some(TimedSubtitleSample {
                        format: SubtitleFormat::WebVtt,
                        duration_ns: cue
                            .end_ms
                            .saturating_sub(cue.start_ms)
                            .saturating_mul(1_000_000),
                        cue_id: cue.id,
                        settings: cue.settings,
                        language: sc.subtitles.as_ref().and_then(|r| r.language.clone()),
                        payload: Bytes::from(cue.payload),
                    }),
                    ..Default::default()
                }),
            });
        }
        Ok(())
    }

    #[inline(never)]
    fn record_date_ranges(&mut self, media: &MediaPlaylist) {
        if media.date_ranges.is_empty() {
            return;
        }
        let anchor_ns = self
            .primary
            .progress
            .and_then(|p| p.samples.max_timestamp())
            .unwrap_or(0);
        let pdt_anchor_ms = media
            .segments
            .iter()
            .find_map(|s| s.program_date_time.as_deref())
            .and_then(parse_rfc3339_unix_ms);
        let sc = &mut *self.sidecars;
        for dr in &media.date_ranges {
            let Some(hex) = dr
                .scte35_out
                .as_deref()
                .or(dr.scte35_in.as_deref())
                .or(dr.scte35_cmd.as_deref())
            else {
                continue;
            };
            if !sc.seen_date_ranges.insert(dr.id.clone()) {
                continue;
            }
            sc.seen_date_range_order.push_back(dr.id.clone());
            while sc.seen_date_range_order.len() > MAX_SEEN_EVENT_IDS {
                if let Some(old) = sc.seen_date_range_order.pop_front() {
                    sc.seen_date_ranges.remove(&old);
                }
            }
            let raw = match decode_hex_0x(hex) {
                Ok(raw) => raw,
                Err(err) => {
                    if let Some(count) = sc.event_failures.record() {
                        log_failure!(
                            WARN,
                            "hls.decode_scte35_daterange",
                            &err,
                            err.diagnostic_or("scte35.invalid_hex"),
                            "skipping malformed SCTE-35 EXT-X-DATERANGE payload",
                            count = count
                        );
                    }
                    continue;
                }
            };
            let parsed_section = match SpliceInfoSection::decode_exact(raw.clone()) {
                Ok(sec) => Some(sec),
                Err(err) => {
                    if let Some(count) = sc.event_failures.record() {
                        log_failure!(
                            WARN,
                            "hls.parse_scte35_daterange",
                            &err,
                            err.diagnostic_or("scte35.invalid_section"),
                            "could not decode SCTE-35 section inside EXT-X-DATERANGE",
                            count = count
                        );
                    }
                    None
                }
            };
            let id = parsed_section
                .as_ref()
                .and_then(|sec| match &sec.command {
                    SpliceCommand::SpliceInsert(ins) => Some(ins.splice_event_id),
                    _ => None,
                })
                .unwrap_or(0);
            let scte_pts_ns = parsed_section.as_ref().and_then(|sec| {
                let raw_pts = match &sec.command {
                    SpliceCommand::SpliceInsert(ins) => ins.splice_time.and_then(|t| t.pts_time),
                    SpliceCommand::TimeSignal(t) => t.pts_time,
                    _ => None,
                }?;
                let adjusted = raw_pts.wrapping_add(sec.pts_adjustment) & ((1u64 << 33) - 1);
                Some((u128::from(adjusted).saturating_mul(1_000_000_000) / 90_000) as u64)
            });
            let event_ts_ns = pdt_anchor_ms
                .zip(parse_rfc3339_unix_ms(&dr.start_date))
                .map(|(base_ms, start_ms)| {
                    let delta_ns = i128::from(start_ms - base_ms).saturating_mul(1_000_000);
                    i128::from(anchor_ns)
                        .saturating_add(delta_ns)
                        .clamp(0, i128::from(u64::MAX)) as u64
                })
                .or(scte_pts_ns)
                .unwrap_or(anchor_ns);
            let duration_ns = dr
                .duration
                .or(dr.planned_duration)
                .filter(|d| d.is_finite() && *d >= 0.0)
                .map(|d| (d * 1_000_000_000.0).min(u64::MAX as f64) as u64);
            sc.pending_metadata.push_back(MediaFrame::Metadata {
                timestamp_nano: event_ts_ns,
                metadata: Box::new(StreamMetadata {
                    timed_event: Some(TimedStreamEvent {
                        scheme_id_uri: SCTE35_SCHEME_ID_URI.to_owned(),
                        value: dr.class.clone().unwrap_or_default(),
                        id,
                        duration_ns,
                        message_data: raw,
                    }),
                    ..Default::default()
                }),
            });
        }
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
        httpfmp4_client::segmented::combined_file_info(
            self.primary.demux.file_info(),
            self.audio.as_ref().and_then(|a| a.demux.file_info()),
        )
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
    pub(crate) fn media_samples_received(&self) -> u64 {
        self.primary.demux.media_samples_received()
            + self
                .audio
                .as_ref()
                .map_or(0, |a| a.demux.media_samples_received())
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
        self.schedule_playlist(role, fetched_url, body, None)
    }

    pub(crate) fn remaining_reload_wait(
        &self,
        role: HlsTrackRole,
        delay: Duration,
        now: Instant,
    ) -> Duration {
        let track = match role {
            HlsTrackRole::Primary => Some(&self.primary),
            HlsTrackRole::Audio => self.audio.as_ref(),
        };
        let Some(track) = track else { return delay };
        let Some(deadline) = track.reload_deadline else {
            return delay;
        };
        let remaining = deadline.saturating_duration_since(now);
        if track.has_pending_retry() {
            remaining.max(delay)
        } else {
            remaining
        }
    }

    pub(crate) fn schedule_playlist(
        &mut self,
        role: HlsTrackRole,
        fetched_url: &Url,
        body: &str,
        started: Option<Instant>,
    ) -> HlsClientResult<()> {
        self.playlists_fetched += 1;
        let parsed = parse_playlist(body).ctx(HlsClientError::HlsFormat, |e| {
            let role = match role {
                HlsTrackRole::Primary => "primary",
                HlsTrackRole::Audio => "audio",
            };
            frame!(
                "hls.parse_playlist",
                role,
                fetch = self.playlists_fetched,
                bytes = body.len()
            )
            .with_reason(e.diagnostic())
        })?;
        match parsed {
            HlsPlaylist::Master(_) if self.abandon_variant_probe(role) => Ok(()),
            HlsPlaylist::Master(master) => {
                if role != HlsTrackRole::Primary {
                    return Err(HlsClientError::InvalidPlaylist(
                        PlaylistError::MasterOnAudio,
                    ));
                }
                for key in &master.session_keys {
                    validate_hls_key(key, Some(&self.demux_config.demux.cenc_keys))?;
                }
                let MasterTargets {
                    primary: primary_url,
                    audio: audio_url,
                    codecs,
                    subtitles,
                } = self.resolve_master_targets(
                    self.preferred_layer.as_deref(),
                    fetched_url,
                    &master,
                )?;
                if self.pull_subtitles {
                    self.commit_subtitles(subtitles);
                }
                if self.primary.codecs != codecs {
                    // A new master may keep the same map URL or even change
                    // transport. Require a fresh initialization in either case.
                    self.primary.committed_init = None;
                    self.primary.latest_observed_map = None;
                    self.primary.codecs = codecs;
                    if self.primary.demux.is_mpegts() {
                        self.primary
                            .demux
                            .adopt(self.purpose.hls_demux(self.demux_config.clone()));
                    }
                    self.primary.demux.set_manifest_codecs(codecs);
                }
                self.master_url = Some(fetched_url.clone());
                self.master = Some(master);
                self.primary.media_url = Some(primary_url.clone());
                self.queue.clear();
                self.enqueue_back(HlsAction::FetchPlaylist {
                    role: HlsTrackRole::Primary,
                    url: primary_url,
                });
                if let Some(a_url) = audio_url {
                    let mut a_track = HlsTrackState::new(
                        HlsTrackRole::Audio,
                        self.purpose.hls_demux(self.demux_config.clone()),
                    );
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
                if self.purpose.requires_static_manifest() && !media.end_list {
                    return Err(HlsClientError::InvalidPlaylist(
                        PlaylistError::MissingEndList,
                    ));
                }
                for key in media
                    .segments
                    .iter()
                    .flat_map(|s| s.keys.iter())
                    .chain(media.trailing_keys.iter())
                {
                    validate_hls_key(key, Some(&self.demux_config.demux.cenc_keys))?;
                }
                if self.is_variant_probe(role) {
                    return self.stage_candidate(role, fetched_url, &media, started);
                }
                self.schedule_media_playlist(role, fetched_url, &media, started)?;
                if role == HlsTrackRole::Primary {
                    self.record_date_ranges(&media);
                    if let Some(subtitles) = &self.sidecars.subtitles
                        && !self.sidecars.subtitle_end_list
                        && self.sidecars.pending_subtitle_playlist.is_none()
                    {
                        self.sidecars.pending_subtitle_playlist = Some(subtitles.url.clone());
                    }
                    self.promote_audio_reload_if_starved();
                }
                Ok(())
            }
        }
    }

    // Sorting can only coordinate work already present in the two snapshots.
    // Before even resetting one decoder for a new epoch, let a lagging live
    // peer publish its MAP. An exhausted ENDLIST cannot supply another init.
    fn next_ready_step(&mut self) -> Option<Step> {
        let step = self.next_switch_step().or_else(|| self.queue.pop_front())?;
        let Some(epoch) = step.discontinuity_sequence() else {
            return Some(step);
        };
        let track = match (step.role(), &mut self.audio) {
            (Some(HlsTrackRole::Primary), Some(audio)) => audio,
            (Some(HlsTrackRole::Audio), _) => &mut self.primary,
            _ => return Some(step),
        };
        if track.pending_reload.is_none()
            || track.timeline_epoch().is_some_and(|ready| ready >= epoch)
            || self.queue.iter().any(|s| s.role() == Some(track.role))
        {
            return Some(step);
        }
        let Some(reload) = track.take_reload() else {
            return Some(step);
        };
        let stale = track
            .waiting_for_init
            .filter(|(disc, _)| *disc == epoch)
            .map_or(0, |(_, n)| n);
        track.waiting_for_init = Some((epoch, stale));
        self.queue.push_front(step);
        Some(Step::Request(reload))
    }

    pub fn next_action(&mut self) -> HlsAction {
        while let Some(step) = self.next_ready_step() {
            if let Some(role) = step.role()
                && let Some(next_sequence) = step.discontinuity_sequence()
                && let Some(track) = self.track_mut(role)
                && track
                    .active_discontinuity_sequence
                    .is_some_and(|old| old != next_sequence)
                && track.demux.has_pending_video()
            {
                self.queue.push_front(step);
                return HlsAction::FinishTimeline {
                    role,
                    next_sequence,
                };
            }
            let next = match step {
                Step::Init {
                    role,
                    init,
                    map_msn,
                } => {
                    let Some(track) = self.track_mut(role) else {
                        continue;
                    };
                    track.note_discontinuity_sequence(init.discontinuity_sequence);
                    track.dispatched_init_msn = Some(map_msn);
                    HlsAction::FetchInit { role, init }
                }
                Step::Segment {
                    role,
                    msn,
                    url,
                    byte_range,
                    gap,
                    discontinuity_sequence,
                    ..
                } => {
                    let ordered = self.require_complete;
                    let Some(track) = self.track_mut(role) else {
                        continue;
                    };
                    track.note_discontinuity_sequence(discontinuity_sequence);
                    if gap && ordered {
                        return HlsAction::MissingSegment { role, msn };
                    }
                    if gap {
                        track.missing_segment_attempts.remove(&msn);
                        track.missing_part_attempts.retain(|&(m, _), _| m != msn);
                        track.mark_segment_consumed(msn);
                        track.skip_media();
                        self.segments_skipped += 1;
                        continue;
                    }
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
                    ..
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
                        track.skip_media();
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
            if let Some(action) = self.track_mut(role).and_then(HlsTrackState::take_reload) {
                self.last_reloaded_role = Some(role);
                return action;
            }
        }

        HlsAction::Finished
    }

    fn track_mut(&mut self, role: HlsTrackRole) -> Option<&mut HlsTrackState> {
        match role {
            HlsTrackRole::Primary => Some(&mut self.primary),
            HlsTrackRole::Audio => self.audio.as_mut(),
        }
    }
}

fn validate_hls_key(
    key: &hls_formats::types::EncryptionKey,
    cenc_keys: Option<&mp4_adapter::cenc::CencKeyRing>,
) -> HlsClientResult<()> {
    match &key.method {
        KeyMethod::None => Ok(()),
        KeyMethod::SampleAesCtr | KeyMethod::SampleAes => {
            let Some(ring) = cenc_keys.filter(|ring| !ring.is_empty()) else {
                return Err(HlsClientError::EncryptedStream {
                    method: key.method.as_str().to_owned(),
                });
            };
            if let Some(kid) = parse_key_kid(key.uri.as_deref())
                && ring.get(&kid).is_none()
            {
                return Err(HlsClientError::EncryptedStream {
                    method: key.method.as_str().to_owned(),
                });
            }
            Ok(())
        }
        KeyMethod::Aes128 | KeyMethod::Other(_) => Err(HlsClientError::UnsupportedKeyMethod {
            method: key.method.as_str().to_owned(),
        }),
    }
}

/// Minimal RFC 3339 timestamp parser returning Unix epoch milliseconds without extra dependencies.
fn parse_rfc3339_unix_ms(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't' | b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour >= 24
        || min >= 60
        || sec >= 60
    {
        return None;
    }
    let mut rest = s.get(19..)?;
    let mut millis = 0i64;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(|c| c.is_ascii_digit()).count();
        if digits_len == 0 {
            return None;
        }
        let frac = &after_dot[..digits_len];
        let mut scale = 100i64;
        for ch in frac.bytes().take(3) {
            millis += i64::from(ch - b'0') * scale;
            scale /= 10;
        }
        rest = &after_dot[digits_len..];
    }
    let tz_offset_secs = if rest.eq_ignore_ascii_case("z") {
        0i64
    } else if rest.len() == 6
        && matches!(rest.as_bytes()[0], b'+' | b'-')
        && rest.as_bytes()[3] == b':'
    {
        let sign = if rest.as_bytes()[0] == b'+' {
            1i64
        } else {
            -1i64
        };
        let th: i64 = rest.get(1..3)?.parse().ok()?;
        let tm: i64 = rest.get(4..6)?.parse().ok()?;
        if th >= 24 || tm >= 60 {
            return None;
        }
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    let total_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?
        .checked_sub(tz_offset_secs)?;
    total_secs.checked_mul(1_000)?.checked_add(millis)
}

/// Howard Hinnant's civil-from-days inverse converting UTC Gregorian date to days since 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(m);
    let d = i64::from(d);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests;
