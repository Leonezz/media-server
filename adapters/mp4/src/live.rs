mod demux;

use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use media_core::MediaFrame;
use mp4_formats::{
    boxes::{Av2SampleEntryKind, EventMessageBox},
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};

use crate::{
    errors::{Mp4AdapterError, Mp4AdapterResult},
    mux::{
        Boundary, DEFAULT_FRAGMENT_DURATION_NS, DEFAULT_MAX_FRAGMENT_BYTES,
        DEFAULT_MAX_FRAGMENT_DURATION_NS, FragmentMux, InitKind, Input, Mp4MuxStats, Track,
        TrackSelection,
    },
};

pub use demux::{Fmp4StreamDemuxConfig, Fmp4StreamDemuxEngine};

/// Controls how [`Fmp4StreamMuxEngine`] groups samples into `[moof][mdat]` fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FragmentMode {
    /// Emit a fragment starting at each video keyframe (or ~2s for audio-only streams).
    EveryKeyframe,
    /// Low-latency CMAF chunked mode: close the previous frame on each video DTS (when `flush_on_video_frame`)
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
    /// AV2-ISOBMFF §3.2.1. Prefer av02. Select au02 when high-level
    /// headers can change and a single initialization must cover the stream.
    pub av2_entry: Av2SampleEntryKind,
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
            av2_entry: Av2SampleEntryKind::Av02,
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
    /// Ingest time of the most recent track tail in this chunk. A frame
    /// that closed the preceding GOP cannot contribute to its latency.
    pub last_ingested_at: Option<Instant>,
}

/// Detailed push trace returned by [`Fmp4StreamMuxEngine::push_frame_traced`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fmp4MuxPushTrace {
    /// Whether `frame` was accepted into the muxer rather than ignored (e.g. disabled track,
    /// unselected simulcast layer, missing config, duplicate config, or metadata).
    pub accepted: bool,
    /// Accepted video configuration whose activation depends on the next
    /// sample. A transport trace must not attribute it to the init alone.
    pub video_config_requires_sample: bool,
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
        combine_emitted_chunks(self.all_chunks())
    }
}

/// Append chunks in wire order, sharing the original bytes for a single chunk.
pub fn combine_emitted_chunks<'a>(
    chunks: impl IntoIterator<Item = &'a Fmp4EmittedChunk>,
) -> Option<Bytes> {
    let mut chunks = chunks.into_iter();
    if matches!(chunks.size_hint().1, Some(0 | 1)) {
        return chunks.next().map(|chunk| chunk.bytes.clone());
    }
    let list: Vec<&Fmp4EmittedChunk> = chunks.collect();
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
    mux: FragmentMux,
    pending_emsgs: Vec<Bytes>,
    pending_emsg_bytes: usize,
}

impl Fmp4StreamMuxEngine {
    pub fn new(config: Fmp4StreamMuxConfig) -> Mp4AdapterResult<Self> {
        Self::with_kind(config, InitKind::Fmp4(config.av2_entry))
    }

    /// Apply CMAF profile checks before a track or sample enters the muxer.
    pub fn new_cmaf(config: Fmp4StreamMuxConfig) -> Mp4AdapterResult<Self> {
        Self::with_kind(
            config,
            InitKind::Segmented(crate::mux::SegmentProfile::Cmaf, config.av2_entry),
        )
    }

    fn with_kind(config: Fmp4StreamMuxConfig, kind: InitKind) -> Mp4AdapterResult<Self> {
        if !config.expect_video && !config.expect_audio {
            return Err(Mp4AdapterError::NoSupportedTracks);
        }
        Ok(Self {
            config,
            mux: FragmentMux::new(
                TrackSelection::Expected {
                    video: config.expect_video,
                    audio: config.expect_audio,
                    max_frames: config.max_pending_frames,
                    max_bytes: config.max_pending_bytes,
                },
                config.max_fragment_bytes,
                kind,
            ),
            pending_emsgs: Vec::new(),
            pending_emsg_bytes: 0,
        })
    }

    pub fn init_emitted(&self) -> bool {
        self.mux.initialized()
    }

    pub fn pending_samples(&self) -> usize {
        self.mux.pending_samples()
    }

    pub fn stats(&self) -> Mp4MuxStats {
        self.mux.stats
    }

    fn emit_pending_chunks(
        &mut self,
        boundary: Boundary<'_>,
        chunks: &mut Vec<Fmp4EmittedChunk>,
    ) -> Mp4AdapterResult<()> {
        if self.pending_samples() == 0 {
            return Ok(());
        }
        let prepared_init = (!self.init_emitted())
            .then(|| self.mux.prepare_init(boundary.raised_peak))
            .transpose()?;
        let fragments = self.mux.flush_with_init(prepared_init.as_ref(), boundary)?;
        if let Some(init) = prepared_init {
            chunks.push(Fmp4EmittedChunk {
                is_init: true,
                bytes: init.bytes,
                video_samples: 0,
                audio_samples: 0,
                last_ingested_at: None,
            });
            self.pending_emsg_bytes = 0;
            for emsg_bytes in self.pending_emsgs.drain(..) {
                chunks.push(Fmp4EmittedChunk {
                    is_init: false,
                    bytes: emsg_bytes,
                    video_samples: 0,
                    audio_samples: 0,
                    last_ingested_at: None,
                });
            }
        }
        for fragment in fragments {
            chunks.push(Fmp4EmittedChunk {
                is_init: false,
                bytes: fragment.bytes,
                video_samples: fragment.video_samples,
                audio_samples: fragment.audio_samples,
                last_ingested_at: fragment.last_ingested_at,
            });
        }
        Ok(())
    }

    fn low_latency_due(&self, dts_ns: u64) -> bool {
        match self.config.fragment_mode {
            FragmentMode::EveryKeyframe => false,
            FragmentMode::LowLatency {
                max_fragment_duration_ns,
                ..
            } => self.mux.span_ns(dts_ns) >= max_fragment_duration_ns,
        }
    }

    /// Push one [`MediaFrame`], reporting exactly which chunks precede and follow its acceptance.
    pub fn push_frame_traced(&mut self, frame: &MediaFrame) -> Mp4AdapterResult<Fmp4MuxPushTrace> {
        let mut trace = Fmp4MuxPushTrace::default();
        if let MediaFrame::Metadata {
            timestamp_nano,
            metadata,
        } = frame
            && let Some(ev) = metadata.timed_event.as_ref()
        {
            let emsg = EventMessageBox {
                full_header: FullBoxHeader::new(1, 0),
                scheme_id_uri: ev.scheme_id_uri.clone(),
                value: ev.value.clone(),
                timescale: 1_000,
                presentation_time: *timestamp_nano / 1_000_000,
                event_duration: ev.duration_ns.map_or(u32::MAX, |ns| {
                    (ns / 1_000_000).min(u64::from(u32::MAX)) as u32
                }),
                id: ev.id,
                message_data: ev.message_data.clone(),
            };
            if !self.init_emitted() {
                if self.pending_emsgs.len() >= self.config.max_pending_frames {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "pending emsg buffer exceeded max_pending_frames".into(),
                    ));
                }
                if ev.message_data.len()
                    > self
                        .config
                        .max_pending_bytes
                        .saturating_sub(self.pending_emsg_bytes)
                {
                    return Err(Mp4AdapterError::InvalidFragment(
                        "pending emsg buffer exceeded max_pending_bytes".into(),
                    ));
                }
            }
            let encoded = encode_box(FourCC::EMSG, &emsg)?;
            if self.init_emitted() {
                trace.accepted = true;
                trace.chunks_after_frame.push(Fmp4EmittedChunk {
                    is_init: false,
                    bytes: encoded,
                    video_samples: 0,
                    audio_samples: 0,
                    last_ingested_at: None,
                });
            } else {
                let next_bytes = self
                    .pending_emsg_bytes
                    .checked_add(encoded.len())
                    .filter(|&total| total <= self.config.max_pending_bytes)
                    .ok_or_else(|| {
                        Mp4AdapterError::InvalidFragment(
                            "pending emsg buffer exceeded max_pending_bytes".into(),
                        )
                    })?;
                trace.accepted = true;
                self.pending_emsg_bytes = next_bytes;
                self.pending_emsgs.push(encoded);
            }
            return Ok(trace);
        }
        let flush = match self.mux.select(frame)? {
            Input::Ignored => return Ok(trace),
            Input::Configured => {
                trace.video_config_requires_sample =
                    frame.is_video() && self.mux.av2_config_requires_sample();
                let latest = [self.mux.video.samples.last(), self.mux.audio.samples.last()]
                    .into_iter()
                    .flatten()
                    .map(|s| s.dts_ns)
                    .max();
                latest.is_some_and(|dts_ns| {
                    self.mux.pending_bytes >= self.config.max_fragment_bytes
                        || self.low_latency_due(dts_ns)
                })
            }
            Input::Sample(next) => {
                let (keyframe_min_ns, audio_target_ns) = match self.config.fragment_mode {
                    FragmentMode::EveryKeyframe => (Some(1), DEFAULT_FRAGMENT_DURATION_NS),
                    FragmentMode::LowLatency {
                        max_fragment_duration_ns,
                        ..
                    } => (None, max_fragment_duration_ns),
                };
                let video = matches!(next.track, Track::Video { .. });
                let close_video = video
                    && self.mux.ready()
                    && !self.mux.video.samples.is_empty()
                    && matches!(
                        self.config.fragment_mode,
                        FragmentMode::LowLatency {
                            flush_on_video_frame: true,
                            ..
                        }
                    );
                if close_video
                    || self.mux.should_split(
                        &next,
                        keyframe_min_ns,
                        audio_target_ns,
                        self.config.max_fragment_duration_ns,
                    )
                {
                    // A packet already at the next video DTS belongs to
                    // the next chunk. Keep its native audio duration.
                    let boundary = if close_video {
                        self.mux.video_cut(&next)
                    } else {
                        Boundary::before(&next)
                    };
                    self.emit_pending_chunks(boundary, &mut trace.chunks_before_frame)?;
                }
                let dts_ns = next.sample.dts_ns;
                self.mux.push(next);
                let fallback = !video
                    && !self.init_emitted()
                    && self.config.expect_video
                    && self.mux.video_cfg.is_none();
                fallback || self.low_latency_due(dts_ns)
            }
        };
        trace.accepted = true;
        if flush && self.mux.ready() {
            self.emit_pending_chunks(Boundary::default(), &mut trace.chunks_after_frame)?;
        }
        Ok(trace)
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
        if self.pending_samples() == 0 {
            return None;
        }
        if !self.mux.ready() {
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
        self.emit_pending_chunks(Boundary::default(), &mut chunks)?;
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
        if self.mux.waiting_for_av2() {
            return Err(Mp4AdapterError::InvalidFragment(
                "AV2 initialization has no video sample".into(),
            ));
        }
        let mut chunks = Vec::new();
        self.emit_pending_chunks(Boundary::default(), &mut chunks)?;
        Ok(chunks)
    }

    /// Force flush any buffered samples (emitting `ftyp+moov` beforehand if not yet emitted).
    pub fn flush(&mut self) -> Mp4AdapterResult<Option<Bytes>> {
        let chunks = self.flush_traced()?;
        Ok(combine_emitted_chunks(&chunks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use media_core::{StreamMetadata, TimedStreamEvent};

    fn event_frame(id: u32, payload_len: usize) -> MediaFrame {
        MediaFrame::Metadata {
            timestamp_nano: 1_000_000_000,
            metadata: Box::new(StreamMetadata {
                timed_event: Some(TimedStreamEvent {
                    scheme_id_uri: "urn:test:emsg".to_owned(),
                    value: "1".to_owned(),
                    id,
                    duration_ns: Some(1_000_000_000),
                    message_data: Bytes::from(vec![0xAB; payload_len]),
                }),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn pending_emsgs_enforce_count_and_byte_budgets_before_init() {
        let mut by_count = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            max_pending_frames: 2,
            max_pending_bytes: 4096,
            ..Default::default()
        })
        .unwrap();
        assert!(
            by_count
                .push_frame_traced(&event_frame(1, 8))
                .unwrap()
                .accepted
        );
        assert!(
            by_count
                .push_frame_traced(&event_frame(2, 8))
                .unwrap()
                .accepted
        );
        let err = by_count.push_frame_traced(&event_frame(3, 8)).unwrap_err();
        assert!(matches!(err, Mp4AdapterError::InvalidFragment(_)));
        assert_eq!(by_count.pending_emsgs.len(), 2);

        let mut by_bytes = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            max_pending_frames: 16,
            max_pending_bytes: 64,
            ..Default::default()
        })
        .unwrap();
        let err = by_bytes.push_frame_traced(&event_frame(1, 65)).unwrap_err();
        assert!(matches!(err, Mp4AdapterError::InvalidFragment(_)));
        assert_eq!(by_bytes.pending_emsgs.len(), 0);
        assert_eq!(by_bytes.pending_emsg_bytes, 0);

        // Even when raw message_data fits, encoded box overhead is counted against max_pending_bytes.
        let err = by_bytes.push_frame_traced(&event_frame(2, 50)).unwrap_err();
        assert!(matches!(err, Mp4AdapterError::InvalidFragment(_)));
        assert_eq!(by_bytes.pending_emsgs.len(), 0);
        assert_eq!(by_bytes.pending_emsg_bytes, 0);
    }
}
