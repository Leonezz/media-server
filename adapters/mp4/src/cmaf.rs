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
        BufferedSample, DEFAULT_VIDEO_STEP_TICKS, FragmentTrackBuffer, Mp4MuxStats, MuxAudioConfig,
        MuxVideoConfig, PreparedTraf, VIDEO_TIMESCALE, build_cmaf_init_segment,
        encode_fmp4_fragment, encode_styp_box, encode_video_sample_payload, prepare_track_fragment,
    },
    track::{encode_audio_sample_entry, encode_video_sample_entry, rfc6381_codec_string},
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
    last_audio_dts_ns: Option<u64>,
    last_sample_step_ns: u64,
    seg_independent: bool,
    seg_part_metas: Vec<CmafPartMeta>,
    seg_raw_chunks: Vec<Bytes>,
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
            last_audio_dts_ns: None,
            last_sample_step_ns: 33_333_333,
            seg_independent: false,
            seg_part_metas: Vec::new(),
            seg_raw_chunks: Vec::new(),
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

    fn flush_part(&mut self, end_dts_ns: u64, events: &mut Vec<CmafEvent>) -> Mp4AdapterResult<()> {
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
            return Ok(());
        }

        self.fragment_seq += 1;
        let raw_moof_mdat = encode_fmp4_fragment(self.fragment_seq, prepared, &mdat_payload)?;
        let mut standalone = BytesMut::with_capacity(self.styp_bytes.len() + raw_moof_mdat.len());
        standalone.extend_from_slice(&self.styp_bytes);
        standalone.extend_from_slice(&raw_moof_mdat);
        let part_bytes = standalone.freeze();

        let part_start = self.part_start_dts_ns.unwrap_or(end_dts_ns);
        let duration_ns = end_dts_ns.saturating_sub(part_start).max(1_000_000);
        let part_index = self.next_part_index;
        self.next_part_index += 1;
        self.part_start_dts_ns = Some(end_dts_ns);
        self.seg_duration_ns = self.seg_duration_ns.saturating_add(duration_ns);

        self.stats.bytes_written += raw_moof_mdat.len() as u64;
        self.stats.fragments_written += 1;

        self.seg_part_metas.push(CmafPartMeta {
            part_index,
            duration_ns,
            independent: part_independent,
            size_bytes: part_bytes.len(),
        });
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

    fn finalize_segment(
        &mut self,
        end_dts_ns: u64,
        events: &mut Vec<CmafEvent>,
    ) -> Mp4AdapterResult<()> {
        self.flush_part(end_dts_ns, events)?;
        if self.seg_raw_chunks.is_empty() {
            return Ok(());
        }

        let total_len: usize =
            self.styp_bytes.len() + self.seg_raw_chunks.iter().map(Bytes::len).sum::<usize>();
        let mut buf = BytesMut::with_capacity(total_len);
        buf.extend_from_slice(&self.styp_bytes);
        for chunk in self.seg_raw_chunks.drain(..) {
            buf.extend_from_slice(&chunk);
        }

        let msn = self.current_msn;
        let parts = std::mem::take(&mut self.seg_part_metas);
        let duration_ns = std::mem::take(&mut self.seg_duration_ns);
        let start_ns = self.cumulative_duration_ns;
        self.cumulative_duration_ns = self.cumulative_duration_ns.saturating_add(duration_ns);
        let independent = std::mem::take(&mut self.seg_independent);

        self.current_msn += 1;
        self.next_part_index = 0;
        self.seg_start_dts_ns = Some(end_dts_ns);
        self.part_start_dts_ns = Some(end_dts_ns);

        events.push(CmafEvent::Segment(CmafSegment {
            msn,
            start_ns,
            duration_ns,
            independent,
            parts,
            bytes: buf.freeze(),
        }));
        Ok(())
    }

    fn note_sample_timing(&mut self, dts_ns: u64, is_video: bool) {
        self.seg_start_dts_ns.get_or_insert(dts_ns);
        self.part_start_dts_ns.get_or_insert(dts_ns);
        if is_video {
            if let Some(prev) = self.last_video_dts_ns
                && dts_ns > prev
            {
                self.last_sample_step_ns = dts_ns - prev;
            }
            self.last_video_dts_ns = Some(dts_ns);
        } else {
            if let Some(prev) = self.last_audio_dts_ns
                && dts_ns > prev
                && self.last_video_dts_ns.is_none()
            {
                self.last_sample_step_ns = dts_ns - prev;
            }
            self.last_audio_dts_ns = Some(dts_ns);
        }
    }

    /// Push one [`MediaFrame`] into the CMAF segmenter, collecting zero or more [`CmafEvent`]s.
    pub fn push_frame(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Vec<CmafEvent>> {
        let mut events = Vec::new();
        match frame {
            MediaFrame::VideoConfig {
                config, layer_id, ..
            } => {
                if !self.config.expect_video || self.init_emitted {
                    return Ok(events);
                }
                if let Some(existing) = &self.video_cfg
                    && existing.selected_layer.as_deref() != layer_id.as_deref()
                {
                    return Ok(events);
                }
                let (entry, width, height, nalu_len_bytes) = encode_video_sample_entry(config)?;
                self.video_cfg = Some(MuxVideoConfig {
                    entry,
                    width,
                    height,
                    nalu_len_bytes,
                    selected_layer: layer_id.clone(),
                });
                let _ = self.ensure_init(&mut events)?;
            }
            MediaFrame::AudioConfig { config, .. } => {
                if !self.config.expect_audio || self.init_emitted {
                    return Ok(events);
                }
                let (entry, timescale) = encode_audio_sample_entry(2, config)?;
                self.audio_cfg = Some(MuxAudioConfig { entry, timescale });
                let _ = self.ensure_init(&mut events)?;
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if !self.config.expect_video {
                    return Ok(events);
                }
                let (selected_layer, nalu_len_bytes) = {
                    let Some(cfg) = &self.video_cfg else {
                        return Ok(events);
                    };
                    (cfg.selected_layer.clone(), cfg.nalu_len_bytes)
                };
                if self.init_emitted && self.video_track_id.is_none() {
                    return Ok(events);
                }
                if selected_layer.as_deref() != frame_info.layer_id.as_deref() {
                    return Ok(events);
                }

                let is_sync = frame_info.frame_type == FrameType::KeyFrame;
                let dts_ns = frame_info.timestamp.dts();

                if self.ready_for_init() {
                    if is_sync
                        && (!self.seg_raw_chunks.is_empty() || self.pending_samples() > 0)
                        && self.seg_elapsed_ns(dts_ns) >= self.config.min_segment_duration_ns
                    {
                        self.finalize_segment(dts_ns, &mut events)?;
                    } else if self.pending_samples() > 0
                        && self.part_buffer_span_ns(dts_ns) >= self.config.part_target_duration_ns
                    {
                        self.flush_part(dts_ns, &mut events)?;
                    }
                }

                self.note_sample_timing(dts_ns, true);
                let encoded = encode_video_sample_payload(payload, nalu_len_bytes)?;
                self.pending_bytes += encoded.len();
                self.video_buf.first_dts_ns.get_or_insert(dts_ns);
                self.video_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: frame_info.timestamp.pts(),
                    is_sync,
                    payload: encoded,
                });
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if !self.config.expect_audio || self.audio_cfg.is_none() {
                    return Ok(events);
                }
                if self.init_emitted && self.audio_track_id.is_none() {
                    return Ok(events);
                }

                let dts_ns = frame_info.timestamp_nano;
                let audio_only =
                    self.video_cfg.is_none() && (!self.config.expect_video || self.init_emitted);

                if self.ready_for_init() {
                    if audio_only
                        && (!self.seg_raw_chunks.is_empty() || self.pending_samples() > 0)
                        && self.seg_elapsed_ns(dts_ns) >= self.config.target_segment_duration_ns
                    {
                        self.finalize_segment(dts_ns, &mut events)?;
                    } else if self.pending_samples() > 0
                        && self.part_buffer_span_ns(dts_ns) >= self.config.part_target_duration_ns
                    {
                        self.flush_part(dts_ns, &mut events)?;
                    }
                }

                self.note_sample_timing(dts_ns, false);
                self.pending_bytes += payload.len();
                self.audio_buf.first_dts_ns.get_or_insert(dts_ns);
                self.audio_buf.samples.push(BufferedSample {
                    dts_ns,
                    pts_ns: dts_ns,
                    is_sync: true,
                    payload: payload.clone(),
                });
            }
            MediaFrame::Metadata { .. } => {}
        }
        Ok(events)
    }

    /// Flush any pending buffered samples and finalize the last active CMAF segment at EOS.
    pub fn finish(&mut self) -> Mp4AdapterResult<Vec<CmafEvent>> {
        let mut events = Vec::new();
        let last_seen = match (self.last_video_dts_ns, self.last_audio_dts_ns) {
            (Some(v), Some(a)) => v.max(a),
            (Some(v), None) => v,
            (None, Some(a)) => a,
            (None, None) => 0,
        };
        let end_dts_ns = last_seen.saturating_add(self.last_sample_step_ns.max(1_000_000));
        self.finalize_segment(end_dts_ns, &mut events)?;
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
