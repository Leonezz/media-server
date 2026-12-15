use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use codec_common::FrameType;
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, MovieBox, MovieFragmentBox, TrackExtendsBox},
    fourcc::FourCC,
    header::BoxHeader,
};
use wire_codec::{ByteReader, WireDecode};

use crate::{
    demux::{
        ActiveAudioState, ActiveVideoState, Mp4DemuxConfig, Mp4FileInfo, build_audio_frame,
        build_startup_frames, build_video_frame, compute_duration_ns, init_selected_tracks,
    },
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind, resolve_moof_samples},
    mux::{
        BufferedSample, DEFAULT_FRAGMENT_DURATION_NS, DEFAULT_MAX_FRAGMENT_BYTES,
        DEFAULT_MAX_FRAGMENT_DURATION_NS, DEFAULT_VIDEO_STEP_TICKS, FragmentTrackBuffer,
        Mp4MuxStats, MuxAudioConfig, MuxVideoConfig, PreparedTraf, VIDEO_TIMESCALE,
        audio_sample_intrinsic_ticks, build_fmp4_init_segment, build_mux_audio_config,
        encode_fmp4_fragment, encode_video_sample_payload, prepare_track_fragment,
    },
    track::encode_video_sample_entry,
};

const DEFAULT_MAX_LIVE_BOX_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_MAX_LIVE_BUFFER_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_SAMPLES_PER_FRAGMENT: usize = 65_536;

/// Controls how [`Fmp4StreamMuxEngine`] groups samples into `[moof][mdat]` fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentMode {
    /// Emit a fragment starting at each video keyframe (or ~2s for audio-only streams).
    EveryKeyframe,
    /// Low-latency CMAF chunked mode: flush on every video frame (when `flush_on_video_frame`)
    /// or as soon as buffered samples reach `max_fragment_duration_ns`.
    LowLatency {
        max_fragment_duration_ns: u64,
        flush_on_video_frame: bool,
    },
}

impl Default for FragmentMode {
    fn default() -> Self {
        Self::LowLatency {
            max_fragment_duration_ns: 200_000_000,
            flush_on_video_frame: true,
        }
    }
}

/// Configuration for the Sans-I/O [`Fmp4StreamMuxEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fmp4StreamMuxConfig {
    pub expect_video: bool,
    pub expect_audio: bool,
    pub fragment_mode: FragmentMode,
    /// Maximum frames held before emitting the initialization segment when an expected track config
    /// has not yet arrived.
    pub max_pending_frames: usize,
    /// Maximum payload bytes held before emitting the initialization segment.
    pub max_pending_bytes: usize,
    /// Hard upper bound on fragment duration (nanoseconds) before force-cutting a non-keyframe fragment.
    pub max_fragment_duration_ns: u64,
    /// Hard upper bound on buffered payload bytes per fragment before force-cutting.
    pub max_fragment_bytes: usize,
}

impl Default for Fmp4StreamMuxConfig {
    fn default() -> Self {
        Self {
            expect_video: true,
            expect_audio: true,
            fragment_mode: FragmentMode::default(),
            max_pending_frames: 64,
            max_pending_bytes: 8 * 1024 * 1024,
            max_fragment_duration_ns: DEFAULT_MAX_FRAGMENT_DURATION_NS,
            max_fragment_bytes: DEFAULT_MAX_FRAGMENT_BYTES,
        }
    }
}

/// Single self-contained ISO BMFF chunk emitted by [`Fmp4StreamMuxEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4EmittedChunk {
    /// `true` for the `[ftyp][moov]` initialization segment, `false` for a `[moof][mdat]` fragment.
    pub is_init: bool,
    /// Encoded `[ftyp][moov]` or single `[moof][mdat]` bytes.
    pub bytes: Bytes,
    /// Number of video samples packaged inside this fragment (`0` when `is_init == true`).
    pub video_samples: usize,
    /// Number of audio samples packaged inside this fragment (`0` when `is_init == true`).
    pub audio_samples: usize,
}

/// Detailed push trace returned by [`Fmp4StreamMuxEngine::push_frame_traced`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fmp4MuxPushTrace {
    /// Whether `frame` was accepted into the muxer rather than ignored (e.g. disabled track,
    /// unselected simulcast layer, missing config, duplicate config, or metadata).
    pub accepted: bool,
    /// Chunks flushed *before* `frame` was buffered (e.g. closing the previous GOP right before a new IDR).
    pub chunks_before_frame: Vec<Fmp4EmittedChunk>,
    /// Chunks flushed *after* `frame` was buffered/applied (including `frame` itself when it is a sample).
    pub chunks_after_frame: Vec<Fmp4EmittedChunk>,
}

impl Fmp4MuxPushTrace {
    /// Iterate over all emitted chunks in wire emission order.
    pub fn all_chunks(&self) -> impl Iterator<Item = &Fmp4EmittedChunk> {
        self.chunks_before_frame
            .iter()
            .chain(self.chunks_after_frame.iter())
    }

    /// Consume the trace and return all emitted chunks in wire emission order.
    pub fn into_chunks(mut self) -> Vec<Fmp4EmittedChunk> {
        self.chunks_before_frame
            .append(&mut self.chunks_after_frame);
        self.chunks_before_frame
    }

    /// Concatenate all emitted chunks into a single [`Bytes`] buffer, or `None` if nothing was emitted.
    pub fn combined_bytes(&self) -> Option<Bytes> {
        combine_emitted_chunks(
            self.chunks_before_frame
                .iter()
                .chain(self.chunks_after_frame.iter()),
        )
    }
}

fn combine_emitted_chunks<'a>(
    chunks: impl IntoIterator<Item = &'a Fmp4EmittedChunk>,
) -> Option<Bytes> {
    let list: Vec<&Fmp4EmittedChunk> = chunks.into_iter().collect();
    match list.as_slice() {
        [] => None,
        [single] => Some(single.bytes.clone()),
        many => {
            let total: usize = many.iter().map(|c| c.bytes.len()).sum();
            let mut buf = BytesMut::with_capacity(total);
            for chunk in many {
                buf.extend_from_slice(&chunk.bytes);
            }
            Some(buf.freeze())
        }
    }
}

/// Pure Sans-I/O live fMP4 / CMAF mux engine producing initialization bytes (`ftyp` + `moov`)
/// followed by self-contained `[moof][mdat]` fragment chunks.
pub struct Fmp4StreamMuxEngine {
    config: Fmp4StreamMuxConfig,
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
    stats: Mp4MuxStats,
}

impl Fmp4StreamMuxEngine {
    pub fn new(config: Fmp4StreamMuxConfig) -> Mp4AdapterResult<Self> {
        if !config.expect_video && !config.expect_audio {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        Ok(Self {
            config,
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
            stats: Mp4MuxStats::default(),
        })
    }

    #[inline]
    pub fn init_emitted(&self) -> bool {
        self.init_emitted
    }

    #[inline]
    pub fn pending_samples(&self) -> usize {
        self.video_buf.samples.len() + self.audio_buf.samples.len()
    }

    #[inline]
    pub fn stats(&self) -> Mp4MuxStats {
        self.stats
    }

    fn all_expected_configured(&self) -> bool {
        (!self.config.expect_video || self.video_cfg.is_some())
            && (!self.config.expect_audio || self.audio_cfg.is_some())
    }

    fn has_configured_pending_samples(&self) -> bool {
        (!self.video_buf.samples.is_empty() && self.video_cfg.is_some())
            || (!self.audio_buf.samples.is_empty() && self.audio_cfg.is_some())
    }

    fn ready_for_init(&self) -> bool {
        if self.init_emitted {
            return true;
        }
        if self.all_expected_configured() {
            return true;
        }
        self.has_configured_pending_samples()
            && (self.pending_samples() >= self.config.max_pending_frames
                || self.pending_bytes >= self.config.max_pending_bytes)
    }

    fn latest_buffered_dts_ns(&self) -> Option<u64> {
        match (
            self.video_buf.samples.last().map(|s| s.dts_ns),
            self.audio_buf.samples.last().map(|s| s.dts_ns),
        ) {
            (Some(v), Some(a)) => Some(v.max(a)),
            (Some(v), None) => Some(v),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    fn should_flush_after_config_ready(&self) -> bool {
        if !self.ready_for_init() || self.pending_samples() == 0 {
            return false;
        }
        if self.pending_bytes >= self.config.max_fragment_bytes {
            return true;
        }
        match self.config.fragment_mode {
            FragmentMode::EveryKeyframe => false,
            FragmentMode::LowLatency {
                max_fragment_duration_ns,
                flush_on_video_frame,
            } => {
                (flush_on_video_frame && !self.video_buf.samples.is_empty())
                    || self.latest_buffered_dts_ns().is_some_and(|latest| {
                        self.buffer_span_ns(latest) >= max_fragment_duration_ns
                    })
            }
        }
    }

    fn buffer_span_ns(&self, latest_dts_ns: u64) -> u64 {
        let earliest = match (
            self.video_buf.samples.first().map(|s| s.dts_ns),
            self.audio_buf.samples.first().map(|s| s.dts_ns),
        ) {
            (Some(v), Some(a)) => v.min(a),
            (Some(v), None) => v,
            (None, Some(a)) => a,
            (None, None) => return 0,
        };
        latest_dts_ns.saturating_sub(earliest)
    }

    fn should_flush_before_video_keyframe(&self, frame_dts_ns: u64) -> bool {
        let FragmentMode::EveryKeyframe = self.config.fragment_mode else {
            return false;
        };
        let Some(first) = self.video_buf.samples.first() else {
            return false;
        };
        frame_dts_ns > first.dts_ns
    }

    fn should_force_flush_video(&self, frame_dts_ns: u64, next_sample_bytes: usize) -> bool {
        if self.pending_samples() == 0 {
            return false;
        }
        if self.pending_bytes.saturating_add(next_sample_bytes) > self.config.max_fragment_bytes {
            return true;
        }
        if self.config.max_fragment_duration_ns == 0 {
            return false;
        }
        let Some(first) = self.video_buf.samples.first() else {
            return false;
        };
        frame_dts_ns.saturating_sub(first.dts_ns) >= self.config.max_fragment_duration_ns
    }

    fn should_flush_on_audio(&self, frame_dts_ns: u64, next_sample_bytes: usize) -> bool {
        let Some(first) = self.audio_buf.samples.first() else {
            return false;
        };
        if self.pending_bytes.saturating_add(next_sample_bytes) > self.config.max_fragment_bytes {
            return true;
        }
        if self.video_cfg.is_some() {
            return self.config.max_fragment_duration_ns > 0
                && self.buffer_span_ns(frame_dts_ns) >= self.config.max_fragment_duration_ns;
        }
        // Only evaluated when `self.ready_for_init()` is true: if `expect_video` was true but
        // `VideoConfig` never arrived within `max_pending_frames`/`max_pending_bytes`, initialize
        // audio-only immediately instead of buffering forever.
        if self.config.expect_video && !self.init_emitted {
            return true;
        }
        let mode_threshold = match self.config.fragment_mode {
            FragmentMode::EveryKeyframe => DEFAULT_FRAGMENT_DURATION_NS,
            FragmentMode::LowLatency {
                max_fragment_duration_ns,
                ..
            } => max_fragment_duration_ns,
        };
        let threshold = if self.config.max_fragment_duration_ns > 0 {
            mode_threshold.min(self.config.max_fragment_duration_ns)
        } else {
            mode_threshold
        };
        frame_dts_ns.saturating_sub(first.dts_ns) >= threshold
    }

    fn emit_pending_chunks(
        &mut self,
        next_video_dts_ns: Option<u64>,
        next_audio_dts_ns: Option<u64>,
        out_chunks: &mut Vec<Fmp4EmittedChunk>,
    ) -> Mp4AdapterResult<()> {
        if self.video_buf.samples.is_empty() && self.audio_buf.samples.is_empty() {
            return Ok(());
        }

        if !self.init_emitted {
            let include_video = self.config.expect_video && self.video_cfg.is_some();
            let include_audio = self.config.expect_audio && self.audio_cfg.is_some();
            if !include_video && !include_audio {
                return Ok(());
            }
            let (init_bytes, vtid, atid) = build_fmp4_init_segment(
                self.video_cfg.as_ref(),
                self.audio_cfg.as_ref(),
                include_video,
                include_audio,
            )?;
            self.video_track_id = vtid;
            self.audio_track_id = atid;
            self.init_emitted = true;
            self.stats.bytes_written += init_bytes.len() as u64;
            out_chunks.push(Fmp4EmittedChunk {
                is_init: true,
                bytes: init_bytes,
                video_samples: 0,
                audio_samples: 0,
            });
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

        let mut prepared: Vec<PreparedTraf> = Vec::with_capacity(2);
        let mut mdat_payload = BytesMut::new();
        let mut video_sample_count = 0usize;
        let mut audio_sample_count = 0usize;

        if let Some(track_id) = self.video_track_id
            && !self.video_buf.samples.is_empty()
        {
            let (traf, payload_len, _) = prepare_track_fragment(
                track_id,
                VIDEO_TIMESCALE,
                DEFAULT_VIDEO_STEP_TICKS,
                base_ns,
                next_video_dts_ns,
                &mut self.video_buf,
                &mut mdat_payload,
            )?;
            video_sample_count = traf.truns[0].samples.len();
            self.stats.video_frames += video_sample_count as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.video_buf.samples.clear();
        }

        if let Some(track_id) = self.audio_track_id
            && !self.audio_buf.samples.is_empty()
        {
            let (timescale, default_step) = self.audio_cfg.as_ref().map_or((48_000, 960), |c| {
                (c.timescale, c.default_sample_ticks.max(1))
            });
            let (traf, payload_len, _) = prepare_track_fragment(
                track_id,
                timescale,
                default_step,
                base_ns,
                next_audio_dts_ns,
                &mut self.audio_buf,
                &mut mdat_payload,
            )?;
            audio_sample_count = traf.truns[0].samples.len();
            self.stats.audio_frames += audio_sample_count as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.audio_buf.samples.clear();
        }

        self.pending_bytes = 0;

        if prepared.is_empty() {
            return Ok(());
        }

        self.fragment_seq += 1;
        let frag = encode_fmp4_fragment(self.fragment_seq, prepared, &mdat_payload)?;
        self.stats.bytes_written += frag.len() as u64;
        self.stats.fragments_written += 1;
        out_chunks.push(Fmp4EmittedChunk {
            is_init: false,
            bytes: frag,
            video_samples: video_sample_count,
            audio_samples: audio_sample_count,
        });
        Ok(())
    }

    /// Push one [`MediaFrame`] into the engine, returning detailed acceptance status and individual
    /// emitted `[ftyp][moov]` / `[moof][mdat]` chunks with exact per-fragment sample counts.
    pub fn push_frame_traced(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Fmp4MuxPushTrace> {
        let mut trace = Fmp4MuxPushTrace::default();
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if !self.config.expect_video {
                    return Ok(trace);
                }
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(trace);
                }
                let (entry, width, height, _) = encode_video_sample_entry(config)?;
                if self.init_emitted {
                    if self
                        .video_cfg
                        .as_ref()
                        .is_some_and(|existing| existing.entry == entry)
                        && self.video_track_id.is_some()
                    {
                        return Ok(trace);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible mid-stream VideoConfig reconfiguration after fMP4 initialization"
                            .to_owned(),
                    ));
                }
                if !self.video_buf.samples.is_empty()
                    && let Some(existing) = &self.video_cfg
                {
                    if existing.entry == entry {
                        return Ok(trace);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible pre-init VideoConfig change after video samples were buffered"
                            .to_owned(),
                    ));
                }
                if self.video_cfg.as_ref().is_some_and(|existing| {
                    existing.entry == entry && existing.width == width && existing.height == height
                }) {
                    return Ok(trace);
                }
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    selected_layer: layer_id.clone(),
                });
                trace.accepted = true;
                if self.should_flush_after_config_ready() {
                    self.emit_pending_chunks(None, None, &mut trace.chunks_after_frame)?;
                }
                Ok(trace)
            }
            MediaFrame::AudioConfig { config, .. } => {
                if !self.config.expect_audio {
                    return Ok(trace);
                }
                let acfg = build_mux_audio_config(config)?;
                if self.init_emitted {
                    if self.audio_cfg.as_ref().is_some_and(|existing| {
                        existing.entry == acfg.entry && existing.timescale == acfg.timescale
                    }) && self.audio_track_id.is_some()
                    {
                        return Ok(trace);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible mid-stream AudioConfig reconfiguration after fMP4 initialization"
                            .to_owned(),
                    ));
                }
                if !self.audio_buf.samples.is_empty()
                    && let Some(existing) = &self.audio_cfg
                {
                    if existing.entry == acfg.entry && existing.timescale == acfg.timescale {
                        return Ok(trace);
                    }
                    return Err(Mp4AdapterError::UnsupportedCodec(
                        "incompatible pre-init AudioConfig change after audio samples were buffered"
                            .to_owned(),
                    ));
                }
                if self.audio_cfg.as_ref().is_some_and(|existing| {
                    existing.entry == acfg.entry && existing.timescale == acfg.timescale
                }) {
                    return Ok(trace);
                }
                self.audio_cfg = Some(acfg);
                trace.accepted = true;
                if self.should_flush_after_config_ready() {
                    self.emit_pending_chunks(None, None, &mut trace.chunks_after_frame)?;
                }
                Ok(trace)
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if !self.config.expect_video {
                    return Ok(trace);
                }
                let Some(cfg) = &self.video_cfg else {
                    return Ok(trace);
                };
                if self.init_emitted && self.video_track_id.is_none() {
                    return Ok(trace);
                }
                if cfg.selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                    return Ok(trace);
                }

                let is_sync = frame_info.frame_type == FrameType::KeyFrame;
                let dts_ns = frame_info.timestamp.dts();
                let encoded = encode_video_sample_payload(payload)?;
                if self.ready_for_init()
                    && ((is_sync && self.should_flush_before_video_keyframe(dts_ns))
                        || self.should_force_flush_video(dts_ns, encoded.len()))
                {
                    self.emit_pending_chunks(Some(dts_ns), None, &mut trace.chunks_before_frame)?;
                }

                trace.accepted = true;
                self.pending_bytes += encoded.len();
                self.video_buf.first_dts_ns.get_or_insert(dts_ns);
                self.video_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: frame_info.timestamp.pts(),
                    is_sync,
                    intrinsic_duration_ticks: None,
                    payload: encoded,
                });

                if self.ready_for_init() {
                    let should_flush = match self.config.fragment_mode {
                        FragmentMode::EveryKeyframe => false,
                        FragmentMode::LowLatency {
                            max_fragment_duration_ns,
                            flush_on_video_frame,
                        } => {
                            flush_on_video_frame
                                || self.buffer_span_ns(dts_ns) >= max_fragment_duration_ns
                        }
                    };
                    if should_flush {
                        self.emit_pending_chunks(None, None, &mut trace.chunks_after_frame)?;
                    }
                }
                Ok(trace)
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if !self.config.expect_audio {
                    return Ok(trace);
                }
                let Some(acfg) = &self.audio_cfg else {
                    return Ok(trace);
                };
                if self.init_emitted && self.audio_track_id.is_none() {
                    return Ok(trace);
                }
                let intrinsic = audio_sample_intrinsic_ticks(acfg, payload);
                let dts_ns = frame_info.timestamp_nano;
                if self.ready_for_init() && self.should_flush_on_audio(dts_ns, payload.len()) {
                    self.emit_pending_chunks(None, Some(dts_ns), &mut trace.chunks_before_frame)?;
                }

                trace.accepted = true;
                self.pending_bytes += payload.len();
                self.audio_buf.first_dts_ns.get_or_insert(dts_ns);
                self.audio_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: dts_ns,
                    is_sync: true,
                    intrinsic_duration_ticks: intrinsic,
                    payload: payload.clone(),
                });

                if self.ready_for_init() {
                    let fallback_audio_init =
                        !self.init_emitted && self.config.expect_video && self.video_cfg.is_none();
                    let low_latency_ready = matches!(
                        self.config.fragment_mode,
                        FragmentMode::LowLatency {
                            max_fragment_duration_ns,
                            ..
                        } if self.buffer_span_ns(dts_ns) >= max_fragment_duration_ns
                    );
                    if fallback_audio_init || low_latency_ready {
                        self.emit_pending_chunks(None, None, &mut trace.chunks_after_frame)?;
                    }
                }
                Ok(trace)
            }
            MediaFrame::Metadata { .. } => Ok(trace),
        }
    }

    /// Push one [`MediaFrame`] into the engine, returning initialization/fragment bytes when ready.
    pub fn push_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Option<Bytes>> {
        Ok(self.push_frame_traced(frame)?.combined_bytes())
    }

    /// Return the Sans-I/O timer delay after which currently buffered samples should be force-flushed
    /// if no normal fragment boundary arrives first, or `None` when no timer should be armed.
    ///
    /// - In [`FragmentMode::LowLatency`], returns `Some(max_fragment_duration)` (clamped by
    ///   `config.max_fragment_duration_ns` when non-zero) once initialization tracks are ready and
    ///   `pending_samples() > 0`.
    /// - In [`FragmentMode::EveryKeyframe`], never arms a short timer; returns only the long-GOP
    ///   safety ceiling `Some(config.max_fragment_duration_ns)` when `config.max_fragment_duration_ns > 0`
    ///   and `pending_samples() > 0` (or `None` when `config.max_fragment_duration_ns == 0`).
    pub fn poll_flush_delay(&self) -> Option<Duration> {
        if !self.has_configured_pending_samples() {
            return None;
        }
        if !self.ready_for_init() {
            return (self.config.max_fragment_duration_ns > 0)
                .then(|| Duration::from_nanos(self.config.max_fragment_duration_ns));
        }
        match self.config.fragment_mode {
            FragmentMode::LowLatency {
                max_fragment_duration_ns,
                ..
            } => {
                let target_ns = if self.config.max_fragment_duration_ns > 0 {
                    max_fragment_duration_ns.min(self.config.max_fragment_duration_ns)
                } else {
                    max_fragment_duration_ns
                };
                Some(Duration::from_nanos(target_ns.max(1)))
            }
            FragmentMode::EveryKeyframe => (self.config.max_fragment_duration_ns > 0)
                .then(|| Duration::from_nanos(self.config.max_fragment_duration_ns)),
        }
    }

    /// Compute the monotonic deadline at which [`Self::poll_timeout`] becomes due for samples
    /// first buffered at `first_buffered_at`.
    #[inline]
    pub fn next_deadline(&self, first_buffered_at: Instant) -> Option<Instant> {
        self.poll_flush_delay()
            .and_then(|delay| first_buffered_at.checked_add(delay))
    }

    /// Flush pending samples when a scheduled [`Self::poll_flush_delay`] timer expires, returning
    /// discrete `[ftyp][moov]` / `[moof][mdat]` chunks. Does nothing if no flush timer is applicable.
    pub fn poll_timeout_traced(&mut self) -> Mp4AdapterResult<Vec<Fmp4EmittedChunk>> {
        if self.poll_flush_delay().is_none() {
            return Ok(Vec::new());
        }
        let mut chunks = Vec::new();
        self.emit_pending_chunks(None, None, &mut chunks)?;
        Ok(chunks)
    }

    /// Flush pending samples when a scheduled [`Self::poll_flush_delay`] timer expires.
    pub fn poll_timeout(&mut self) -> Mp4AdapterResult<Option<Bytes>> {
        let chunks = self.poll_timeout_traced()?;
        Ok(combine_emitted_chunks(&chunks))
    }

    /// Pure Sans-I/O deadline check: flushes pending chunks if `now >= self.next_deadline(first_buffered_at)`.
    pub fn poll_deadline_traced(
        &mut self,
        first_buffered_at: Instant,
        now: Instant,
    ) -> Mp4AdapterResult<Vec<Fmp4EmittedChunk>> {
        if self
            .next_deadline(first_buffered_at)
            .is_some_and(|deadline| now >= deadline)
        {
            self.poll_timeout_traced()
        } else {
            Ok(Vec::new())
        }
    }

    /// Pure Sans-I/O deadline check returning combined bytes when `now >= self.next_deadline(first_buffered_at)`.
    pub fn poll_deadline(
        &mut self,
        first_buffered_at: Instant,
        now: Instant,
    ) -> Mp4AdapterResult<Option<Bytes>> {
        let chunks = self.poll_deadline_traced(first_buffered_at, now)?;
        Ok(combine_emitted_chunks(&chunks))
    }

    /// Explicitly drain any remaining buffered samples at stream EOF as discrete chunks.
    #[inline]
    pub fn finish_eof_traced(&mut self) -> Mp4AdapterResult<Vec<Fmp4EmittedChunk>> {
        self.flush_traced()
    }

    /// Explicitly drain any remaining buffered samples at stream EOF.
    #[inline]
    pub fn finish_eof(&mut self) -> Mp4AdapterResult<Option<Bytes>> {
        self.flush()
    }

    /// Force flush any buffered samples as discrete `[ftyp][moov]` / `[moof][mdat]` chunks.
    pub fn flush_traced(&mut self) -> Mp4AdapterResult<Vec<Fmp4EmittedChunk>> {
        let mut chunks = Vec::new();
        self.emit_pending_chunks(None, None, &mut chunks)?;
        Ok(chunks)
    }

    /// Force flush any buffered samples (emitting `ftyp+moov` beforehand if not yet emitted).
    pub fn flush(&mut self) -> Mp4AdapterResult<Option<Bytes>> {
        let chunks = self.flush_traced()?;
        Ok(combine_emitted_chunks(&chunks))
    }
}

/// Configuration for the Sans-I/O incremental [`Fmp4StreamDemuxEngine`].
#[derive(Debug, Clone)]
pub struct Fmp4StreamDemuxConfig {
    pub demux: Mp4DemuxConfig,
    pub max_box_size: usize,
    pub max_buffer_bytes: usize,
    /// Maximum total samples permitted across all `trun`s inside a single `moof` fragment.
    pub max_samples_per_fragment: usize,
    /// Whether a subsequent `moov` initialization box may re-initialize track state mid-stream.
    pub allow_reinit_moov: bool,
}

impl Default for Fmp4StreamDemuxConfig {
    fn default() -> Self {
        Self {
            demux: Mp4DemuxConfig::default(),
            max_box_size: DEFAULT_MAX_LIVE_BOX_BYTES,
            max_buffer_bytes: DEFAULT_MAX_LIVE_BUFFER_BYTES,
            max_samples_per_fragment: DEFAULT_MAX_SAMPLES_PER_FRAGMENT,
            allow_reinit_moov: true,
        }
    }
}

struct PendingMoof {
    samples: Vec<FragmentSample>,
}

/// Pure Sans-I/O incremental fMP4 / CMAF stream demuxer suitable for async chunked HTTP streams.
pub struct Fmp4StreamDemuxEngine {
    config: Fmp4StreamDemuxConfig,
    buf: BytesMut,
    bytes_consumed: u64,
    ftyp_brand: Option<String>,
    file_info: Option<Mp4FileInfo>,
    video: Option<ActiveVideoState>,
    audio: Option<ActiveAudioState>,
    all_trex: Vec<TrackExtendsBox>,
    timeline_shift_ns: Option<i128>,
    pending_moof: Option<PendingMoof>,
    awaiting_mdat: bool,
    allow_optional_empty_mdat: bool,
}

impl Fmp4StreamDemuxEngine {
    pub fn new(config: Fmp4StreamDemuxConfig) -> Self {
        Self {
            config,
            buf: BytesMut::new(),
            bytes_consumed: 0,
            ftyp_brand: None,
            file_info: None,
            video: None,
            audio: None,
            all_trex: Vec::new(),
            timeline_shift_ns: None,
            pending_moof: None,
            awaiting_mdat: false,
            allow_optional_empty_mdat: false,
        }
    }

    #[inline]
    pub fn file_info(&self) -> Option<&Mp4FileInfo> {
        self.file_info.as_ref()
    }

    #[inline]
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len()
    }

    #[inline]
    pub fn bytes_consumed(&self) -> u64 {
        self.bytes_consumed
    }

    /// Returns `true` when no partial box bytes remain buffered and no `moof` is waiting for its `mdat`.
    #[inline]
    pub fn is_at_box_boundary(&self) -> bool {
        self.buf.is_empty() && !self.awaiting_mdat
    }

    /// Feed an arbitrary byte slice into the demuxer, appending decoded frames to `out`.
    pub fn push_bytes(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
    ) -> Mp4AdapterResult<usize> {
        self.push_bytes_with_boxes(chunk, out, |_, _| {})
    }

    /// Feed an arbitrary byte slice into the demuxer, invoking `on_box(fourcc, raw_box_bytes)` for
    /// each complete top-level ISO BMFF box encountered and appending decoded frames to `out`.
    pub fn push_bytes_with_boxes<F>(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
        mut on_box: F,
    ) -> Mp4AdapterResult<usize>
    where
        F: FnMut(FourCC, &[u8]),
    {
        self.push_bytes_traced(chunk, out, |box_type, raw_box, _frames| {
            on_box(box_type, raw_box.as_ref());
        })
    }

    /// Feed an arbitrary byte slice into the demuxer, invoking
    /// `on_box(fourcc, raw_box_bytes, emitted_frames)` for each complete top-level ISO BMFF box
    /// encountered along with the exact slice of frames produced by handling that box.
    ///
    /// If handling a box fails mid-processing (for example mid-`mdat`), any partial frames emitted
    /// by that box are rolled back from `out` and `on_box(box_type, &raw_box, &[])` is invoked
    /// before returning the error.
    pub fn push_bytes_traced<F>(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
        mut on_box: F,
    ) -> Mp4AdapterResult<usize>
    where
        F: FnMut(FourCC, &Bytes, &[MediaFrame]),
    {
        if self
            .buf
            .len()
            .checked_add(chunk.len())
            .is_none_or(|total| total > self.config.max_buffer_bytes)
        {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "fMP4 stream buffer exceeded max_buffer_bytes ({})",
                self.config.max_buffer_bytes
            )));
        }
        if !chunk.is_empty() {
            self.buf.extend_from_slice(chunk);
        }

        let start_out = out.len();
        while let Some((box_type, header_size, total_size)) = self.peek_box_header()? {
            if self.buf.len() < total_size {
                break;
            }
            let box_start = self.bytes_consumed;
            let raw_box = self.buf.split_to(total_size).freeze();
            self.bytes_consumed = self.bytes_consumed.saturating_add(total_size as u64);

            let payload = raw_box.slice(header_size..total_size);
            let payload_start = box_start + header_size as u64;
            let box_frame_start = out.len();
            match self.handle_box(box_type, box_start, payload_start, payload, out) {
                Ok(()) => {
                    on_box(box_type, &raw_box, &out[box_frame_start..]);
                }
                Err(err) => {
                    out.truncate(box_frame_start);
                    on_box(box_type, &raw_box, &[]);
                    return Err(err);
                }
            }
        }

        Ok(out.len() - start_out)
    }

    /// Validate that the stream ended cleanly on a complete top-level box and fragment boundary.
    pub fn finish_eof(&self) -> Mp4AdapterResult<()> {
        if !self.buf.is_empty() {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "truncated trailing MP4 box ({} unparsed bytes)",
                self.buf.len()
            )));
        }
        if self.pending_moof.is_some() || self.awaiting_mdat {
            return Err(Mp4AdapterError::InvalidFragment(
                "unexpected EOF waiting for fragment mdat".into(),
            ));
        }
        if self.file_info.is_none() {
            return Err(Mp4AdapterError::MissingMoov);
        }
        Ok(())
    }

    fn peek_box_header(&self) -> Mp4AdapterResult<Option<(FourCC, usize, usize)>> {
        if self.buf.len() < 8 {
            return Ok(None);
        }
        let compact_size = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        let box_type = FourCC::new([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
        if compact_size == 0 {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "open-ended {box_type} box (size=0) is unsupported in live fMP4 streams"
            )));
        }
        let (total_u64, mut header_size) = if compact_size == 1 {
            if self.buf.len() < 16 {
                return Ok(None);
            }
            let mut large = [0u8; 8];
            large.copy_from_slice(&self.buf[8..16]);
            (u64::from_be_bytes(large), 16usize)
        } else {
            (u64::from(compact_size), 8usize)
        };

        if box_type == FourCC::UUID {
            if self.buf.len() < header_size + 16 {
                return Ok(None);
            }
            header_size += 16;
        }

        if total_u64 < header_size as u64 {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "invalid {box_type} box size {total_u64} smaller than header {header_size}"
            )));
        }
        let total_size = usize::try_from(total_u64).map_err(|_| {
            Mp4AdapterError::InvalidFragment(format!("{box_type} box size exceeds platform usize"))
        })?;
        if total_size > self.config.max_box_size {
            return Err(Mp4AdapterError::InvalidFragment(format!(
                "{box_type} box size {total_size} exceeds max_box_size ({})",
                self.config.max_box_size
            )));
        }
        Ok(Some((box_type, header_size, total_size)))
    }

    fn handle_box(
        &mut self,
        box_type: FourCC,
        box_start: u64,
        payload_start: u64,
        payload: Bytes,
        out: &mut Vec<MediaFrame>,
    ) -> Mp4AdapterResult<()> {
        if box_type == FourCC::FTYP || box_type == FourCC::STYP {
            self.allow_optional_empty_mdat = false;
            let reinit_ftyp_allowed = box_type == FourCC::FTYP
                && self.file_info.is_some()
                && self.config.allow_reinit_moov;
            if (self.pending_moof.is_some() || self.awaiting_mdat) && !reinit_ftyp_allowed {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered ftyp/styp before fragment mdat".into(),
                ));
            }
            let parsed = FileTypeBox::decode_exact(payload)?;
            if box_type == FourCC::FTYP || self.ftyp_brand.is_none() {
                self.ftyp_brand = Some(parsed.major_brand.to_string());
            }
            return Ok(());
        }

        if box_type == FourCC::MOOV {
            self.allow_optional_empty_mdat = false;
            if self.file_info.is_some() {
                if !self.config.allow_reinit_moov {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "duplicate initialization moov box is disallowed by allow_reinit_moov=false"
                            .into(),
                    ));
                }
                self.pending_moof = None;
                self.awaiting_mdat = false;
                self.timeline_shift_ns = None;
            } else if self.pending_moof.is_some() || self.awaiting_mdat {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered moov before fragment mdat".into(),
                ));
            }
            let moov = MovieBox::decode_exact(payload)?;
            let has_nonempty_stbl = moov
                .tracks
                .iter()
                .any(|t| t.mdia.minf.stbl.stsz.sample_count() > 0);
            if has_nonempty_stbl && !moov.has_mvex() {
                return Err(Mp4AdapterError::InvalidFragment(
                    "non-fragmented MP4 with sample tables is unsupported in streaming demuxer"
                        .into(),
                ));
            }

            let (video_state, audio_state) = init_selected_tracks(&moov, &self.config.demux)?;
            let duration_ns = compute_duration_ns(&moov, None, None);
            let startup_frames = build_startup_frames(
                video_state.as_ref(),
                audio_state.as_ref(),
                None,
                (duration_ns > 0).then_some(duration_ns as f64 / 1_000_000_000.0),
            );

            self.file_info = Some(Mp4FileInfo {
                major_brand: self.ftyp_brand.clone(),
                duration_ns,
                is_fragmented: true,
                video_track_id: video_state.as_ref().map(|v| v.track_id),
                video_codec: video_state.as_ref().map(|v| v.codec),
                width: video_state.as_ref().and_then(|v| v.width),
                height: video_state.as_ref().and_then(|v| v.height),
                audio_track_id: audio_state.as_ref().map(|a| a.track_id),
                audio_codec: audio_state.as_ref().map(|a| a.codec),
                sample_rate: audio_state.as_ref().map(|a| a.format.sample_rate.as_hz()),
                channels: audio_state.as_ref().map(|a| a.format.channels.count()),
                total_video_samples: 0,
                total_audio_samples: 0,
                has_b_frames: false,
            });
            self.all_trex = moov
                .mvex
                .as_ref()
                .map(|m| m.trexs.clone())
                .unwrap_or_default();
            self.video = video_state;
            self.audio = audio_state;
            out.extend(startup_frames);
            return Ok(());
        }

        if box_type == FourCC::MOOF {
            self.allow_optional_empty_mdat = false;
            if self.file_info.is_none() {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered moof before initialization moov in stream".into(),
                ));
            }
            if self.pending_moof.is_some() || self.awaiting_mdat {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered next moof before mdat for previous fragment".into(),
                ));
            }
            precheck_moof_sample_limit(&payload, self.config.max_samples_per_fragment)?;
            let moof = MovieFragmentBox::decode_exact(payload)?;
            let (total_samples, total_bytes) = count_moof_samples_and_bytes(
                &moof,
                &self.all_trex,
                self.config.max_samples_per_fragment,
            )?;
            let resolved = resolve_moof_samples(
                &moof,
                box_start,
                self.video.as_mut().map(|v| &mut v.frag),
                self.audio.as_mut().map(|a| &mut a.frag),
                &self.all_trex,
            )?;
            if total_samples == 0 || total_bytes == 0 {
                self.awaiting_mdat = false;
                self.pending_moof = None;
                self.allow_optional_empty_mdat = true;
            } else {
                self.awaiting_mdat = true;
                if !resolved.is_empty() {
                    self.pending_moof = Some(PendingMoof { samples: resolved });
                }
            }
            return Ok(());
        }

        if box_type == FourCC::MDAT {
            if self.file_info.is_none() {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered mdat before initialization moov / moof".into(),
                ));
            }
            if !self.awaiting_mdat {
                if self.allow_optional_empty_mdat && payload.is_empty() {
                    self.allow_optional_empty_mdat = false;
                    return Ok(());
                }
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered mdat before initialization moov / moof".into(),
                ));
            }
            self.allow_optional_empty_mdat = false;
            self.awaiting_mdat = false;
            let Some(mut pending) = self.pending_moof.take() else {
                return Ok(());
            };
            let payload_end = payload_start + payload.len() as u64;
            let shift = *self.timeline_shift_ns.get_or_insert_with(|| {
                let min_ts = pending
                    .samples
                    .iter()
                    .map(|s| s.sample.dts_ns.min(s.sample.pts_ns))
                    .min()
                    .unwrap_or(0);
                if min_ts < 0 { -min_ts } else { 0 }
            });
            if shift != 0 {
                for s in &mut pending.samples {
                    s.sample.dts_ns += shift;
                    s.sample.pts_ns += shift;
                }
            }

            for &fs in &pending.samples {
                let end = fs
                    .sample
                    .file_offset
                    .checked_add(u64::from(fs.sample.size))
                    .ok_or_else(|| Mp4AdapterError::InvalidFragment("offset overflow".into()))?;
                if fs.sample.file_offset < payload_start || end > payload_end {
                    return Err(Mp4AdapterError::InvalidFragment(format!(
                        "fragment sample range [{}, {}) outside mdat [{}, {})",
                        fs.sample.file_offset, end, payload_start, payload_end
                    )));
                }
                let rel = (fs.sample.file_offset - payload_start) as usize;
                let raw = payload.slice(rel..rel + fs.sample.size as usize);
                match fs.kind {
                    FragmentTrackKind::Video => {
                        let v = self.video.as_mut().expect("video state exists");
                        let (cfg_opt, frame) =
                            build_video_frame(v, raw, fs.sample, fs.flags_explicit)?;
                        if let Some(cfg) = cfg_opt {
                            out.push(cfg);
                        }
                        out.push(frame);
                    }
                    FragmentTrackKind::Audio => {
                        let a = self.audio.as_ref().expect("audio state exists");
                        out.push(build_audio_frame(a, raw, fs.sample));
                    }
                }
            }
            return Ok(());
        }

        // Auxiliary boxes (`free`, `skip`, `sidx`, `prft`, `emsg`, `mfra`, `uuid`, etc.) are skipped safely.
        Ok(())
    }
}

/// Pre-scan raw `moof` child boxes (`traf` -> `trun`) before `MovieFragmentBox::decode_exact` so
/// zero-field `trun` boxes with huge `sample_count` cannot amplify allocations before checking
/// `max_samples_per_fragment`.
fn precheck_moof_sample_limit(moof_payload: &[u8], max_samples: usize) -> Mp4AdapterResult<()> {
    let mut reader = ByteReader::from_slice(moof_payload);
    let mut total_samples = 0usize;
    while reader.has_remaining() {
        let Ok(hdr) = BoxHeader::decode(&mut reader) else {
            break;
        };
        let payload_len = match hdr.payload_size {
            Some(sz) => match usize::try_from(sz) {
                Ok(n) if n <= reader.remaining() => n,
                _ => break,
            },
            None => reader.remaining(),
        };
        let Ok(mut sub) = reader.split_sub_reader(payload_len) else {
            break;
        };
        if hdr.box_type != FourCC::TRAF {
            continue;
        }
        while sub.has_remaining() {
            let Ok(child_hdr) = BoxHeader::decode(&mut sub) else {
                break;
            };
            let child_len = match child_hdr.payload_size {
                Some(sz) => match usize::try_from(sz) {
                    Ok(n) if n <= sub.remaining() => n,
                    _ => break,
                },
                None => sub.remaining(),
            };
            let Ok(mut trun_sub) = sub.split_sub_reader(child_len) else {
                break;
            };
            if child_hdr.box_type == FourCC::TRUN && trun_sub.remaining() >= 8 {
                let _version_flags = trun_sub.read_u32_be()?;
                let sample_count = trun_sub.read_u32_be()? as usize;
                total_samples = total_samples.checked_add(sample_count).ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("moof sample count overflow".into())
                })?;
                if total_samples > max_samples {
                    return Err(Mp4AdapterError::InvalidFragment(format!(
                        "moof sample count {total_samples} exceeds max_samples_per_fragment ({max_samples})"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn count_moof_samples_and_bytes(
    moof: &MovieFragmentBox,
    all_trex: &[TrackExtendsBox],
    max_samples: usize,
) -> Mp4AdapterResult<(usize, u64)> {
    let mut total_samples = 0usize;
    let mut total_bytes = 0u64;
    for traf in &moof.trafs {
        let default_size = traf
            .tfhd
            .default_sample_size
            .or_else(|| {
                all_trex
                    .iter()
                    .find(|t| t.track_id == traf.tfhd.track_id)
                    .map(|t| t.default_sample_size)
            })
            .unwrap_or(0);
        for trun in &traf.truns {
            total_samples = total_samples
                .checked_add(trun.sample_count as usize)
                .ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("moof sample count overflow".into())
                })?;
            if total_samples > max_samples {
                return Err(Mp4AdapterError::InvalidFragment(format!(
                    "moof sample count {total_samples} exceeds max_samples_per_fragment ({max_samples})"
                )));
            }
            for s in &trun.samples {
                let sz = u64::from(s.size.unwrap_or(default_size));
                total_bytes = total_bytes.checked_add(sz).ok_or_else(|| {
                    Mp4AdapterError::InvalidFragment("moof total sample byte size overflow".into())
                })?;
            }
        }
    }
    Ok((total_samples, total_bytes))
}
