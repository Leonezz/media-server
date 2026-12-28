//! Shared HLS segment store with CMAF partial segments and LL-DASH snapshots.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::{SegmentFormat, transport::TransportSegment};

mod retention;
pub(super) use retention::MAX_WINDOW_BYTES;
pub use retention::WindowLimit;
use retention::{Retention, StoredSegment, hls_duration_ns};

use base64::Engine as _;
use chrono::{DateTime, SecondsFormat};
use dash_formats::types::{DashEvent, SegmentTimelineEntry};
use hls_formats::{
    playlist::MediaPlaylist,
    types::{
        DateRange, EncryptionKey, InitMap, KeyMethod, MediaSegment, PartInf, PartialSegment,
        PreloadHint, PreloadHintType, ServerControl,
    },
};
use media_core::{SubtitleFormat, TimedStreamEvent, TimedSubtitleSample};
use mp4_adapter::{
    cenc::{CencScheme, format_kid_uuid},
    cmaf::{CmafEvent, CmafInitSegment, CmafMediaTrack, CmafPart, CmafSegment, CmafTrackSpans},
    mux::encode_styp_box,
    subtitle::CmafSubtitleSegmenter,
};
use scte35_formats::{SCTE35_SCHEME_ID_URI, SpliceInfoSection, encode_hex_0x};
use wire_codec::WireDecode;

#[derive(Debug, Clone)]
pub struct DashSubtitleSnapshot {
    pub format: SubtitleFormat,
    pub codec: &'static str,
    pub language: Option<String>,
    pub bandwidth_bps: u64,
}

/// First visible ordinal on each projected track. A silent track contributes
/// no DASH segment and consumes no number, even when its peer advances.
#[derive(Debug, Default, Clone, Copy)]
pub struct DashTrackNumbers {
    video: u64,
    audio: u64,
}

impl DashTrackNumbers {
    pub fn get(self, kind: CmafMediaTrack) -> u64 {
        match kind {
            CmafMediaTrack::Video => self.video,
            CmafMediaTrack::Audio => self.audio,
        }
    }

    fn retire(&mut self, tracks: CmafTrackSpans) {
        self.video += u64::from(tracks.get(CmafMediaTrack::Video).is_some());
        self.audio += u64::from(tracks.get(CmafMediaTrack::Audio).is_some());
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DashSegmentLookup {
    Complete(Bytes),
    Active(u64),
    Pending,
    Missing,
}

#[derive(Debug, Clone)]
pub struct DashWindowSnapshot {
    pub init: CmafInitSegment,
    pub bandwidth_bps: u64,
    pub availability_start_unix_ms: i64,
    pub start_number: u64,
    pub timeline: Vec<SegmentTimelineEntry>,
    pub track_numbers: DashTrackNumbers,
    /// Per-track presentation intervals and measured payloads aligned to the
    /// physical segments. Never parse or duplicate media to render the MPD.
    pub tracks: Vec<CmafTrackSpans>,
    pub ended: bool,
    pub target_seg_ms: u64,
    pub part_target_ms: u64,
    pub window_duration_ms: u64,
    pub events: Vec<DashEvent>,
    pub has_inband_scte35: bool,
    pub subtitle: Option<DashSubtitleSnapshot>,
}

#[derive(Debug, Clone)]
struct RecordedScte35Event {
    end_ns: u64,
    date_range: DateRange,
    dash_event: DashEvent,
}

#[derive(Debug)]
struct SubtitleWindow {
    segmenter: CmafSubtitleSegmenter,
    init_bytes: Bytes,
    segments: BTreeMap<u64, (Bytes, Bytes, u64)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CmafCursor {
    pub init_ready: bool,
    pub latest_msn: Option<u64>,
    pub latest_part: Option<(u64, u32)>,
    pub current_msn: u64,
    pub ended: bool,
    pub failed: bool,
    pub closed: bool,
}

impl CmafCursor {
    pub(super) fn media_ready(self, format: SegmentFormat) -> bool {
        self.init_ready
            && (self.latest_msn.is_some()
                || (format == SegmentFormat::Cmaf && self.latest_part.is_some()))
    }
}

#[derive(Clone)]
pub(super) enum SegmentBatch {
    Cmaf(Vec<CmafEvent>),
    Transport(Option<TransportSegment>),
}

impl SegmentBatch {
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Cmaf(events) => events.is_empty(),
            Self::Transport(segment) => segment.is_none(),
        }
    }
}

/// Output and cursor from the same window commit. No media escapes the lock.
pub(super) struct WindowUpdate {
    pub cursor: CmafCursor,
    pub first_msn: u64,
    pub active_parts: usize,
    pub segments: u64,
    pub parts: u64,
    pub bytes: u64,
}

#[derive(Debug)]
pub struct CmafWindow {
    format: SegmentFormat,
    transport_audio_only: bool,
    window_segments: usize,
    part_window_segments: u64,
    latched_hls_target_duration: OnceLock<u64>,
    dash_anchor: OnceLock<i64>,
    evicted_end_ms: u64,
    discontinuity_sequence: u64,
    max_observed_part_ns: u64,
    pub(super) styp_bytes: Bytes,
    estimated_start_unix_ms: i64,
    pub(super) init: Option<CmafInitSegment>,
    segments: VecDeque<StoredSegment>,
    track_numbers: DashTrackNumbers,
    retention: Retention,
    part_cache: BTreeMap<(u64, u32), CmafPart>,
    segment_part_counts: BTreeMap<u64, u32>,
    key_uri: Option<String>,
    constant_iv: Option<[u8; 16]>,
    scte35_events: VecDeque<RecordedScte35Event>,
    subtitles: Option<SubtitleWindow>,
    pub cursor: CmafCursor,
}

#[inline]
const fn ns_to_ms_round(ns: u64) -> u64 {
    ns.saturating_add(500_000) / 1_000_000
}

/// Project absolute endpoints onto the MPD timescale. When a sub-millisecond
/// segment needs a whole tick, carry its end forward even after eviction.
fn dash_interval(start_ns: u64, end_ns: u64, floor_ms: u64, min_ms: u64) -> (u64, u64) {
    let start = ns_to_ms_round(start_ns).max(floor_ms);
    let end = ns_to_ms_round(end_ns).max(start.saturating_add(min_ms));
    (start, end)
}

impl CmafWindow {
    pub(super) fn media_ready(&self) -> bool {
        self.cursor.media_ready(self.format)
    }

    pub fn new(window_segments: usize) -> Self {
        Self::for_format(window_segments, SegmentFormat::Cmaf)
    }

    pub(super) fn for_format(window_segments: usize, format: SegmentFormat) -> Self {
        debug_assert!((2..=128).contains(&window_segments));
        let styp_bytes = match format {
            SegmentFormat::Cmaf => encode_styp_box().unwrap_or_default(),
            // Only chunked CMAF can stream an open segment; complete
            // ISO BMFF segments already include their own styp.
            SegmentFormat::DashIsoff | SegmentFormat::MpegTs => Bytes::new(),
        };
        let mut retention = Retention::default();
        retention
            .reserve(styp_bytes.len())
            .expect("fixed styp fits the media budget");
        Self {
            format,
            transport_audio_only: false,
            window_segments,
            retention,
            part_window_segments: 3,
            latched_hls_target_duration: OnceLock::new(),
            dash_anchor: OnceLock::new(),
            evicted_end_ms: 0,
            discontinuity_sequence: 0,
            max_observed_part_ns: 0,
            styp_bytes,
            estimated_start_unix_ms: now_unix_ms(),
            init: None,
            segments: VecDeque::new(),
            track_numbers: DashTrackNumbers::default(),
            part_cache: BTreeMap::new(),
            segment_part_counts: BTreeMap::new(),
            key_uri: None,
            constant_iv: None,
            scte35_events: VecDeque::new(),
            subtitles: None,
            cursor: CmafCursor::default(),
        }
    }

    pub fn configure_cenc(&mut self, key_uri: Option<String>, constant_iv: Option<[u8; 16]>) {
        self.key_uri = key_uri;
        self.constant_iv = constant_iv;
    }

    pub fn record_scte35_event(&mut self, ts_ns: u64, ev: &TimedStreamEvent) {
        if ev.scheme_id_uri != SCTE35_SCHEME_ID_URI {
            return;
        }
        let ts_ms = ts_ns / 1_000_000;
        let parsed = match SpliceInfoSection::decode_exact(ev.message_data.clone()) {
            Ok(sec) => Some(sec),
            Err(err) => {
                tracing::debug!(
                    operation = "cmaf.parse_scte35",
                    event_id = ev.id,
                    error = %err,
                    "emitting raw SCTE-35 command without parsed attributes"
                );
                None
            }
        };
        let hex = encode_hex_0x(&ev.message_data);
        let (scte35_cmd, scte35_out, scte35_in, planned_duration) = match parsed.as_ref() {
            Some(sec) => {
                let dur = sec.break_duration_secs();
                match sec.splice_out_of_network() {
                    Some(true) => (None, Some(hex), None, dur),
                    Some(false) => (None, None, Some(hex), dur),
                    None => (Some(hex), None, None, dur),
                }
            }
            None => (Some(hex), None, None, None),
        };
        let duration = ev.duration_ns.map(|ns| (ns as f64) / 1_000_000_000.0);
        let start_unix_ms = self
            .estimated_start_unix_ms
            .saturating_add(i64::try_from(ts_ms).unwrap_or(0));
        let start_date = DateTime::from_timestamp_millis(start_unix_ms)
            .unwrap_or(DateTime::UNIX_EPOCH)
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let date_range = DateRange {
            id: format!("scte35-{}", ev.id),
            class: Some("com.yams.scte35".to_owned()),
            start_date,
            end_date: None,
            duration,
            planned_duration,
            scte35_cmd,
            scte35_out,
            scte35_in,
            end_on_next: false,
            client_attributes: Vec::new(),
        };
        let dash_event = DashEvent {
            id: Some(ev.id.to_string()),
            presentation_time: Some(ns_to_ms_round(ts_ns)),
            duration: ev.duration_ns.map(ns_to_ms_round),
            content: Some(base64::engine::general_purpose::STANDARD.encode(&ev.message_data)),
        };
        let max_events = self.window_segments.saturating_mul(4).max(8);
        if self.scte35_events.len() >= max_events {
            self.scte35_events.pop_front();
        }
        self.scte35_events.push_back(RecordedScte35Event {
            end_ns: ts_ns.saturating_add(ev.duration_ns.unwrap_or(0)),
            date_range,
            dash_event,
        });
    }

    pub fn record_subtitle(
        &mut self,
        ts_ns: u64,
        sub: &TimedSubtitleSample,
    ) -> Result<(), WindowLimit> {
        if self.subtitles.is_none()
            && let Ok(seg) = CmafSubtitleSegmenter::new(sub.format, sub.language.clone())
            && let Ok(init_bytes) = seg.init_segment()
        {
            self.retention.reserve(init_bytes.len())?;
            self.subtitles = Some(SubtitleWindow {
                segmenter: seg,
                init_bytes,
                segments: BTreeMap::new(),
            });
        }
        if let Some(window) = self.subtitles.as_mut() {
            window.segmenter.push_sample(ts_ns, sub);
        }
        Ok(())
    }

    pub fn has_subtitles(&self) -> bool {
        self.subtitles.is_some()
    }

    pub fn subtitle_language(&self) -> Option<String> {
        self.subtitles
            .as_ref()
            .and_then(|s| s.segmenter.language().map(str::to_owned))
    }

    pub fn subtitle_codec(&self) -> Option<&'static str> {
        self.subtitles.as_ref().map(|s| s.segmenter.rfc6381_codec())
    }

    pub fn subtitle_init_bytes(&self) -> Option<Bytes> {
        self.subtitles.as_ref().map(|s| s.init_bytes.clone())
    }

    pub fn subtitle_vtt_segment(&self, msn: u64) -> Option<Bytes> {
        self.subtitles
            .as_ref()
            .and_then(|s| s.segments.get(&msn))
            .or_else(|| self.retention.removed(msn)?.subtitles.as_ref())
            .map(|(vtt, _, _)| vtt.clone())
    }

    pub fn subtitle_cmaf_segment(&self, msn: u64) -> Option<Bytes> {
        self.subtitles
            .as_ref()
            .and_then(|s| s.segments.get(&msn))
            .or_else(|| self.retention.removed(msn)?.subtitles.as_ref())
            .map(|(_, cmaf, _)| cmaf.clone())
    }

    pub fn hls_encryption_key(&self) -> Option<EncryptionKey> {
        let meta = self.init.as_ref()?.cenc.as_ref()?;
        let method = match meta.scheme {
            CencScheme::Cenc => KeyMethod::SampleAesCtr,
            CencScheme::Cbcs => KeyMethod::SampleAes,
        };
        let uri = self
            .key_uri
            .clone()
            .unwrap_or_else(|| format!("urn:mpeg:cenc:kid:{}", format_kid_uuid(&meta.kid)));
        Some(EncryptionKey {
            method,
            uri: Some(uri),
            iv: self.constant_iv,
            keyformat: Some("urn:uuid:1077efec-c0b2-4d02-ace3-3c1e52e2fb4b".to_owned()),
            keyformat_versions: Some("1".to_owned()),
        })
    }

    pub(super) fn apply(&mut self, batch: SegmentBatch) -> Result<WindowUpdate, WindowLimit> {
        self.expire_media(Instant::now());
        let (mut segments, mut parts, mut bytes) = (0, 0, 0);
        match batch {
            SegmentBatch::Transport(Some(segment)) => {
                bytes += segment.bytes.len() as u64;
                self.transport_audio_only = !segment.has_video;
                self.push_stored_segment(segment.into())?;
                segments += 1;
                // TS carries its own initialization in the leading PAT and PMT.
                self.cursor.init_ready = true;
            }
            SegmentBatch::Transport(None) => {}
            SegmentBatch::Cmaf(events) => {
                for event in events {
                    match event {
                        CmafEvent::Init(init) => {
                            bytes += init.bytes.len() as u64;
                            self.set_init(init)?;
                        }
                        CmafEvent::Part(part) => {
                            parts += 1;
                            bytes += part.bytes.len() as u64;
                            self.push_part(part)?;
                        }
                        CmafEvent::Segment(segment) => {
                            // Sealing a segment repackages previously counted parts.
                            segments += 1;
                            self.push_segment(segment)?;
                        }
                    }
                }
            }
        }
        Ok(WindowUpdate {
            cursor: self.cursor,
            first_msn: self.first_msn(),
            active_parts: self.active_part_count(),
            segments,
            parts,
            bytes,
        })
    }

    pub fn set_init(&mut self, init: CmafInitSegment) -> Result<(), WindowLimit> {
        let old_len = self.init.as_ref().map_or(0, |i| i.bytes.len());
        self.retention
            .reserve(init.bytes.len().saturating_sub(old_len))?;
        self.retention.bytes -= old_len.saturating_sub(init.bytes.len());
        if self.segments.is_empty() && self.active_part_count() == 0 {
            self.estimated_start_unix_ms = now_unix_ms();
        }
        self.init = Some(init);
        self.cursor.init_ready = true;
        Ok(())
    }

    fn active_parts(&self) -> impl DoubleEndedIterator<Item = &CmafPart> {
        let msn = self.cursor.current_msn;
        self.part_cache
            .range((msn, 0)..=(msn, u32::MAX))
            .map(|(_, part)| part)
    }

    pub(super) fn active_part_count(&self) -> usize {
        match self.cursor.latest_part {
            Some((msn, index)) if msn == self.cursor.current_msn => index as usize + 1,
            _ => 0,
        }
    }

    /// First physical sequence number for HLS, unprojected DASH and diagnostics.
    fn first_msn(&self) -> u64 {
        self.segments
            .front()
            .map_or(self.cursor.current_msn, |s| s.msn)
    }

    fn observe_end(&mut self, end_ns: u64) {
        if self.dash_anchor.get().is_some() {
            return;
        }
        let elapsed_ms = i64::try_from(ns_to_ms_round(end_ns)).unwrap_or(i64::MAX);
        self.estimated_start_unix_ms = self
            .estimated_start_unix_ms
            .min(now_unix_ms().saturating_sub(elapsed_ms));
    }

    pub fn push_part(&mut self, part: CmafPart) -> Result<(), WindowLimit> {
        self.check_part()?;
        self.retention
            .reserve(part.bytes.len().saturating_add(part.raw_moof_mdat.len()))?;
        let key = (part.msn, part.part_index);
        self.max_observed_part_ns = self.max_observed_part_ns.max(part.duration_ns);
        self.observe_end(part.start_ns.saturating_add(part.duration_ns));
        if let Some(previous) = self.part_cache.insert(key, part) {
            self.retention.bytes -= previous.bytes.len() + previous.raw_moof_mdat.len();
        }
        self.cursor.latest_part = Some(key);
        Ok(())
    }

    pub fn push_segment(&mut self, seg: CmafSegment) -> Result<(), WindowLimit> {
        self.push_stored_segment(seg.into())
    }

    fn push_stored_segment(&mut self, seg: StoredSegment) -> Result<(), WindowLimit> {
        let now = Instant::now();
        self.expire_media(now);
        self.check_segment(&seg)?;
        let msn = seg.msn;
        let part_count = seg.parts.len() as u32;
        let seg_start = seg.start_ns;
        let seg_end = seg.start_ns.saturating_add(seg.duration_ns);
        let subtitles = self.subtitles.as_ref().and_then(|sub| {
            let vtt = sub.segmenter.render_webvtt_segment(seg_start, seg_end);
            let cmaf = sub
                .segmenter
                .render_cmaf_segment((msn as u32).saturating_add(1), seg_start, seg_end)
                .ok()?;
            Some((vtt, cmaf, seg.duration_ns))
        });
        let subtitle_bytes = subtitles
            .as_ref()
            .map_or(0, |(vtt, cmaf, _)| vtt.len() + cmaf.len());
        self.retention
            .reserve(seg.bytes.len().saturating_add(subtitle_bytes))?;
        for p in &seg.parts {
            self.max_observed_part_ns = self.max_observed_part_ns.max(p.duration_ns);
        }
        self.observe_end(seg_end);
        self.segments.push_back(seg);
        self.trim(now);
        self.cursor.latest_msn = Some(msn);
        self.cursor.current_msn = msn + 1;
        let min_retained_start_ns = self.segments.front().map_or(seg_start, |s| s.start_ns);
        self.scte35_events
            .retain(|ev| ev.end_ns >= min_retained_start_ns);
        if let Some(sub_win) = self.subtitles.as_mut() {
            if let Some(subtitles) = subtitles {
                sub_win.segments.insert(msn, subtitles);
            }
            sub_win.segmenter.evict_before(min_retained_start_ns);
        }

        self.segment_part_counts.insert(msn, part_count);
        let max_retained_counts = (self.window_segments as u64)
            .saturating_mul(2)
            .max(self.part_window_segments + 2);
        let min_count_msn = msn.saturating_sub(max_retained_counts);
        self.segment_part_counts.retain(|&k, _| k >= min_count_msn);

        let min_part_msn = msn.saturating_sub(self.part_window_segments);
        self.part_cache.retain(|&(p_msn, _), part| {
            if p_msn >= min_part_msn {
                return true;
            }
            self.retention.bytes -= part.bytes.len() + part.raw_moof_mdat.len();
            false
        });
        // Older parents no longer advertise PART entries. Drop their
        // metadata as well as the payloads; blocking reload keeps counts.
        if let Some(previous) = self
            .segments
            .iter_mut()
            .rev()
            .find(|s| s.msn < min_part_msn)
        {
            previous.parts = Vec::new();
        }
        Ok(())
    }

    pub fn mark_ended(&mut self) {
        self.cursor.ended = true;
    }

    pub fn mark_failed(&mut self) {
        self.cursor.failed = true;
    }

    pub fn mark_closed(&mut self) {
        if !self.cursor.closed {
            self.withdraw(Instant::now());
            self.cursor.closed = true;
        }
    }

    /// Returns `true` only when every retained segment (and the first part of any in-progress
    /// active segment) begins with an independent random-access point (SAP type 1).
    pub fn all_segments_independent(&self) -> bool {
        self.segments.iter().all(|s| s.independent)
            && self.active_parts().next().is_none_or(|p| p.independent)
    }

    #[inline]
    pub fn finalized_part_count(&self, msn: u64) -> Option<u32> {
        self.segment_part_counts.get(&msn).copied()
    }

    pub fn estimated_bandwidth_bps(&self) -> u64 {
        let mut total_bytes = 0u64;
        let mut total_ns = 0u64;
        for seg in &self.segments {
            total_bytes = total_bytes.saturating_add(seg.bytes.len() as u64);
            total_ns = total_ns.saturating_add(seg.duration_ns);
        }
        if total_ns == 0 {
            for part in self.part_cache.values() {
                total_bytes = total_bytes.saturating_add(part.raw_moof_mdat.len() as u64);
                total_ns = total_ns.saturating_add(part.duration_ns);
            }
        }
        if total_ns == 0 || total_bytes == 0 {
            return 1_500_000;
        }
        let bps = (u128::from(total_bytes) * 8 * 1_000_000_000) / u128::from(total_ns);
        u64::try_from(bps).unwrap_or(u64::MAX).max(100_000)
    }

    /// Resolve under the window lock. An open CTE body is then pinned to
    /// this physical MSN even if the playlist advances or another track gaps.
    pub(super) fn dash_segment(
        &self,
        number: u64,
        projected: Option<CmafMediaTrack>,
    ) -> DashSegmentLookup {
        use DashSegmentLookup::*;
        let live = self.format == SegmentFormat::Cmaf && !self.cursor.ended && !self.cursor.closed;
        let current = self.cursor.current_msn;
        let Some(kind) = projected else {
            if let Some(bytes) = self.get_segment_bytes(number) {
                return Complete(bytes);
            }
            return match number.checked_sub(current) {
                Some(0) if live => Active(current),
                Some(1) if live => Pending,
                _ => Missing,
            };
        };
        let Some(mut ordinal) = number.checked_sub(self.track_numbers.get(kind)) else {
            return Missing;
        };
        for seg in &self.segments {
            if seg.tracks.get(kind).is_some() {
                if ordinal == 0 {
                    return Complete(seg.bytes.clone());
                }
                ordinal -= 1;
            }
        }
        if !live {
            return Missing;
        }
        // Do not send a 200/styp for a peer-only segment. The target track's
        // next sample might not arrive until a later physical segment.
        let active = self.active_parts().any(|p| p.tracks.get(kind).is_some());
        if active && ordinal == 0 {
            Active(current)
        } else if ordinal == u64::from(active) {
            Pending
        } else {
            Missing
        }
    }

    pub fn get_segment_bytes(&self, msn: u64) -> Option<Bytes> {
        self.segments
            .iter()
            .find(|seg| seg.msn == msn)
            .map(|seg| seg.bytes.clone())
            .or_else(|| self.retention.removed(msn).map(|seg| seg.bytes.clone()))
    }

    pub fn get_part_bytes(&self, msn: u64, part_index: u32) -> Option<Bytes> {
        self.part_cache
            .get(&(msn, part_index))
            .map(|p| p.bytes.clone())
    }

    pub fn get_part_raw_moof_mdat(&self, msn: u64, part_index: u32) -> Option<Bytes> {
        self.part_cache
            .get(&(msn, part_index))
            .map(|p| p.raw_moof_mdat.clone())
    }

    pub fn dash_snapshot(
        &self,
        configured_target_seg_ns: u64,
        configured_part_target_ns: u64,
    ) -> Option<DashWindowSnapshot> {
        let init = self.init.clone()?;
        let start_number = self.first_msn();
        let target_seg_ms = ns_to_ms_round(configured_target_seg_ns).max(1);
        let part_target_ms = ns_to_ms_round(configured_part_target_ns).max(1);

        // Round absolute boundaries once. A gap belongs to neither adjacent segment.
        let mut timeline = Vec::with_capacity(self.segments.len() + 1);
        let mut tracks = Vec::with_capacity(self.segments.len() + 1);
        let mut floor_ms = self.evicted_end_ms;
        let mut append = |start_ns, end_ns, minimum_ms| {
            let (start, end) = dash_interval(start_ns, end_ns, floor_ms, minimum_ms);
            floor_ms = end;
            timeline.push(SegmentTimelineEntry {
                t: Some(start),
                d: Some(end - start),
                ..Default::default()
            });
        };
        for seg in &self.segments {
            tracks.push(seg.tracks);
            append(
                seg.start_ns,
                seg.start_ns.saturating_add(seg.duration_ns),
                1,
            );
        }
        if !self.cursor.ended && self.format == SegmentFormat::Cmaf {
            let mut parts = self.active_parts();
            if let Some(first) = parts.next() {
                tracks.push(self.active_parts().map(|p| p.tracks).sum());
                let last = parts.next_back().unwrap_or(first);
                append(
                    first.start_ns,
                    last.start_ns.saturating_add(last.duration_ns),
                    target_seg_ms,
                );
            }
        }
        let first = timeline.first()?.t?;
        let last = timeline.last()?;
        // The period spans any time gaps, even though each S@d covers only emitted media.
        let window_duration_ms = last.t?.saturating_add(last.d?).saturating_sub(first);

        let subtitle = self.subtitles.as_ref().map(|sub| DashSubtitleSnapshot {
            format: sub.segmenter.format(),
            codec: sub.segmenter.rfc6381_codec(),
            language: sub.segmenter.language().map(str::to_owned),
            bandwidth_bps: 4_000,
        });
        let events: Vec<DashEvent> = self
            .scte35_events
            .iter()
            .map(|e| e.dash_event.clone())
            .collect();
        let has_inband_scte35 = !events.is_empty();

        Some(DashWindowSnapshot {
            init,
            track_numbers: self.track_numbers,
            tracks,
            bandwidth_bps: self.estimated_bandwidth_bps(),
            availability_start_unix_ms: *self
                .dash_anchor
                .get_or_init(|| self.estimated_start_unix_ms),
            start_number,
            timeline,
            ended: self.cursor.ended,
            target_seg_ms,
            part_target_ms,
            window_duration_ms: window_duration_ms.max(1),
            events,
            has_inband_scte35,
            subtitle,
        })
    }

    fn hls_target_duration(
        &self,
        configured_target_seg_ns: u64,
        configured_max_seg_ns: u64,
    ) -> u64 {
        // RFC 8216 §6.2.1: latch the enforceable ceiling on first publication.
        *self.latched_hls_target_duration.get_or_init(|| {
            let ceiling_ns = if self.transport_audio_only
                || self.init.as_ref().is_some_and(|init| !init.has_video)
            {
                configured_target_seg_ns.min(configured_max_seg_ns)
            } else {
                configured_max_seg_ns
            };
            // Waiting for the second track can produce a longer first
            // audio-only segment than the steady-state target.
            let active_ns = self
                .active_parts()
                .fold(0u64, |sum, part| sum.saturating_add(part.duration_ns));
            let longest = self
                .segments
                .iter()
                .map(|s| s.duration_ns)
                .max()
                .unwrap_or(0);
            ceiling_ns
                .max(active_ns)
                .max(longest)
                .div_ceil(1_000_000_000)
                .max(1)
        })
    }

    pub fn render_hls_media_playlist(
        &self,
        configured_part_target_ns: u64,
        configured_target_seg_ns: u64,
        configured_max_seg_ns: u64,
        asset_prefix: &str,
        query_suffix: &str,
    ) -> MediaPlaylist {
        let media_sequence = self.first_msn();
        let cmaf = self.format == SegmentFormat::Cmaf;
        let suffix = if cmaf { "m4s" } else { "ts" };

        let min_part_msn = self
            .cursor
            .current_msn
            .saturating_sub(self.part_window_segments);
        let max_part_ns = configured_part_target_ns.max(self.max_observed_part_ns);
        let target_duration =
            self.hls_target_duration(configured_target_seg_ns, configured_max_seg_ns);
        self.record_playlist(false);
        let part_target = ((max_part_ns as f64) / 1_000_000_000.0).max(0.05);
        let part_hold_back = part_target * 3.0;

        let init_map = InitMap {
            uri: format!("{asset_prefix}init.mp4{query_suffix}"),
            byte_range: None,
        };

        let mut segments = Vec::with_capacity(self.segments.len());
        let mut has_any_parts = self.active_part_count() > 0;
        let enc_key = self.hls_encryption_key();

        for (idx, seg) in self.segments.iter().enumerate() {
            let parts = if seg.msn >= min_part_msn {
                has_any_parts = has_any_parts || !seg.parts.is_empty();
                seg.parts
                    .iter()
                    .map(|p| PartialSegment {
                        uri: format!(
                            "{asset_prefix}part_{}_{}.m4s{query_suffix}",
                            seg.msn, p.part_index
                        ),
                        duration: (p.duration_ns as f64) / 1_000_000_000.0,
                        independent: p.independent,
                        byte_range: None,
                        gap: false,
                    })
                    .collect()
            } else {
                Vec::new()
            };

            segments.push(MediaSegment {
                sequence: seg.msn,
                duration: (hls_duration_ns(seg.duration_ns) as f64) / 1_000_000_000.0,
                title: None,
                uri: format!("{asset_prefix}seg_{}.{suffix}{query_suffix}", seg.msn),
                byte_range: None,
                discontinuity: seg.discontinuity,
                gap: false,
                program_date_time: (idx == 0 && !self.scte35_events.is_empty()).then(|| {
                    let pdt_unix_ms = self
                        .estimated_start_unix_ms
                        .saturating_add(i64::try_from(seg.start_ns / 1_000_000).unwrap_or(0));
                    DateTime::from_timestamp_millis(pdt_unix_ms)
                        .unwrap_or(DateTime::UNIX_EPOCH)
                        .to_rfc3339_opts(SecondsFormat::Millis, true)
                }),
                init_map: if cmaf && idx == 0 {
                    Some(init_map.clone())
                } else {
                    None
                },
                keys: if idx == 0 {
                    enc_key.clone().into_iter().collect()
                } else {
                    Vec::new()
                },
                parts,
            });
        }

        let trailing_parts: Vec<PartialSegment> = self
            .active_parts()
            .map(|p| PartialSegment {
                uri: format!(
                    "{asset_prefix}part_{}_{}.m4s{query_suffix}",
                    self.cursor.current_msn, p.part_index
                ),
                duration: (p.duration_ns as f64) / 1_000_000_000.0,
                independent: p.independent,
                byte_range: None,
                gap: false,
            })
            .collect();

        let preload_hints = if cmaf && !self.cursor.ended {
            let next_part_idx = self.active_part_count();
            vec![PreloadHint {
                hint_type: PreloadHintType::Part,
                uri: format!(
                    "{asset_prefix}part_{}_{}.m4s{query_suffix}",
                    self.cursor.current_msn, next_part_idx
                ),
                byte_range_start: None,
                byte_range_length: None,
            }]
        } else {
            Vec::new()
        };

        let include_ll_parts = cmaf && (has_any_parts || !self.cursor.ended);
        let part_inf = include_ll_parts.then_some(PartInf { part_target });
        let server_control = if !include_ll_parts {
            None
        } else {
            Some(ServerControl {
                can_block_reload: !self.cursor.ended,
                part_hold_back: part_inf.is_some().then_some(part_hold_back),
                hold_back: Some((target_duration as f64) * 3.0),
                can_skip_until: None,
            })
        };

        MediaPlaylist {
            version: Some(if !cmaf {
                3
            } else if has_any_parts || !preload_hints.is_empty() {
                9
            } else {
                7
            }),
            target_duration,
            media_sequence,
            discontinuity_sequence: Some(self.discontinuity_sequence),
            playlist_type: None,
            independent_segments: self.all_segments_independent(),
            server_control,
            part_inf,
            skip: None,
            init_map: if segments.is_empty() && self.init.is_some() {
                Some(init_map)
            } else {
                None
            },
            date_ranges: self
                .scte35_events
                .iter()
                .map(|e| e.date_range.clone())
                .collect(),
            trailing_keys: if segments.is_empty() {
                enc_key.into_iter().collect()
            } else {
                Vec::new()
            },
            segments,
            trailing_init_map: None,
            trailing_discontinuity: self
                .active_parts()
                .next()
                .is_some_and(|part| part.discontinuity),
            trailing_parts,
            preload_hints,
            rendition_reports: Vec::new(),
            end_list: self.cursor.ended,
        }
    }

    pub fn render_hls_subtitle_playlist(
        &self,
        configured_target_seg_ns: u64,
        configured_max_seg_ns: u64,
        asset_prefix: &str,
        query_suffix: &str,
    ) -> Option<MediaPlaylist> {
        let sub_win = self.subtitles.as_ref()?;
        let is_stpp = sub_win.segmenter.format() == SubtitleFormat::TtmlImsc1;
        let media_sequence = sub_win.segments.keys().next().copied().unwrap_or(0);
        let target_duration =
            self.hls_target_duration(configured_target_seg_ns, configured_max_seg_ns);
        self.record_playlist(true);
        let init_map = is_stpp.then(|| InitMap {
            uri: format!("{asset_prefix}sub_init.mp4{query_suffix}"),
            byte_range: None,
        });
        let segments: Vec<MediaSegment> = sub_win
            .segments
            .iter()
            .enumerate()
            .map(|(idx, (&msn, (_, _, dur_ns)))| {
                let dur_s = (*dur_ns as f64) / 1_000_000_000.0;
                let uri = if is_stpp {
                    format!("{asset_prefix}sub_seg_{msn}.m4s{query_suffix}")
                } else {
                    format!("{asset_prefix}sub_{msn}.vtt{query_suffix}")
                };
                MediaSegment {
                    sequence: msn,
                    duration: dur_s.max(0.001),
                    title: None,
                    uri,
                    byte_range: None,
                    discontinuity: false,
                    gap: false,
                    program_date_time: None,
                    init_map: (idx == 0 && is_stpp).then(|| init_map.clone()).flatten(),
                    keys: Vec::new(),
                    parts: Vec::new(),
                }
            })
            .collect();
        Some(MediaPlaylist {
            version: Some(7),
            target_duration,
            media_sequence,
            discontinuity_sequence: None,
            playlist_type: None,
            independent_segments: true,
            server_control: None,
            part_inf: None,
            skip: None,
            init_map: (segments.is_empty() && is_stpp)
                .then_some(init_map)
                .flatten(),
            date_ranges: Vec::new(),
            segments,
            trailing_keys: Vec::new(),
            trailing_init_map: None,
            trailing_discontinuity: false,
            trailing_parts: Vec::new(),
            preload_hints: Vec::new(),
            rendition_reports: Vec::new(),
            end_list: self.cursor.ended,
        })
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_fragments_are_not_playable_until_the_first_complete_isoff_segment() {
        let mut cursor = CmafCursor {
            init_ready: true,
            latest_part: Some((0, 0)),
            ..Default::default()
        };
        assert!(cursor.media_ready(SegmentFormat::Cmaf));
        assert!(!cursor.media_ready(SegmentFormat::DashIsoff));
        assert!(!cursor.media_ready(SegmentFormat::MpegTs));
        cursor.latest_msn = Some(0);
        assert!(cursor.media_ready(SegmentFormat::DashIsoff));
        assert!(cursor.media_ready(SegmentFormat::MpegTs));
    }

    pub(super) fn audio_window() -> CmafWindow {
        let mut window = CmafWindow::new(2);
        window
            .set_init(CmafInitSegment {
                bytes: Bytes::new(),
                video_codec_rfc6381: None,
                audio_codec_rfc6381: Some("opus".into()),
                audio_config: Some(
                    codec_common::audio::AudioConfig::Opus(Default::default()).into(),
                ),
                video_dimensions: None,
                has_video: false,
                has_audio: true,
                cenc: None,
            })
            .unwrap();
        window
    }

    pub(super) fn segment(msn: u64, start_ns: u64, duration_ns: u64) -> CmafSegment {
        CmafSegment {
            msn,
            start_ns,
            duration_ns,
            discontinuity: false,
            independent: true,
            parts: Vec::new(),
            events: Vec::new(),
            bytes: Bytes::new(),
            archive_bytes: Bytes::new(),
            raw_moof_mdat: Bytes::new(),
        }
    }

    #[test]
    fn projected_numbers_only_advance_when_their_track_is_present() {
        use CmafMediaTrack::{Audio, Video};
        use DashSegmentLookup::{Active, Complete, Missing, Pending};
        use mp4_adapter::cmaf::{CmafPartMeta, CmafTrackSpan};

        let mut window = CmafWindow::new(2);
        let tracks = |msn: u64, audio: bool| {
            let span = |timescale: u32| CmafTrackSpan {
                timescale,
                start: msn * u64::from(timescale),
                end: (msn + 1) * u64::from(timescale),
                payload_bytes: 1,
                starts_with_sync_sample: true,
            };
            CmafTrackSpans {
                video: Some(span(90_000)),
                audio: audio.then(|| span(48_000)),
            }
        };
        let completed = |msn, audio| {
            let mut seg = segment(msn, msn * 1_000_000_000, 1_000_000_000);
            seg.bytes = Bytes::from(vec![msn as u8]);
            seg.parts.push(CmafPartMeta {
                part_index: 0,
                tracks: tracks(msn, audio),
                duration_ns: seg.duration_ns,
                independent: true,
                size_bytes: 1,
            });
            seg
        };
        window.push_segment(completed(0, true)).unwrap();
        window.push_segment(completed(1, false)).unwrap();
        let part = |part_index, audio| CmafPart {
            msn: 2,
            tracks: tracks(2, audio),
            start_ns: 2_000_000_000,
            discontinuity: false,
            part_index,
            duration_ns: 500_000_000,
            independent: true,
            raw_moof_mdat: Bytes::new(),
            bytes: Bytes::new(),
        };
        window.push_part(part(0, false)).unwrap();
        assert_eq!(
            window.dash_segment(0, Some(Audio)),
            Complete(Bytes::from_static(&[0]))
        );
        assert_eq!(window.dash_segment(1, Some(Audio)), Pending);
        assert_eq!(window.dash_segment(2, Some(Audio)), Missing);
        assert_eq!(window.dash_segment(2, Some(Video)), Active(2));
        window.push_part(part(1, true)).unwrap();
        assert_eq!(window.dash_segment(1, Some(Audio)), Active(2));
        assert_eq!(window.dash_segment(2, Some(Audio)), Pending);
        window.push_segment(completed(2, true)).unwrap();
        assert_eq!(window.track_numbers.get(Audio), 1);
        assert_eq!(window.dash_segment(0, Some(Audio)), Missing);
        window.push_segment(completed(3, true)).unwrap();
        assert_eq!(window.track_numbers.get(Video), 2);
        assert_eq!(window.track_numbers.get(Audio), 1);
        assert_eq!(
            window.dash_segment(1, Some(Audio)),
            Complete(Bytes::from_static(&[2]))
        );
        assert_eq!(
            window.dash_segment(2, Some(Audio)),
            Complete(Bytes::from_static(&[3]))
        );
        assert_eq!(window.dash_segment(3, Some(Audio)), Pending);
        window.cursor.ended = true;
        assert_eq!(window.dash_segment(3, Some(Audio)), Missing);
    }

    #[test]
    fn dash_anchor_is_stable_when_media_jumps_ahead_of_wall_time() {
        let mut window = audio_window();
        let snapshot = |w: &CmafWindow| w.dash_snapshot(2_000_000_000, 250_000_000).unwrap();
        window.push_segment(segment(0, 0, 1_000_000_000)).unwrap();
        let first = snapshot(&window);
        window
            .push_segment(segment(1, 11_000_000_000, 1_000_000_000))
            .unwrap();
        let next = snapshot(&window);
        assert_eq!(
            first.availability_start_unix_ms,
            next.availability_start_unix_ms
        );
        assert_eq!(next.timeline[1].t, Some(11_000));
    }

    #[test]
    fn dash_submillisecond_segments_do_not_overlap_or_move_on_eviction() {
        let mut window = audio_window();
        for msn in 0..4 {
            window
                .push_segment(segment(msn, msn * 300_000, 300_000))
                .unwrap();
            let snap = window.dash_snapshot(2_000_000_000, 250_000_000).unwrap();
            for (idx, entry) in snap.timeline.iter().enumerate() {
                assert_eq!(entry.t, Some(snap.start_number + idx as u64));
                assert_eq!(entry.d, Some(1));
            }
        }
    }

    #[test]
    fn hls_audio_fallback_includes_long_first_segment_in_latched_target() {
        let mut window = audio_window();
        let render = |w: &CmafWindow| {
            w.render_hls_media_playlist(250_000_000, 2_000_000_000, 10_000_000_000, "", "")
        };
        window.push_segment(segment(0, 0, 64 * 40_000_000)).unwrap();
        assert_eq!(render(&window).target_duration, 3);
        window
            .push_segment(segment(1, 2_560_000_000, 2_000_000_000))
            .unwrap();
        window
            .push_segment(segment(2, 4_560_000_000, 2_000_000_000))
            .unwrap();
        assert_eq!(render(&window).target_duration, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn hls_slides_by_media_duration_and_keeps_removed_segments_for_their_longest_playlist() {
        const SECOND: u64 = 1_000_000_000;
        let mut window = audio_window();
        let render = |w: &CmafWindow| {
            w.render_hls_media_playlist(250_000_000, 2 * SECOND, 10 * SECOND, "", "")
        };
        let initial_bytes = window.retention.bytes;
        assert_eq!(render(&window).target_duration, 2);
        let mut start = 0;
        for (msn, duration) in [
            1_500_000_000,
            1_000_000_000,
            500_000_000,
            2_000_000_000,
            2_000_000_000,
            500_000_000,
        ]
        .into_iter()
        .enumerate()
        {
            let mut seg = segment(msn as u64, start, duration);
            seg.bytes = Bytes::from(vec![msn as u8; 4]);
            window.push_segment(seg).unwrap();
            start += duration;
            let playlist = render(&window);
            assert_eq!(playlist.target_duration, 2);
            if msn < 5 {
                assert_eq!(playlist.media_sequence, 0);
            } else {
                assert_eq!(playlist.media_sequence, 1);
                assert_eq!(
                    playlist.segments.iter().map(|s| s.duration).sum::<f64>(),
                    6.0
                );
            }
        }
        assert_eq!(window.retention.bytes, initial_bytes + 24);
        assert_eq!(
            window.get_segment_bytes(0).unwrap(),
            Bytes::from_static(&[0; 4])
        );
        // The longest response containing MSN 0 was 7s. Its own duration
        // adds 1.5s after removal, irrespective of the current 6s window.
        tokio::time::advance(std::time::Duration::from_millis(8_499)).await;
        assert!(window.get_segment_bytes(0).is_some());
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert!(window.get_segment_bytes(0).is_none());
        window.expire_media(Instant::now());
        assert_eq!(window.retention.bytes, initial_bytes + 20);
        assert_eq!(
            window.get_segment_bytes(1).unwrap(),
            Bytes::from_static(&[1; 4])
        );
    }

    #[test]
    fn hls_one_second_gops_survive_three_full_ten_second_reloads() {
        const SECOND: u64 = 1_000_000_000;
        let mut window = CmafWindow::new(6);
        let render = |w: &CmafWindow| {
            w.render_hls_media_playlist(250_000_000, 2 * SECOND, 10 * SECOND, "", "")
        };
        assert_eq!(render(&window).target_duration, 10);
        for msn in 0..65 {
            window
                .push_segment(segment(msn, msn * SECOND, SECOND))
                .unwrap();
            let media = render(&window);
            assert_eq!(media.target_duration, 10);
            assert_eq!(media.media_sequence, (msn + 1).saturating_sub(30));
            assert_eq!(media.segments.len() as u64, (msn + 1).min(30));
            for (n, seg) in media.segments.iter().enumerate() {
                assert_eq!(seg.sequence, media.media_sequence + n as u64);
                assert!(window.get_segment_bytes(seg.sequence).is_some());
            }
        }
    }

    #[test]
    fn gap_survives_active_part_finalization_and_sliding_window_eviction() {
        let mut window = CmafWindow::new(2);
        window
            .set_init(CmafInitSegment {
                bytes: Bytes::new(),
                video_codec_rfc6381: Some("vp08".into()),
                audio_codec_rfc6381: None,
                audio_config: None,
                video_dimensions: Some((320, 180)),
                has_video: true,
                has_audio: false,
                cenc: None,
            })
            .unwrap();
        let segment = |msn, start_ns, duration_ns| CmafSegment {
            discontinuity: msn == 1,
            ..segment(msn, start_ns, duration_ns)
        };
        let hls = |win: &CmafWindow| {
            win.render_hls_media_playlist(200_000_000, 500_000_000, 2_000_000_000, "", "")
        };
        let dash = |win: &CmafWindow| win.dash_snapshot(500_000_000, 200_000_000).unwrap();

        window.push_segment(segment(0, 0, 1_333_500_000)).unwrap();
        window
            .push_part(CmafPart {
                msn: 1,
                tracks: CmafTrackSpans::default(),
                part_index: 0,
                start_ns: 2_375_250_000,
                duration_ns: 333_250_000,
                discontinuity: true,
                independent: true,
                raw_moof_mdat: Bytes::new(),
                bytes: Bytes::new(),
            })
            .unwrap();
        let live = hls(&window);
        assert!(live.trailing_discontinuity);
        assert_eq!(live.trailing_parts.len(), 1);
        assert_eq!(live.discontinuity_sequence, Some(0));
        let active = dash(&window);
        assert_eq!(active.timeline[0].d, Some(1334));
        assert_eq!(active.timeline[1].t, Some(2375));
        assert_eq!(active.timeline[1].d, Some(500));

        window
            .push_segment(segment(1, 2_375_250_000, 333_250_000))
            .unwrap();
        let completed = hls(&window);
        assert!(completed.segments[1].discontinuity);
        assert!(!completed.trailing_discontinuity);
        assert!(completed.trailing_parts.is_empty());
        let finalized = dash(&window);
        assert_eq!(finalized.timeline[1].t, Some(2375));
        // Difference of rounded endpoints, not rounded duration.
        assert_eq!(finalized.timeline[1].d, Some(334));
        assert_eq!(finalized.window_duration_ms, 2709);

        // Removing 0 must leave at least 6s. The gap itself does not count.
        for msn in 2..=12 {
            window
                .push_segment(segment(
                    msn,
                    2_708_500_000 + (msn - 2) * 500_000_000,
                    500_000_000,
                ))
                .unwrap();
        }
        assert_eq!(hls(&window).media_sequence, 0);
        window
            .push_segment(segment(13, 8_208_500_000, 250_000_000))
            .unwrap();
        let first = hls(&window);
        assert!(first.segments[0].discontinuity);
        assert_eq!(first.discontinuity_sequence, Some(0));
        assert_eq!(dash(&window).window_duration_ms, 6_084);

        window
            .push_segment(segment(14, 8_458_500_000, 500_000_000))
            .unwrap();
        let evicted = hls(&window);
        assert_eq!(evicted.discontinuity_sequence, Some(1));
        assert!(evicted.segments.iter().all(|s| !s.discontinuity));
        assert_eq!(dash(&window).window_duration_ms, 6_250);
    }

    #[test]
    fn hls_stpp_playlist_uses_fmp4_map_and_pdt_with_daterange_eviction() {
        let mut window = CmafWindow::new(2);
        window
            .set_init(CmafInitSegment {
                bytes: Bytes::new(),
                video_codec_rfc6381: Some("avc1.42c01e".into()),
                audio_codec_rfc6381: None,
                audio_config: None,
                video_dimensions: Some((64, 64)),
                has_video: true,
                has_audio: false,
                cenc: None,
            })
            .unwrap();
        window
            .record_subtitle(
                500_000_000,
                &TimedSubtitleSample {
                    format: SubtitleFormat::TtmlImsc1,
                    duration_ns: 1_000_000_000,
                    cue_id: None,
                    settings: None,
                    language: Some("eng".to_owned()),
                    payload: Bytes::from_static(b"hello"),
                },
            )
            .unwrap();
        window.record_scte35_event(
            100_900_000,
            &TimedStreamEvent {
                scheme_id_uri: SCTE35_SCHEME_ID_URI.to_owned(),
                value: "1".to_owned(),
                id: 7,
                duration_ns: Some(500_900_000),
                message_data: Bytes::from_static(&[0xFC, 0x00]),
            },
        );
        window.push_segment(segment(0, 0, 2_000_000_000)).unwrap();
        assert_eq!(
            window.scte35_events[0].dash_event.presentation_time,
            Some(101)
        );
        assert_eq!(window.scte35_events[0].dash_event.duration, Some(501));
        let sub_pl = window
            .render_hls_subtitle_playlist(2_000_000_000, 10_000_000_000, "inst/", "")
            .unwrap();
        let sub_m3u8 = sub_pl.try_to_m3u8().unwrap();
        assert!(sub_m3u8.contains("#EXT-X-MAP:URI=\"inst/sub_init.mp4\""));
        assert!(sub_m3u8.contains("inst/sub_seg_0.m4s"));

        let pl =
            window.render_hls_media_playlist(250_000_000, 2_000_000_000, 10_000_000_000, "", "");
        assert!(!pl.date_ranges.is_empty());
        assert!(pl.segments[0].program_date_time.is_some());

        // Advance past segment 0 -> event ending at 600ms is evicted.
        for msn in 1..=15 {
            window
                .push_segment(segment(msn, msn * 2_000_000_000, 2_000_000_000))
                .unwrap();
        }
        assert!(window.subtitle_cmaf_segment(0).is_some());
        let pl2 =
            window.render_hls_media_playlist(250_000_000, 2_000_000_000, 10_000_000_000, "", "");
        assert!(pl2.date_ranges.is_empty());
    }
}
