//! Shared Sans-I/O CMAF (ISO/IEC 23000-19) segmenter & low-latency part builder.
//!
//! Produces an immutable initialization segment (`ftyp` + `moov`/`mvex`), sub-second chunked
//! [`CmafPart`]s (`[styp][moof][mdat]` + raw `[moof][mdat]`), and complete GOP-aligned
//! [`CmafSegment`]s (`[styp]` + concatenated `[moof][mdat]` parts) usable simultaneously by
//! HLS/LL-HLS and MPEG-DASH/LL-DASH packagers without duplicate muxing.

use bytes::{Bytes, BytesMut};
use codec_common::FrameType;
use media_core::MediaFrame;

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::{
        BufferedSample, CadenceTracker, DEFAULT_MAX_FRAGMENT_BYTES,
        DEFAULT_MAX_FRAGMENT_DURATION_NS, DEFAULT_VIDEO_STEP_NS, DEFAULT_VIDEO_STEP_TICKS,
        FragmentTrackBuffer, MAX_STEADY_SAMPLE_STEP_NS, Mp4MuxStats, MuxAudioConfig,
        MuxVideoConfig, PreparedTraf, VIDEO_TIMESCALE, audio_sample_intrinsic_ticks,
        build_cmaf_init_segment, build_mux_audio_config, encode_fmp4_fragment, encode_styp_box,
        encode_video_sample_payload, prepare_track_fragment, rescale_ticks_to_ns,
    },
    track::{encode_video_sample_entry, rfc6381_codec_string},
};

/// Configuration for [`CmafSegmenter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmafSegmenterConfig {
    pub expect_video: bool,
    pub expect_audio: bool,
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
    /// Maximum buffered samples before emitting init when an expected track config has not arrived.
    pub max_pending_frames: usize,
    /// Maximum buffered payload bytes before emitting init when an expected track config has not arrived.
    pub max_pending_bytes: usize,
}

impl Default for CmafSegmenterConfig {
    fn default() -> Self {
        Self {
            expect_video: true,
            expect_audio: true,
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
    pub video_dimensions: Option<(u32, u32)>,
    pub has_video: bool,
    pub has_audio: bool,
}

impl CmafInitSegment {
    /// Format combined RFC 6381 `CODECS` attribute value (e.g. `"avc1.64001f,mp4a.40.2"`).
    pub fn codecs_attr(&self) -> Option<String> {
        match (&self.video_codec_rfc6381, &self.audio_codec_rfc6381) {
            (Some(v), Some(a)) => Some(format!("{v},{a}")),
            (Some(v), None) => Some(v.clone()),
            (None, Some(a)) => Some(a.clone()),
            (None, None) => None,
        }
    }
}

/// Single sub-segment CMAF chunk / LL-HLS partial segment.
#[derive(Debug, Clone)]
pub struct CmafPart {
    pub msn: u64,
    pub part_index: u32,
    pub duration_ns: u64,
    pub independent: bool,
    /// `[moof][mdat]` without leading `styp` (used directly inside full `CmafSegment` or LL-DASH CTE).
    pub raw_moof_mdat: Bytes,
    /// Standalone `[styp][moof][mdat]` byte sequence for independent LL-HLS part fetches.
    pub bytes: Bytes,
}

/// Metadata summary of a [`CmafPart`] stored on its parent [`CmafSegment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmafPartMeta {
    pub part_index: u32,
    pub duration_ns: u64,
    pub independent: bool,
    pub size_bytes: usize,
}

/// Complete GOP-aligned CMAF media segment composed of one or more `[moof][mdat]` parts.
#[derive(Debug, Clone)]
pub struct CmafSegment {
    pub msn: u64,
    pub start_ns: u64,
    pub duration_ns: u64,
    pub independent: bool,
    pub parts: Vec<CmafPartMeta>,
    /// Shared complete segment bytes (`[styp]` followed by concatenated `raw_moof_mdat` chunks).
    pub bytes: Bytes,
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
    styp_bytes: Bytes,
    init_emitted: bool,
    video_track_id: Option<u32>,
    audio_track_id: Option<u32>,
    video_cfg: Option<MuxVideoConfig>,
    audio_cfg: Option<MuxAudioConfig>,
    base_dts_ns: Option<u64>,
    fragment_seq: u32,
    video_buf: FragmentTrackBuffer,
    audio_buf: FragmentTrackBuffer,
    pending_bytes: usize,

    current_msn: u64,
    next_part_index: u32,
    seg_start_dts_ns: Option<u64>,
    part_start_dts_ns: Option<u64>,
    last_video_dts_ns: Option<u64>,
    video_cadence_ns: CadenceTracker,
    predicted_video_end_ns: Option<u64>,
    last_audio_dts_ns: Option<u64>,
    predicted_audio_end_ns: Option<u64>,
    committed_media_end_ns: Option<u64>,
    seg_independent: bool,
    seg_part_metas: Vec<CmafPartMeta>,
    seg_raw_chunks: Vec<Bytes>,
    seg_raw_bytes: usize,
    seg_duration_ns: u64,
    cumulative_duration_ns: u64,

    stats: Mp4MuxStats,
}

impl CmafSegmenter {
    pub fn new(config: CmafSegmenterConfig) -> Mp4AdapterResult<Self> {
        if !config.expect_video && !config.expect_audio {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        Ok(Self {
            config,
            styp_bytes: encode_styp_box()?,
            init_emitted: false,
            video_track_id: None,
            audio_track_id: None,
            video_cfg: None,
            audio_cfg: None,
            base_dts_ns: None,
            fragment_seq: 0,
            video_buf: FragmentTrackBuffer::default(),
            audio_buf: FragmentTrackBuffer::default(),
            pending_bytes: 0,
            current_msn: 0,
            next_part_index: 0,
            seg_start_dts_ns: None,
            part_start_dts_ns: None,
            last_video_dts_ns: None,
            video_cadence_ns: CadenceTracker::default(),
            predicted_video_end_ns: None,
            last_audio_dts_ns: None,
            predicted_audio_end_ns: None,
            committed_media_end_ns: None,
            seg_independent: false,
            seg_part_metas: Vec::new(),
            seg_raw_chunks: Vec::new(),
            seg_raw_bytes: 0,
            seg_duration_ns: 0,
            cumulative_duration_ns: 0,
            stats: Mp4MuxStats::default(),
        })
    }

    #[inline]
    pub fn init_emitted(&self) -> bool {
        self.init_emitted
    }

    #[inline]
    pub fn stats(&self) -> Mp4MuxStats {
        self.stats
    }

    #[inline]
    fn pending_samples(&self) -> usize {
        self.video_buf.samples.len() + self.audio_buf.samples.len()
    }

    fn all_expected_configured(&self) -> bool {
        (!self.config.expect_video || self.video_cfg.is_some())
            && (!self.config.expect_audio || self.audio_cfg.is_some())
    }

    fn ready_for_init(&self) -> bool {
        if self.init_emitted {
            return true;
        }
        if self.all_expected_configured() {
            return true;
        }
        let has_any_ready = (!self.video_buf.samples.is_empty() && self.video_cfg.is_some())
            || (!self.audio_buf.samples.is_empty() && self.audio_cfg.is_some());
        has_any_ready
            && (self.pending_samples() >= self.config.max_pending_frames
                || self.pending_bytes >= self.config.max_pending_bytes)
    }

    #[inline]
    fn active_segment_bytes(&self) -> usize {
        self.seg_raw_bytes.saturating_add(self.pending_bytes)
    }

    fn is_audio_only_mode(&self) -> bool {
        !self.config.expect_video
            || (self.init_emitted && self.video_track_id.is_none())
            || (self.video_cfg.is_none() && self.ready_for_init())
    }

    fn part_buffer_span_ns(&self, latest_dts_ns: u64) -> u64 {
        let Some(start) = self.part_start_dts_ns else {
            return 0;
        };
        latest_dts_ns.saturating_sub(start)
    }

    fn seg_elapsed_ns(&self, latest_dts_ns: u64) -> u64 {
        let Some(start) = self.seg_start_dts_ns else {
            return 0;
        };
        latest_dts_ns.saturating_sub(start)
    }

    fn ensure_init(&mut self, events: &mut Vec<CmafEvent>) -> Mp4AdapterResult<bool> {
        if self.init_emitted {
            return Ok(true);
        }
        if !self.ready_for_init() {
            return Ok(false);
        }
        let include_video = self.config.expect_video && self.video_cfg.is_some();
        let include_audio = self.config.expect_audio && self.audio_cfg.is_some();
        if !include_video && !include_audio {
            return Ok(false);
        }
        let (bytes, vtid, atid) = build_cmaf_init_segment(
            self.video_cfg.as_ref(),
            self.audio_cfg.as_ref(),
            include_video,
            include_audio,
        )?;
        self.video_track_id = vtid;
        self.audio_track_id = atid;
        self.init_emitted = true;

        let video_codec_rfc6381 = self
            .video_cfg
            .as_ref()
            .and_then(|c| rfc6381_codec_string(&c.entry));
        let audio_codec_rfc6381 = self
            .audio_cfg
            .as_ref()
            .and_then(|c| rfc6381_codec_string(&c.entry));
        let video_dimensions = self.video_cfg.as_ref().map(|c| (c.width, c.height));
        self.stats.bytes_written += bytes.len() as u64;

        events.push(CmafEvent::Init(CmafInitSegment {
            bytes,
            video_codec_rfc6381,
            audio_codec_rfc6381,
            video_dimensions,
            has_video: vtid.is_some(),
            has_audio: atid.is_some(),
        }));
        Ok(true)
    }

    fn flush_part(
        &mut self,
        end_dts_ns: Option<u64>,
        next_video_dts_ns: Option<u64>,
        next_audio_dts_ns: Option<u64>,
        events: &mut Vec<CmafEvent>,
    ) -> Mp4AdapterResult<()> {
        if self.video_buf.samples.is_empty() && self.audio_buf.samples.is_empty() {
            return Ok(());
        }
        if !self.ensure_init(events)? {
            return Ok(());
        }

        if self.base_dts_ns.is_none() {
            self.base_dts_ns = match (self.video_buf.first_dts_ns, self.audio_buf.first_dts_ns) {
                (Some(v), Some(a)) => Some(v.min(a)),
                (Some(v), None) => Some(v),
                (None, Some(a)) => Some(a),
                (None, None) => None,
            };
        }
        let base_ns = self.base_dts_ns.unwrap_or(0);

        let part_independent = if self.video_track_id.is_some() {
            self.video_buf.samples.first().is_some_and(|s| s.is_sync)
        } else {
            true
        };
        if self.next_part_index == 0 {
            self.seg_independent = part_independent;
        }

        let earliest_buffered = match (
            self.video_buf.samples.first().map(|s| s.dts_ns),
            self.audio_buf.samples.first().map(|s| s.dts_ns),
        ) {
            (Some(v), Some(a)) => Some(v.min(a)),
            (Some(v), None) => Some(v),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        };

        let mut prepared: Vec<PreparedTraf> = Vec::with_capacity(2);
        let mut mdat_payload = BytesMut::new();
        let mut frag_end_ns: Option<u64> = None;

        if let Some(track_id) = self.video_track_id
            && !self.video_buf.samples.is_empty()
        {
            let (traf, payload_len, track_end_ns) = prepare_track_fragment(
                track_id,
                VIDEO_TIMESCALE,
                DEFAULT_VIDEO_STEP_TICKS,
                base_ns,
                next_video_dts_ns,
                &mut self.video_buf,
                &mut mdat_payload,
            )?;
            self.predicted_video_end_ns = None;
            frag_end_ns = Some(frag_end_ns.map_or(track_end_ns, |prev| prev.max(track_end_ns)));
            self.stats.video_frames += traf.truns[0].samples.len() as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.video_buf.samples.clear();
            self.predicted_video_end_ns = None;
        }

        if let Some(track_id) = self.audio_track_id
            && !self.audio_buf.samples.is_empty()
        {
            let (timescale, default_step) = self.audio_cfg.as_ref().map_or((48_000, 960), |c| {
                (c.timescale, c.default_sample_ticks.max(1))
            });
            let (traf, payload_len, track_end_ns) = prepare_track_fragment(
                track_id,
                timescale,
                default_step,
                base_ns,
                next_audio_dts_ns,
                &mut self.audio_buf,
                &mut mdat_payload,
            )?;
            self.predicted_audio_end_ns = None;
            frag_end_ns = Some(frag_end_ns.map_or(track_end_ns, |prev| prev.max(track_end_ns)));
            self.stats.audio_frames += traf.truns[0].samples.len() as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.audio_buf.samples.clear();
            self.predicted_audio_end_ns = None;
        }

        self.pending_bytes = 0;
        if prepared.is_empty() {
            return Ok(());
        }

        if let Some(f_end) = frag_end_ns {
            self.committed_media_end_ns = Some(
                self.committed_media_end_ns
                    .map_or(f_end, |prev| prev.max(f_end)),
            );
        }

        self.fragment_seq += 1;
        let raw_moof_mdat = encode_fmp4_fragment(self.fragment_seq, prepared, &mdat_payload)?;
        let mut standalone = BytesMut::with_capacity(self.styp_bytes.len() + raw_moof_mdat.len());
        standalone.extend_from_slice(&self.styp_bytes);
        standalone.extend_from_slice(&raw_moof_mdat);
        let part_bytes = standalone.freeze();

        let resolved_end = end_dts_ns
            .or(self.committed_media_end_ns)
            .or(frag_end_ns)
            .or(earliest_buffered)
            .unwrap_or(0);
        let part_start = self
            .part_start_dts_ns
            .or(earliest_buffered)
            .unwrap_or(resolved_end);
        let effective_end = resolved_end.max(part_start);
        self.committed_media_end_ns = Some(
            self.committed_media_end_ns
                .map_or(effective_end, |prev| prev.max(effective_end)),
        );
        let duration_ns = effective_end.saturating_sub(part_start).max(1_000_000);
        let part_index = self.next_part_index;
        self.next_part_index += 1;
        if next_video_dts_ns.is_some()
            || next_audio_dts_ns.is_some()
            || self.is_audio_only_mode()
            || self.part_start_dts_ns.is_some()
        {
            self.part_start_dts_ns = Some(effective_end);
        }
        self.seg_duration_ns = self.seg_duration_ns.saturating_add(duration_ns);

        self.stats.bytes_written += raw_moof_mdat.len() as u64;
        self.stats.fragments_written += 1;

        self.seg_part_metas.push(CmafPartMeta {
            part_index,
            duration_ns,
            independent: part_independent,
            size_bytes: part_bytes.len(),
        });
        self.seg_raw_bytes += raw_moof_mdat.len();
        self.seg_raw_chunks.push(raw_moof_mdat.clone());

        events.push(CmafEvent::Part(CmafPart {
            msn: self.current_msn,
            part_index,
            duration_ns,
            independent: part_independent,
            raw_moof_mdat,
            bytes: part_bytes,
        }));
        Ok(())
    }

    fn emit_accumulated_segment(
        &mut self,
        next_start_dts_ns: Option<u64>,
        events: &mut Vec<CmafEvent>,
    ) {
        if self.seg_raw_chunks.is_empty() {
            return;
        }

        let total_len: usize = self.styp_bytes.len() + self.seg_raw_bytes;
        let mut buf = BytesMut::with_capacity(total_len);
        buf.extend_from_slice(&self.styp_bytes);
        for chunk in self.seg_raw_chunks.drain(..) {
            buf.extend_from_slice(&chunk);
        }
        self.seg_raw_bytes = 0;

        let msn = self.current_msn;
        let parts = std::mem::take(&mut self.seg_part_metas);
        let duration_ns = std::mem::take(&mut self.seg_duration_ns);
        let start_ns = self.cumulative_duration_ns;
        self.cumulative_duration_ns = self.cumulative_duration_ns.saturating_add(duration_ns);
        let independent = std::mem::take(&mut self.seg_independent);

        self.current_msn += 1;
        self.next_part_index = 0;
        self.seg_start_dts_ns = next_start_dts_ns;
        self.part_start_dts_ns = next_start_dts_ns;

        events.push(CmafEvent::Segment(CmafSegment {
            msn,
            start_ns,
            duration_ns,
            independent,
            parts,
            bytes: buf.freeze(),
        }));
    }

    fn finalize_segment(
        &mut self,
        end_dts_ns: Option<u64>,
        next_video_dts_ns: Option<u64>,
        next_audio_dts_ns: Option<u64>,
        events: &mut Vec<CmafEvent>,
    ) -> Mp4AdapterResult<()> {
        self.flush_part(end_dts_ns, next_video_dts_ns, next_audio_dts_ns, events)?;
        let next_start = if next_video_dts_ns.is_some()
            || next_audio_dts_ns.is_some()
            || self.is_audio_only_mode()
        {
            let fallback = end_dts_ns.or(self.committed_media_end_ns).unwrap_or(0);
            Some(self.part_start_dts_ns.unwrap_or(fallback).max(fallback))
        } else {
            None
        };
        self.emit_accumulated_segment(next_start, events);
        Ok(())
    }

    /// Cut a part or full segment at video timestamp `dts_ns`, holding back any already-buffered
    /// audio samples at `>= dts_ns` so they belong to the new part/segment starting at `dts_ns`
    /// without producing 0/1 ms clamped bridge parts.
    fn cut_at_video_boundary(
        &mut self,
        dts_ns: u64,
        finalize_seg: bool,
        events: &mut Vec<CmafEvent>,
    ) -> Mp4AdapterResult<()> {
        let split_idx = self
            .audio_buf
            .samples
            .partition_point(|s| s.dts_ns < dts_ns);
        let deferred_audio: Vec<BufferedSample> =
            self.audio_buf.samples.drain(split_idx..).collect();
        let deferred_bytes: usize = deferred_audio.iter().map(|s| s.payload.len()).sum();
        self.pending_bytes = self.pending_bytes.saturating_sub(deferred_bytes);
        let next_audio_dts = deferred_audio.first().map(|s| s.dts_ns);

        if finalize_seg {
            if !self.video_buf.samples.is_empty() || !self.audio_buf.samples.is_empty() {
                self.flush_part(Some(dts_ns), Some(dts_ns), next_audio_dts, events)?;
            }
            let next_start = Some(self.part_start_dts_ns.unwrap_or(dts_ns).max(dts_ns));
            self.emit_accumulated_segment(next_start, events);
        } else {
            self.flush_part(Some(dts_ns), Some(dts_ns), next_audio_dts, events)?;
        }

        self.pending_bytes += deferred_bytes;
        self.audio_buf.samples = deferred_audio;
        Ok(())
    }

    fn note_video_sample(&mut self, dts_ns: u64) {
        if self.seg_start_dts_ns.is_none() {
            let start = self
                .audio_buf
                .samples
                .first()
                .map_or(dts_ns, |s| s.dts_ns.min(dts_ns));
            self.seg_start_dts_ns = Some(start);
            self.part_start_dts_ns.get_or_insert(start);
        } else {
            self.part_start_dts_ns.get_or_insert(dts_ns);
        }
        self.video_cadence_ns
            .observe_dts(dts_ns, MAX_STEADY_SAMPLE_STEP_NS);
        self.last_video_dts_ns = Some(dts_ns);
        let step_ns = self.video_cadence_ns.step_or(DEFAULT_VIDEO_STEP_NS);
        // Revisable prediction for the currently buffered tail sample (never `.max()` stale predictions).
        self.predicted_video_end_ns = Some(dts_ns.saturating_add(step_ns.max(1_000_000)));
    }

    fn note_audio_sample(&mut self, dts_ns: u64, sample_dur_ns: u64) {
        if self.is_audio_only_mode() || self.last_video_dts_ns.is_some() || self.current_msn > 0 {
            self.seg_start_dts_ns.get_or_insert(dts_ns);
            self.part_start_dts_ns.get_or_insert(dts_ns);
        }
        self.last_audio_dts_ns = Some(dts_ns);
        // Revisable prediction for the currently buffered tail sample.
        self.predicted_audio_end_ns = Some(dts_ns.saturating_add(sample_dur_ns.max(1_000_000)));
    }

    /// Push one [`MediaFrame`] into the CMAF segmenter, collecting zero or more [`CmafEvent`]s.
    pub fn push_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Vec<CmafEvent>> {
        let mut events = Vec::new();
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if !self.config.expect_video {
                    return Ok(events);
                }
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(events);
                }
                let (entry, width, height, _) = encode_video_sample_entry(config)?;
                if self.init_emitted {
                    if self
                        .video_cfg
                        .as_ref()
                        .is_some_and(|existing| existing.entry == entry)
                        && self.video_track_id.is_some()
                    {
                        return Ok(events);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible mid-stream VideoConfig reconfiguration after CMAF initialization"
                            .to_owned(),
                    ));
                }
                if !self.video_buf.samples.is_empty()
                    && let Some(existing) = &self.video_cfg
                {
                    if existing.entry == entry {
                        return Ok(events);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible pre-init VideoConfig change after video samples were buffered"
                            .to_owned(),
                    ));
                }
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    selected_layer: layer_id.clone(),
                });
                if self.pending_samples() > 0 {
                    let _ = self.ensure_init(&mut events)?;
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                if !self.config.expect_audio {
                    return Ok(events);
                }
                let acfg = build_mux_audio_config(config)?;
                if self.init_emitted {
                    if self.audio_cfg.as_ref().is_some_and(|existing| {
                        existing.entry == acfg.entry && existing.timescale == acfg.timescale
                    }) && self.audio_track_id.is_some()
                    {
                        return Ok(events);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible mid-stream AudioConfig reconfiguration after CMAF initialization"
                            .to_owned(),
                    ));
                }
                if !self.audio_buf.samples.is_empty()
                    && let Some(existing) = &self.audio_cfg
                {
                    if existing.entry == acfg.entry && existing.timescale == acfg.timescale {
                        return Ok(events);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible pre-init AudioConfig change after audio samples were buffered"
                            .to_owned(),
                    ));
                }
                self.audio_cfg = Some(acfg);
                if self.pending_samples() > 0 {
                    let _ = self.ensure_init(&mut events)?;
                }
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if !self.config.expect_video {
                    return Ok(events);
                }
                let Some(cfg) = &self.video_cfg else {
                    return Ok(events);
                };
                if self.init_emitted && self.video_track_id.is_none() {
                    return Ok(events);
                }
                if cfg.selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                    return Ok(events);
                }

                let is_sync = frame_info.frame_type == FrameType::KeyFrame;
                let dts_ns = frame_info.timestamp.dts();
                let encoded = encode_video_sample_payload(payload)?;

                if self.ready_for_init() {
                    let has_seg_video =
                        !self.seg_raw_chunks.is_empty() || !self.video_buf.samples.is_empty();
                    // When video resumes with an IDR after an audio-only silent-video outage
                    // (`last_video_dts_ns.is_some() && video_buf.samples.is_empty()`), close any
                    // pre-resume (< dts_ns) non-independent outage segment cleanly so the resumed
                    // IDR starts an independent segment!
                    let resume_after_silence = is_sync
                        && self.last_video_dts_ns.is_some()
                        && self.video_buf.samples.is_empty()
                        && (!self.seg_raw_chunks.is_empty()
                            || self
                                .audio_buf
                                .samples
                                .first()
                                .is_some_and(|s| s.dts_ns < dts_ns));
                    let recovery_cut = is_sync
                        && !self.seg_raw_chunks.is_empty()
                        && !self.seg_independent
                        && self.seg_elapsed_ns(dts_ns) > 0;
                    let keyframe_cut = is_sync
                        && has_seg_video
                        && self.seg_elapsed_ns(dts_ns) >= self.config.min_segment_duration_ns;
                    let projected_video_step_ns = self.video_cadence_ns.peek_step_at(
                        dts_ns,
                        MAX_STEADY_SAMPLE_STEP_NS,
                        DEFAULT_VIDEO_STEP_NS,
                    );
                    let ceiling_cut = has_seg_video
                        && ((self.config.max_segment_duration_ns > 0
                            && self
                                .seg_elapsed_ns(dts_ns)
                                .saturating_add(projected_video_step_ns)
                                > self.config.max_segment_duration_ns)
                            || self.active_segment_bytes().saturating_add(encoded.len())
                                > self.config.max_segment_bytes);

                    if resume_after_silence || recovery_cut || keyframe_cut || ceiling_cut {
                        self.cut_at_video_boundary(dts_ns, true, &mut events)?;
                    } else if !self.video_buf.samples.is_empty()
                        && self.part_buffer_span_ns(dts_ns) >= self.config.part_target_duration_ns
                    {
                        self.cut_at_video_boundary(dts_ns, false, &mut events)?;
                    }
                }

                self.note_video_sample(dts_ns);
                self.pending_bytes += encoded.len();
                self.video_buf.first_dts_ns.get_or_insert(dts_ns);
                self.video_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: frame_info.timestamp.pts(),
                    is_sync,
                    intrinsic_duration_ticks: None,
                    payload: encoded,
                });
                let _ = self.ensure_init(&mut events)?;
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if !self.config.expect_audio {
                    return Ok(events);
                }
                let (intrinsic, sample_dur_ns) = {
                    let Some(acfg) = &self.audio_cfg else {
                        return Ok(events);
                    };
                    if self.init_emitted && self.audio_track_id.is_none() {
                        return Ok(events);
                    }
                    let intrinsic = audio_sample_intrinsic_ticks(acfg, payload);
                    let ticks = intrinsic.unwrap_or(acfg.default_sample_ticks).max(1);
                    let dur_ns = rescale_ticks_to_ns(u64::from(ticks), acfg.timescale.max(1));
                    (intrinsic, dur_ns)
                };

                let dts_ns = frame_info.timestamp_nano;
                let audio_only = self.is_audio_only_mode();

                if audio_only && let Some(first_audio_dts) = self.audio_buf.first_dts_ns {
                    self.seg_start_dts_ns.get_or_insert(first_audio_dts);
                    self.part_start_dts_ns.get_or_insert(first_audio_dts);
                }

                if self.ready_for_init() {
                    if audio_only {
                        let has_seg_audio =
                            !self.seg_raw_chunks.is_empty() || !self.audio_buf.samples.is_empty();
                        let target_dur = if self.config.max_segment_duration_ns > 0 {
                            self.config
                                .target_segment_duration_ns
                                .min(self.config.max_segment_duration_ns)
                        } else {
                            self.config.target_segment_duration_ns
                        };
                        let seg_cut = has_seg_audio
                            && (self.seg_elapsed_ns(dts_ns).saturating_add(sample_dur_ns)
                                > target_dur
                                || self.active_segment_bytes().saturating_add(payload.len())
                                    > self.config.max_segment_bytes);
                        if seg_cut {
                            self.finalize_segment(Some(dts_ns), None, Some(dts_ns), &mut events)?;
                        } else if !self.audio_buf.samples.is_empty()
                            && self.part_buffer_span_ns(dts_ns)
                                >= self.config.part_target_duration_ns
                        {
                            self.flush_part(Some(dts_ns), None, Some(dts_ns), &mut events)?;
                        }
                    } else if let Some(last_v_dts) = self.last_video_dts_ns {
                        // Video track is active: normal cuts follow video keyframes, but if video
                        // goes silent, audio still flushes parts and force-cuts fallback segments!
                        let has_seg_media =
                            !self.seg_raw_chunks.is_empty() || self.pending_samples() > 0;
                        let max_dur_exceeded = self.config.max_segment_duration_ns > 0
                            && self.seg_elapsed_ns(dts_ns).saturating_add(sample_dur_ns)
                                > self.config.max_segment_duration_ns;
                        let byte_ceiling_exceeded = self.pending_samples() > 0
                            && self.active_segment_bytes().saturating_add(payload.len())
                                > self.config.max_segment_bytes;
                        let video_silent_for_part = dts_ns.saturating_sub(last_v_dts)
                            >= self.config.part_target_duration_ns;

                        if has_seg_media && (max_dur_exceeded || byte_ceiling_exceeded) {
                            self.finalize_segment(Some(dts_ns), None, Some(dts_ns), &mut events)?;
                        } else if video_silent_for_part
                            && self.pending_samples() > 0
                            && self.part_buffer_span_ns(dts_ns)
                                >= self.config.part_target_duration_ns
                        {
                            self.flush_part(Some(dts_ns), None, Some(dts_ns), &mut events)?;
                        }
                    } else if self.current_msn == 0 {
                        // Hold pre-first-video-sample audio so seg_0 starts on the initial IDR,
                        // only force-cutting if pre-video audio hits the segment duration/byte ceiling.
                        let pre_video_span_exceeded = self.config.max_segment_duration_ns > 0
                            && self.audio_buf.samples.first().is_some_and(|first| {
                                dts_ns
                                    .saturating_sub(first.dts_ns)
                                    .saturating_add(sample_dur_ns)
                                    > self.config.max_segment_duration_ns
                            });
                        let byte_ceiling_exceeded = self.pending_samples() > 0
                            && self.active_segment_bytes().saturating_add(payload.len())
                                > self.config.max_segment_bytes;
                        if pre_video_span_exceeded || byte_ceiling_exceeded {
                            if let Some(first_audio) = self.audio_buf.samples.first() {
                                self.seg_start_dts_ns.get_or_insert(first_audio.dts_ns);
                                self.part_start_dts_ns.get_or_insert(first_audio.dts_ns);
                            }
                            self.finalize_segment(Some(dts_ns), None, Some(dts_ns), &mut events)?;
                        }
                    } else {
                        // Initial video still has not arrived after an earlier fallback cut:
                        // continue emitting audio fallback parts and segments smoothly.
                        let has_seg_media =
                            !self.seg_raw_chunks.is_empty() || self.pending_samples() > 0;
                        let max_dur_exceeded = self.config.max_segment_duration_ns > 0
                            && self.seg_elapsed_ns(dts_ns).saturating_add(sample_dur_ns)
                                > self.config.max_segment_duration_ns;
                        let byte_ceiling_exceeded = self.pending_samples() > 0
                            && self.active_segment_bytes().saturating_add(payload.len())
                                > self.config.max_segment_bytes;
                        if has_seg_media && (max_dur_exceeded || byte_ceiling_exceeded) {
                            self.finalize_segment(Some(dts_ns), None, Some(dts_ns), &mut events)?;
                        } else if self.pending_samples() > 0
                            && self.part_buffer_span_ns(dts_ns)
                                >= self.config.part_target_duration_ns
                        {
                            self.flush_part(Some(dts_ns), None, Some(dts_ns), &mut events)?;
                        }
                    }
                }

                self.note_audio_sample(dts_ns, sample_dur_ns);
                self.pending_bytes += payload.len();
                self.audio_buf.first_dts_ns.get_or_insert(dts_ns);
                self.audio_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: dts_ns,
                    is_sync: true,
                    intrinsic_duration_ticks: intrinsic,
                    payload: payload.clone(),
                });
                let _ = self.ensure_init(&mut events)?;
            }
            MediaFrame::Metadata { .. } => {}
        }
        Ok(events)
    }

    /// Flush any pending buffered samples and finalize the last active CMAF segment at EOS.
    pub fn finish(&mut self) -> Mp4AdapterResult<Vec<CmafEvent>> {
        let mut events = Vec::new();
        if self.seg_raw_chunks.is_empty() && self.pending_samples() == 0 {
            return Ok(events);
        }
        if self.seg_start_dts_ns.is_none() {
            let first_dts = match (
                self.video_buf.samples.first().map(|s| s.dts_ns),
                self.audio_buf.samples.first().map(|s| s.dts_ns),
            ) {
                (Some(v), Some(a)) => Some(v.min(a)),
                (Some(v), None) => Some(v),
                (None, Some(a)) => Some(a),
                (None, None) => None,
            };
            if let Some(start) = first_dts {
                self.seg_start_dts_ns = Some(start);
                self.part_start_dts_ns.get_or_insert(start);
            }
        }
        self.finalize_segment(None, None, None, &mut events)?;
        Ok(events)
    }
}

/// Convenience helper checking whether `Arc<CmafSegment>` or byte buffers are valid; kept internal-free.
pub fn merge_init_and_segment(init: &[u8], segment: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(init.len() + segment.len());
    buf.extend_from_slice(init);
    buf.extend_from_slice(segment);
    buf.freeze()
}
