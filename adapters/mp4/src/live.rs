use bytes::{Bytes, BytesMut};
use codec_common::FrameType;
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{FileTypeBox, MovieBox, MovieFragmentBox, TrackExtendsBox},
    fourcc::FourCC,
};
use wire_codec::WireDecode;

use crate::{
    demux::{
        ActiveAudioState, ActiveVideoState, Mp4DemuxConfig, Mp4FileInfo, build_audio_frame,
        build_startup_frames, build_video_frame, compute_duration_ns, init_selected_tracks,
    },
    errors::{Mp4AdapterError, Mp4AdapterResult},
    fragment::{FragmentSample, FragmentTrackKind, resolve_moof_samples},
    mux::{
        BufferedSample, DEFAULT_FRAGMENT_DURATION_NS, DEFAULT_VIDEO_STEP_TICKS,
        FragmentTrackBuffer, Mp4MuxStats, MuxAudioConfig, MuxVideoConfig, PreparedTraf,
        VIDEO_TIMESCALE, build_fmp4_init_segment, encode_fmp4_fragment,
        encode_video_sample_payload, prepare_track_fragment,
    },
    track::encode_audio_sample_entry,
    track::encode_video_sample_entry,
};

const DEFAULT_MAX_LIVE_BOX_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_MAX_LIVE_BUFFER_BYTES: usize = 64 * 1024 * 1024;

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
}

impl Default for Fmp4StreamMuxConfig {
    fn default() -> Self {
        Self {
            expect_video: true,
            expect_audio: true,
            fragment_mode: FragmentMode::default(),
            max_pending_frames: 64,
            max_pending_bytes: 8 * 1024 * 1024,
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

    fn should_flush_audio_only(&self, frame_dts_ns: u64) -> bool {
        if self.video_cfg.is_some() || self.config.expect_video && !self.init_emitted {
            return false;
        }
        let Some(first) = self.audio_buf.samples.first() else {
            return false;
        };
        let threshold = match self.config.fragment_mode {
            FragmentMode::EveryKeyframe => DEFAULT_FRAGMENT_DURATION_NS,
            FragmentMode::LowLatency {
                max_fragment_duration_ns,
                ..
            } => max_fragment_duration_ns,
        };
        frame_dts_ns.saturating_sub(first.dts_ns) >= threshold
    }

    fn emit_pending(&mut self) -> Mp4AdapterResult<Option<Bytes>> {
        if self.video_buf.samples.is_empty() && self.audio_buf.samples.is_empty() {
            return Ok(None);
        }

        let mut out = BytesMut::new();
        if !self.init_emitted {
            let include_video = self.config.expect_video && self.video_cfg.is_some();
            let include_audio = self.config.expect_audio && self.audio_cfg.is_some();
            if !include_video && !include_audio {
                return Ok(None);
            }
            let (init_bytes, vtid, atid) = build_fmp4_init_segment(
                self.video_cfg.as_ref(),
                self.audio_cfg.as_ref(),
                include_video,
                include_audio,
            )?;
            self.video_track_id = vtid;
            self.audio_track_id = atid;
            out.extend_from_slice(&init_bytes);
            self.init_emitted = true;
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

        if let Some(track_id) = self.video_track_id
            && !self.video_buf.samples.is_empty()
        {
            let (traf, payload_len) = prepare_track_fragment(
                track_id,
                VIDEO_TIMESCALE,
                DEFAULT_VIDEO_STEP_TICKS,
                base_ns,
                &mut self.video_buf,
                &mut mdat_payload,
            )?;
            self.stats.video_frames += traf.truns[0].samples.len() as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.video_buf.samples.clear();
        }

        if let Some(track_id) = self.audio_track_id
            && !self.audio_buf.samples.is_empty()
        {
            let timescale = self.audio_cfg.as_ref().map_or(48_000, |c| c.timescale);
            let default_step = (timescale / 50).max(1);
            let (traf, payload_len) = prepare_track_fragment(
                track_id,
                timescale,
                default_step,
                base_ns,
                &mut self.audio_buf,
                &mut mdat_payload,
            )?;
            self.stats.audio_frames += traf.truns[0].samples.len() as u64;
            prepared.push(PreparedTraf { traf, payload_len });
        } else {
            self.audio_buf.samples.clear();
        }

        self.pending_bytes = 0;

        if prepared.is_empty() {
            return if out.is_empty() {
                Ok(None)
            } else {
                self.stats.bytes_written += out.len() as u64;
                Ok(Some(out.freeze()))
            };
        }

        self.fragment_seq += 1;
        let frag = encode_fmp4_fragment(self.fragment_seq, prepared, &mdat_payload)?;
        out.extend_from_slice(&frag);
        self.stats.bytes_written += out.len() as u64;
        self.stats.fragments_written += 1;
        Ok(Some(out.freeze()))
    }

    /// Push one [`MediaFrame`] into the engine, returning initialization/fragment bytes when ready.
    pub fn push_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Option<Bytes>> {
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if !self.config.expect_video || self.init_emitted {
                    return Ok(None);
                }
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(None);
                }
                let (entry, width, height, nalu_len_bytes) = encode_video_sample_entry(config)?;
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    nalu_len_bytes,
                    selected_layer: layer_id.clone(),
                });
                if self.ready_for_init()
                    && self.pending_samples() > 0
                    && matches!(
                        self.config.fragment_mode,
                        FragmentMode::LowLatency {
                            flush_on_video_frame: true,
                            ..
                        }
                    )
                    && !self.video_buf.samples.is_empty()
                {
                    return self.emit_pending();
                }
                Ok(None)
            }
            MediaFrame::AudioConfig { config, .. } => {
                if !self.config.expect_audio || self.init_emitted {
                    return Ok(None);
                }
                let (entry, timescale) = encode_audio_sample_entry(2, config)?;
                self.audio_cfg = Some(MuxAudioConfig { entry, timescale });
                if self.ready_for_init()
                    && self.pending_samples() > 0
                    && matches!(
                        self.config.fragment_mode,
                        FragmentMode::LowLatency {
                            flush_on_video_frame: true,
                            ..
                        }
                    )
                    && !self.video_buf.samples.is_empty()
                {
                    return self.emit_pending();
                }
                Ok(None)
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if !self.config.expect_video {
                    return Ok(None);
                }
                let (selected_layer, nalu_len_bytes) = {
                    let Some(cfg) = &self.video_cfg else {
                        return Ok(None);
                    };
                    (cfg.selected_layer.clone(), cfg.nalu_len_bytes)
                };
                if self.init_emitted && self.video_track_id.is_none() {
                    return Ok(None);
                }
                if selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                    return Ok(None);
                }

                let is_sync = frame_info.frame_type == FrameType::KeyFrame;
                let dts_ns = frame_info.timestamp.dts();
                let mut emitted = None;
                if is_sync
                    && self.ready_for_init()
                    && self.should_flush_before_video_keyframe(dts_ns)
                {
                    emitted = self.emit_pending()?;
                }

                let encoded = encode_video_sample_payload(payload, nalu_len_bytes)?;
                self.pending_bytes += encoded.len();
                self.video_buf.first_dts_ns.get_or_insert(dts_ns);
                self.video_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: frame_info.timestamp.pts(),
                    is_sync,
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
                    if should_flush && let Some(next_chunk) = self.emit_pending()? {
                        emitted = match emitted {
                            Some(prev) => {
                                let mut combined =
                                    BytesMut::with_capacity(prev.len() + next_chunk.len());
                                combined.extend_from_slice(&prev);
                                combined.extend_from_slice(&next_chunk);
                                Some(combined.freeze())
                            }
                            None => Some(next_chunk),
                        };
                    }
                }
                Ok(emitted)
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if !self.config.expect_audio || self.audio_cfg.is_none() {
                    return Ok(None);
                }
                if self.init_emitted && self.audio_track_id.is_none() {
                    return Ok(None);
                }
                let dts_ns = frame_info.timestamp_nano;
                let mut emitted = None;
                if self.ready_for_init() && self.should_flush_audio_only(dts_ns) {
                    emitted = self.emit_pending()?;
                }
                self.pending_bytes += payload.len();
                self.audio_buf.first_dts_ns.get_or_insert(dts_ns);
                self.audio_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: dts_ns,
                    is_sync: true,
                    payload: payload.clone(),
                });

                if self.ready_for_init()
                    && let FragmentMode::LowLatency {
                        max_fragment_duration_ns,
                        ..
                    } = self.config.fragment_mode
                    && self.buffer_span_ns(dts_ns) >= max_fragment_duration_ns
                    && let Some(next_chunk) = self.emit_pending()?
                {
                    emitted = match emitted {
                        Some(prev) => {
                            let mut combined =
                                BytesMut::with_capacity(prev.len() + next_chunk.len());
                            combined.extend_from_slice(&prev);
                            combined.extend_from_slice(&next_chunk);
                            Some(combined.freeze())
                        }
                        None => Some(next_chunk),
                    };
                }
                Ok(emitted)
            }
            MediaFrame::Metadata { .. } => Ok(None),
        }
    }

    /// Force flush any buffered samples (emitting `ftyp+moov` beforehand if not yet emitted).
    pub fn flush(&mut self) -> Mp4AdapterResult<Option<Bytes>> {
        self.emit_pending()
    }
}

/// Configuration for the Sans-I/O incremental [`Fmp4StreamDemuxEngine`].
#[derive(Debug, Clone)]
pub struct Fmp4StreamDemuxConfig {
    pub demux: Mp4DemuxConfig,
    pub max_box_size: usize,
    pub max_buffer_bytes: usize,
}

impl Default for Fmp4StreamDemuxConfig {
    fn default() -> Self {
        Self {
            demux: Mp4DemuxConfig::default(),
            max_box_size: DEFAULT_MAX_LIVE_BOX_BYTES,
            max_buffer_bytes: DEFAULT_MAX_LIVE_BUFFER_BYTES,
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
            on_box(box_type, raw_box);
        })
    }

    /// Feed an arbitrary byte slice into the demuxer, invoking
    /// `on_box(fourcc, raw_box_bytes, emitted_frames)` for each complete top-level ISO BMFF box
    /// encountered along with the exact slice of frames produced by handling that box.
    pub fn push_bytes_traced<F>(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
        mut on_box: F,
    ) -> Mp4AdapterResult<usize>
    where
        F: FnMut(FourCC, &[u8], &[MediaFrame]),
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
            self.handle_box(box_type, box_start, payload_start, payload, out)?;
            on_box(box_type, &raw_box, &out[box_frame_start..]);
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
            if self.pending_moof.is_some() || self.awaiting_mdat {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered ftyp/styp before fragment mdat".into(),
                ));
            }
            let parsed = FileTypeBox::decode_exact(payload)?;
            if self.ftyp_brand.is_none() {
                self.ftyp_brand = Some(parsed.major_brand.to_string());
            }
            return Ok(());
        }

        if box_type == FourCC::MOOV {
            if self.pending_moof.is_some() || self.awaiting_mdat {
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
            let moof = MovieFragmentBox::decode_exact(payload)?;
            let resolved = resolve_moof_samples(
                &moof,
                box_start,
                self.video.as_mut().map(|v| &mut v.frag),
                self.audio.as_mut().map(|a| &mut a.frag),
                &self.all_trex,
            )?;
            self.awaiting_mdat = true;
            if !resolved.is_empty() {
                self.pending_moof = Some(PendingMoof { samples: resolved });
            }
            return Ok(());
        }

        if box_type == FourCC::MDAT {
            if self.file_info.is_none() || !self.awaiting_mdat {
                return Err(Mp4AdapterError::InvalidFragment(
                    "encountered mdat before initialization moov / moof".into(),
                ));
            }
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
