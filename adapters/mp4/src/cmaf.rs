//! Shared Sans-I/O CMAF (ISO/IEC 23000-19) segmenter & low-latency part builder.
//!
//! Produces an immutable initialization segment (`ftyp` + `moov`/`mvex`), sub-second chunked
//! [`CmafPart`]s (`[styp]` plus one or more `[moof][mdat]` pairs), and complete GOP-aligned
//! [`CmafSegment`]s (`[styp]` + concatenated `[moof][mdat]` parts) usable simultaneously by
//! HLS/LL-HLS and MPEG-DASH/LL-DASH packagers without duplicate muxing.

mod planner;
mod projection;
pub use projection::{CmafMediaTrack, CmafTrackView};

use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use codec_common::audio::AudioConfig;
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{Av2SampleEntryKind, EventMessageBox},
    fourcc::FourCC,
    header::encode_box,
};

use crate::{
    cenc::{CencInitMetadata, CencProtectionConfig},
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::{
        Boundary, DEFAULT_MAX_FRAGMENT_BYTES, DEFAULT_MAX_FRAGMENT_DURATION_NS, FragmentMux,
        InitKind, Input, Mp4MuxStats, PreparedInit, SegmentProfile, Track, TrackSelection,
    },
    track::rfc6381_codec_string,
};
use planner::Cut;

/// Configuration for [`CmafSegmenter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmafSegmenterConfig {
    pub expect_video: bool,
    pub expect_audio: bool,
    /// AV2-ISOBMFF §§3.2.1, 4. The default av02 puts the sequence header
    /// in av2C. Select au02 for in-band updates within a fixed CMAF track.
    pub av2_entry: Av2SampleEntryKind,
    /// Minimum segment duration before cutting on the next video IDR keyframe.
    pub min_segment_duration_ns: u64,
    /// Target segment duration used for audio-only streams (or when splitting segments).
    pub target_segment_duration_ns: u64,
    /// Target duration for each low-latency [`CmafPart`] inside a segment.
    pub part_target_duration_ns: u64,
    /// Hard upper bound on segment duration before force-cutting a non-independent segment.
    pub max_segment_duration_ns: u64,
    /// Hard upper bound on buffered/accumulated bytes per segment before force-cutting.
    pub max_segment_bytes: usize,
    /// Maximum buffered samples while waiting for configuration or the initial video clock.
    pub max_pending_frames: usize,
    /// Maximum buffered payload bytes while waiting for configuration or the initial video clock.
    pub max_pending_bytes: usize,
}

impl Default for CmafSegmenterConfig {
    fn default() -> Self {
        Self {
            expect_video: true,
            expect_audio: true,
            av2_entry: Av2SampleEntryKind::Av02,
            min_segment_duration_ns: 500_000_000,
            target_segment_duration_ns: 2_000_000_000,
            part_target_duration_ns: 250_000_000,
            max_segment_duration_ns: DEFAULT_MAX_FRAGMENT_DURATION_NS,
            max_segment_bytes: DEFAULT_MAX_FRAGMENT_BYTES,
            max_pending_frames: 64,
            max_pending_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Immutable CMAF initialization segment (`ftyp` + `moov`/`mvex`) with RFC 6381 codec strings.
#[derive(Debug, Clone)]
pub struct CmafInitSegment {
    pub bytes: Bytes,
    pub video_codec_rfc6381: Option<String>,
    pub audio_codec_rfc6381: Option<String>,
    /// The exact effective configuration used to construct the audio sample entry.
    pub audio_config: Option<Arc<AudioConfig>>,
    pub video_dimensions: Option<(u32, u32)>,
    pub has_video: bool,
    pub has_audio: bool,
    pub cenc: Option<CencInitMetadata>,
}

impl CmafInitSegment {
    /// Format combined RFC 6381 `CODECS` attribute value (e.g. `"avc1.64001f,mp4a.40.2"`).
    /// RFC 8216 §6.2.4 requires every format in the variant when the attribute is present.
    pub fn codecs_attr(&self) -> Option<String> {
        match (self.has_video, self.has_audio) {
            (true, true) => Some(format!(
                "{},{}",
                self.video_codec_rfc6381.as_deref()?,
                self.audio_codec_rfc6381.as_deref()?
            )),
            (true, false) => self.video_codec_rfc6381.clone(),
            (false, true) => self.audio_codec_rfc6381.clone(),
            (false, false) => None,
        }
    }
}

/// Encoded sample bytes and the half-open interval presented by one track.
/// Ticks use its mdhd timescale, with signed CTS and movie edits applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmafTrackSpan {
    pub timescale: u32,
    pub start: u64,
    pub end: u64,
    pub payload_bytes: usize,
    /// Whether the first sample in decode order can start without earlier samples.
    pub starts_with_sync_sample: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CmafTrackSpans {
    pub video: Option<CmafTrackSpan>,
    pub audio: Option<CmafTrackSpan>,
}

impl CmafTrackSpans {
    pub fn get(self, kind: CmafMediaTrack) -> Option<CmafTrackSpan> {
        match kind {
            CmafMediaTrack::Video => self.video,
            CmafMediaTrack::Audio => self.audio,
        }
        .filter(|span| span.end > span.start)
    }
}

impl std::iter::Sum for CmafTrackSpans {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        // A single initialization segment fixes both track clocks. A reordered
        // picture in a later part may still have an earlier presentation time.
        // Keep the sync flag of the first run, regardless of presentation order.
        fn merge(total: &mut Option<CmafTrackSpan>, part: Option<CmafTrackSpan>) {
            let Some(part) = part else { return };
            if let Some(span) = total {
                debug_assert_eq!(span.timescale, part.timescale);
                span.start = span.start.min(part.start);
                span.end = span.end.max(part.end);
                span.payload_bytes += part.payload_bytes;
            } else {
                *total = Some(part);
            }
        }
        iter.fold(Self::default(), |mut total, part| {
            merge(&mut total.video, part.video);
            merge(&mut total.audio, part.audio);
            total
        })
    }
}

/// Single sub-segment CMAF chunk / LL-HLS partial segment.
#[derive(Debug, Clone)]
pub struct CmafPart {
    pub msn: u64,
    pub tracks: CmafTrackSpans,
    /// Start on the same decode timeline as the containing segment.
    pub start_ns: u64,
    /// True only for the first part following a gap in all tracks.
    pub discontinuity: bool,
    pub part_index: u32,
    pub duration_ns: u64,
    pub independent: bool,
    /// `[moof][mdat]` pairs without leading `styp` (used inside a segment or LL-DASH CTE).
    pub raw_moof_mdat: Bytes,
    /// Standalone part with a leading `styp` for LL-HLS part fetches.
    pub bytes: Bytes,
}

/// Metadata summary of a [`CmafPart`] stored on its parent [`CmafSegment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmafPartMeta {
    pub part_index: u32,
    pub tracks: CmafTrackSpans,
    pub duration_ns: u64,
    pub independent: bool,
    pub size_bytes: usize,
}

/// Complete GOP-aligned CMAF media segment composed of one or more `[moof][mdat]` parts.
#[derive(Debug, Clone)]
pub struct CmafSegment {
    pub msn: u64,
    /// A gap before the first sample is not included in the preceding duration.
    pub discontinuity: bool,
    pub start_ns: u64,
    pub duration_ns: u64,
    pub independent: bool,
    pub parts: Vec<CmafPartMeta>,
    pub events: Vec<EventMessageBox>,
    /// Shared complete segment bytes (`[styp]` followed by optional `emsg` and concatenated `raw_moof_mdat` chunks).
    pub bytes: Bytes,
    /// Optional `emsg` boxes concatenated ahead of `[moof][mdat]` chunks (for single-file VOD archives).
    pub archive_bytes: Bytes,
    /// Concatenated `[moof][mdat]` chunks without leading `styp`/`emsg`.
    pub raw_moof_mdat: Bytes,
}

/// Output items emitted incrementally by [`CmafSegmenter`].
#[derive(Debug, Clone)]
pub enum CmafEvent {
    Init(CmafInitSegment),
    Part(CmafPart),
    Segment(CmafSegment),
}

/// Sans-I/O CMAF segmenter turning [`MediaFrame`] streams into [`CmafInitSegment`],
/// [`CmafPart`], and [`CmafSegment`] events with continuous monotonic `tfdt` decode timestamps.
pub struct CmafSegmenter {
    config: CmafSegmenterConfig,
    mux: FragmentMux,
    styp: Bytes,
    msn: u64,
    segment: OpenSegment,
    pending_emsgs: Vec<EventMessageBox>,
    previous_end_ns: Option<u64>,
}

#[derive(Default)]
struct OpenSegment {
    parts: Vec<CmafPartMeta>,
    chunks: Vec<Bytes>,
    bytes: usize,
    start_ns: u64,
    end_ns: u64,
    discontinuity: bool,
}

impl CmafSegmenter {
    pub fn new(config: CmafSegmenterConfig) -> Mp4AdapterResult<Self> {
        Self::for_profile(config, SegmentProfile::Cmaf)
    }

    /// Build complete ISO BMFF DASH media segments without advertising
    /// CMAF compatibility. The same mux owns the sample clocks and cuts.
    pub fn new_isoff_live(config: CmafSegmenterConfig) -> Mp4AdapterResult<Self> {
        Self::for_profile(config, SegmentProfile::IsoffLive)
    }

    fn for_profile(config: CmafSegmenterConfig, profile: SegmentProfile) -> Mp4AdapterResult<Self> {
        if !config.expect_video && !config.expect_audio {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        Ok(Self {
            config,
            styp: profile.styp()?,
            mux: FragmentMux::new(
                TrackSelection::Expected {
                    video: config.expect_video,
                    audio: config.expect_audio,
                    max_frames: config.max_pending_frames,
                    max_bytes: config.max_pending_bytes,
                },
                config.max_segment_bytes,
                InitKind::Segmented(profile, config.av2_entry),
            ),
            msn: 0,
            segment: OpenSegment::default(),
            pending_emsgs: Vec::new(),
            previous_end_ns: None,
        })
    }

    pub fn with_cenc(mut self, cenc: CencProtectionConfig) -> Mp4AdapterResult<Self> {
        self.mux.set_cenc(cenc)?;
        Ok(self)
    }

    pub fn queue_emsg(&mut self, emsg: EventMessageBox) {
        self.pending_emsgs.push(emsg);
    }

    pub fn init_emitted(&self) -> bool {
        self.mux.initialized()
    }

    pub fn stats(&self) -> Mp4MuxStats {
        self.mux.stats
    }

    fn startup_cut_count(&self) -> Option<usize> {
        let samples = match (
            self.mux.video.samples.as_slice(),
            self.mux.audio.samples.as_slice(),
        ) {
            (samples, []) | ([], samples) => samples,
            // Local gaps in a paired fragment are encoded as separate traf runs.
            _ => return None,
        };
        samples
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, s)| s.gap_before.then_some(i))
    }

    fn ensure_init(
        &mut self,
        pending_init: &mut Option<PreparedInit>,
        events: &mut Vec<CmafEvent>,
    ) -> Mp4AdapterResult<()> {
        if self.mux.initialized() || pending_init.is_some() || self.mux.pending_samples() == 0 {
            return Ok(());
        }
        let prepared = self.mux.prepare_init(None)?;
        let bytes = prepared.bytes.clone();
        let video = self.mux.video_cfg.as_ref();
        let audio = self.mux.audio_cfg.as_ref();
        let cenc = self
            .mux
            .cenc
            .as_ref()
            .map(CencProtectionConfig::init_metadata)
            .transpose()?;
        // AV2 needs a resolved declaration at its first accepted access point.
        // For other codecs, an unavailable value suppresses the entire CODECS
        // attribute through codecs_attr(), without losing the media itself.
        let video_codec_rfc6381 = video.and_then(|cfg| rfc6381_codec_string(&cfg.entry));
        if video_codec_rfc6381.is_none()
            && let Some(cfg) = video
            && Av2SampleEntryKind::from_fourcc(cfg.entry.format()).is_some()
        {
            return Err(Mp4AdapterError::UnsupportedCodec(format!(
                "no unambiguous manifest declaration for {}",
                cfg.entry.format()
            )));
        }
        events.push(CmafEvent::Init(CmafInitSegment {
            bytes,
            video_codec_rfc6381,
            audio_codec_rfc6381: audio.and_then(|cfg| rfc6381_codec_string(&cfg.entry)),
            audio_config: audio.map(|cfg| Arc::clone(&cfg.config)),
            video_dimensions: video.map(|cfg| (cfg.width, cfg.height)),
            has_video: video.is_some(),
            has_audio: audio.is_some(),
            cenc,
        }));
        *pending_init = Some(prepared);
        // While waiting for the second config a single track can span
        // several disjoint runs. Close only the earlier runs here so that
        // the last one can still be paired with the incoming track.
        while let Some(count) = self.startup_cut_count() {
            self.flush_part(pending_init, Boundary::startup_cut(count), events)?;
            self.finish_segment(true, events)?;
        }
        Ok(())
    }

    fn flush_part(
        &mut self,
        pending_init: &mut Option<PreparedInit>,
        boundary: Boundary<'_>,
        events: &mut Vec<CmafEvent>,
    ) -> Mp4AdapterResult<()> {
        let mut fragments = self.mux.flush_with_init(pending_init.as_ref(), boundary)?;
        let Some(first) = fragments.first() else {
            return Ok(());
        };
        *pending_init = None;
        let first_ns = first.start_ns;
        let floor_ns = self.previous_end_ns.unwrap_or_default();
        let post_gap_start_ns = fragments
            .iter()
            .filter_map(|f| f.first_start_from(floor_ns))
            .min();
        let end_ns = fragments.iter().map(|f| f.end_ns).max().expect("nonempty");
        let tracks: CmafTrackSpans = fragments.iter().map(|f| f.tracks).sum();
        let independent = (self.mux.video_cfg.is_none()
            || tracks.video.is_some_and(|s| s.starts_with_sync_sample))
            && tracks.audio.is_none_or(|s| s.starts_with_sync_sample);
        // A local gap can require an extra tfdt without advancing the
        // presentation clock twice. Publish the runs together as one part.
        let raw = if fragments.len() == 1 {
            fragments.pop().unwrap().bytes
        } else {
            let mut out = BytesMut::with_capacity(fragments.iter().map(|f| f.bytes.len()).sum());
            for fragment in fragments {
                out.extend_from_slice(&fragment.bytes);
            }
            out.freeze()
        };
        let segment = &mut self.segment;
        let part_index = segment.parts.len() as u32;
        if part_index == 0 {
            // Track clocks have different resolutions. Only a break selected by
            // the planner can start a new timeline, never a rounding difference.
            segment.start_ns = if segment.discontinuity {
                post_gap_start_ns.unwrap_or_else(|| first_ns.max(floor_ns))
            } else {
                self.previous_end_ns.unwrap_or(first_ns)
            };
            segment.end_ns = segment.start_ns;
        }
        let start_ns = segment.end_ns;
        // A trailing catch-up sample flushed at EOF or a hard byte limit can end
        // within an interval already covered by a straddling peer packet. Keep
        // each track's tfdt intact and advance the part timeline minimally.
        let end_ns = end_ns.max(start_ns.saturating_add(1_000));
        segment.end_ns = end_ns;
        let duration_ns = end_ns - start_ns;
        let bytes = merge_init_and_segment(&self.styp, &raw);
        segment.parts.push(CmafPartMeta {
            part_index,
            tracks,
            duration_ns,
            independent,
            size_bytes: bytes.len(),
        });
        segment.bytes += raw.len();
        segment.chunks.push(raw.clone());
        events.push(CmafEvent::Part(CmafPart {
            msn: self.msn,
            tracks,
            part_index,
            start_ns,
            discontinuity: part_index == 0 && segment.discontinuity,
            duration_ns,
            independent,
            raw_moof_mdat: raw,
            bytes,
        }));
        Ok(())
    }

    fn finish_segment(&mut self, gap: bool, events: &mut Vec<CmafEvent>) -> Mp4AdapterResult<()> {
        if self.segment.parts.is_empty() {
            return Ok(());
        }
        let segment = std::mem::take(&mut self.segment);
        let seg_events = std::mem::take(&mut self.pending_emsgs);
        let mut encoded_emsgs = Vec::with_capacity(seg_events.len());
        let mut emsg_bytes_len = 0usize;
        for ev in &seg_events {
            let b = encode_box(FourCC::EMSG, ev)?;
            emsg_bytes_len += b.len();
            encoded_emsgs.push(b);
        }
        let mut raw_buf = BytesMut::with_capacity(segment.bytes);
        let mut archive_buf = BytesMut::with_capacity(emsg_bytes_len + segment.bytes);
        let mut bytes = BytesMut::with_capacity(self.styp.len() + emsg_bytes_len + segment.bytes);
        bytes.extend_from_slice(&self.styp);
        for b in encoded_emsgs {
            archive_buf.extend_from_slice(&b);
            bytes.extend_from_slice(&b);
        }
        for chunk in segment.chunks {
            raw_buf.extend_from_slice(&chunk);
            archive_buf.extend_from_slice(&chunk);
            bytes.extend_from_slice(&chunk);
        }
        self.previous_end_ns = Some(segment.end_ns);
        self.segment.discontinuity = gap;
        // The first audio run can follow a video-only first part. A later
        // back-pointer within this segment does not affect its start.
        let independent = segment.parts[0].independent
            && segment
                .parts
                .iter()
                .find_map(|p| p.tracks.audio)
                .is_none_or(|audio| audio.starts_with_sync_sample);
        events.push(CmafEvent::Segment(CmafSegment {
            msn: self.msn,
            start_ns: segment.start_ns,
            discontinuity: segment.discontinuity,
            duration_ns: segment.end_ns - segment.start_ns,
            independent,
            parts: segment.parts,
            events: seg_events,
            bytes: bytes.freeze(),
            archive_bytes: archive_buf.freeze(),
            raw_moof_mdat: raw_buf.freeze(),
        }));
        self.msn += 1;
        Ok(())
    }

    /// The first decoded picture can present after a later B-frame. Wait
    /// for the first part boundary before freezing tfdt and elst in that case,
    /// including when audio arrives before the first picture. Never defer a
    /// budget fallback or a disjoint startup run that must already be flushed.
    fn await_video_clock(&self) -> bool {
        let mux = &self.mux;
        !mux.initialized()
            && mux.video_cfg.is_some()
            && mux
                .video
                .samples
                .first()
                .is_none_or(|s| s.pts_ns != i128::from(s.dts_ns))
            && mux.pending_samples() < self.config.max_pending_frames
            && mux.pending_bytes < self.config.max_pending_bytes
            && self.startup_cut_count().is_none()
    }

    /// Push one [`MediaFrame`] and collect any newly available init, parts and segments.
    pub fn push_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Vec<CmafEvent>> {
        let mut events = Vec::new();
        let mut pending_init = None;
        match self.mux.select(frame)? {
            Input::Ignored => return Ok(events),
            Input::Configured => {}
            Input::Sample(mut next) => {
                let cut = self.plan(&next);
                // A modest VFR delay may cross the hard ceiling even when the
                // cadence alone would accept it as continuous lookahead.
                if cut == (Cut::Segment { gap: true }) && !next.sample.gap_before {
                    next.sample.gap_before = true;
                    if let Track::Video { cadence, .. } = &mut next.track {
                        cadence.keep_rate_from(self.mux.video_cadence);
                        cadence.last_ns = Some(next.sample.dts_ns);
                    }
                }
                if cut != Cut::Keep {
                    self.ensure_init(&mut pending_init, &mut events)?;
                    self.flush_part(&mut pending_init, self.cut_boundary(&next), &mut events)?;
                    if let Cut::Segment { gap } = cut {
                        self.finish_segment(gap, &mut events)?;
                    }
                }
                self.mux.push(next);
            }
        }
        if self.mux.ready() && !self.await_video_clock() {
            self.ensure_init(&mut pending_init, &mut events)?;
        }
        if let Some(init) = pending_init {
            self.mux.commit_init(&init);
        }
        Ok(events)
    }

    /// Explicit EOF drains any available track, even when its peer never arrived.
    pub fn finish(&mut self) -> Mp4AdapterResult<Vec<CmafEvent>> {
        if self.mux.waiting_for_av2() {
            return Err(Mp4AdapterError::InvalidFragment(
                "AV2 presentation ended before its first closed sample".into(),
            ));
        }
        let mut events = Vec::new();
        let mut pending_init = None;
        self.ensure_init(&mut pending_init, &mut events)?;
        self.flush_part(&mut pending_init, Boundary::default(), &mut events)?;
        self.finish_segment(false, &mut events)?;
        if let Some(init) = pending_init {
            self.mux.commit_init(&init);
        }
        Ok(events)
    }
}

/// Concatenate an initialization segment and its media bytes.
pub fn merge_init_and_segment(init: &[u8], segment: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(init.len() + segment.len());
    buf.extend_from_slice(init);
    buf.extend_from_slice(segment);
    buf.freeze()
}
