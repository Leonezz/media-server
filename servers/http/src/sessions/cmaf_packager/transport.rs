//! RFC 8216 §§3 and 3.2. A single muxer owns the program, transport
//! continuity counters and timestamp origin across every segment boundary.

use std::sync::Arc;

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::VideoConfig,
};
use media_core::MediaFrame;
use mp4_adapter::cmaf::CmafSegmenterConfig;
use mpegts_adapter::{MpegTsAdapterError, MpegTsMuxer};
use tokio_util::bytes::{Bytes, BytesMut};
use yams_diagnostics::{ContextError, Diagnostic, frame};

use super::{
    handle::TerminalReason,
    window::{MAX_WINDOW_BYTES, WindowLimit},
};

#[derive(Clone)]
pub(super) struct TransportSegment {
    pub msn: u64,
    pub start_ns: u64,
    pub duration_ns: u64,
    pub independent: bool,
    pub discontinuity: bool,
    pub has_video: bool,
    pub bytes: Bytes,
}

#[derive(Default)]
struct TrackClock {
    dts: Option<u64>,
    step: Option<u64>,
}

impl TrackClock {
    fn observe(&mut self, dts: u64, duration: Option<u64>) -> Result<u64, TerminalReason> {
        let delta = match self.dts {
            Some(prev) => Some(dts.checked_sub(prev).ok_or_else(timestamp_error)?),
            None => None,
        };
        self.dts = Some(dts);
        self.step = duration.or(delta.filter(|n| *n > 0)).or(self.step);
        dts.checked_add(self.step.unwrap_or(0))
            .ok_or_else(timestamp_error)
    }
}

fn timestamp_error() -> TerminalReason {
    mux_error(MpegTsAdapterError::TimestampOutOfRange)
}

fn mux_error(error: MpegTsAdapterError) -> TerminalReason {
    match error {
        MpegTsAdapterError::UnsupportedVideoCodec(_)
        | MpegTsAdapterError::UnsupportedAudioCodec(_) => TerminalReason::NoCompatibleTracks,
        other => {
            let cause = other.diagnostic();
            TerminalReason::Worker(Arc::new(ContextError::with_frame(
                other,
                frame!("hls.mpegts.package").with_reason(cause),
            )))
        }
    }
}

#[derive(Default)]
struct OpenSegment {
    start_ns: u64,
    end_ns: u64,
    first_video_is_key: Option<bool>,
    contains_mp3: bool,
    discontinuity: bool,
    bytes: BytesMut,
}

pub(super) struct TransportSegmenter {
    mux: MpegTsMuxer,
    config: CmafSegmenterConfig,
    msn: u64,
    active: OpenSegment,
    video: TrackClock,
    audio: TrackClock,
    video_config: Option<Box<VideoConfig>>,
    audio_config: Option<Box<AudioConfig>>,
}

impl TransportSegmenter {
    pub(super) fn new(config: CmafSegmenterConfig) -> Result<Self, TerminalReason> {
        Ok(Self {
            mux: MpegTsMuxer::new(Default::default()).map_err(mux_error)?,
            config,
            msn: 0,
            active: OpenSegment::default(),
            video: TrackClock::default(),
            audio: TrackClock::default(),
            video_config: None,
            audio_config: None,
        })
    }

    pub(super) fn push_frame(
        &mut self,
        frame: &MediaFrame,
    ) -> Result<Option<TransportSegment>, TerminalReason> {
        if (frame.is_audio() && !self.config.expect_audio)
            || (frame.is_video() && !self.config.expect_video)
            || frame.is_metadata()
        {
            return Ok(None);
        }
        let limit = match self.config.max_segment_bytes {
            0 => MAX_WINDOW_BYTES,
            n => n.min(MAX_WINDOW_BYTES),
        };
        if frame.payload_bytes_len() > limit {
            return Err(TerminalReason::WindowLimit(WindowLimit::SegmentBytes));
        }

        // Do not include configuration timestamps in the media span. A
        // changed decoder configuration starts a new discontinuity period.
        if frame.is_sequence_header() {
            let changed = match frame {
                MediaFrame::AudioConfig { config, .. } => {
                    let changed = self
                        .audio_config
                        .as_ref()
                        .is_some_and(|prev| !prev.same_stream_config(config));
                    self.audio_config = Some(config.clone());
                    changed
                }
                MediaFrame::VideoConfig { config, .. } => {
                    let changed = self
                        .video_config
                        .as_ref()
                        .is_some_and(|prev| !prev.same_decoder_config(config));
                    self.video_config = Some(config.clone());
                    changed
                }
                _ => false,
            };
            let closed = if changed {
                let closed = self.finish()?;
                self.active.discontinuity = true;
                self.audio = TrackClock::default();
                self.video = TrackClock::default();
                closed
            } else {
                None
            };
            self.mux
                .push_frame(frame, &mut self.active.bytes)
                .map_err(mux_error)?;
            return Ok(closed);
        }

        let dts = frame.get_decode_timestamp_ns();
        let elapsed = dts.saturating_sub(self.active.start_ns);
        let key = frame.is_video_key_frame();
        let target = if self.config.expect_video {
            key && elapsed >= self.config.min_segment_duration_ns
        } else {
            elapsed >= self.config.target_segment_duration_ns
        };
        let ceiling = self.config.max_segment_duration_ns;
        let cut = target
            || elapsed >= ceiling
            || self
                .active
                .bytes
                .len()
                .saturating_add(frame.payload_bytes_len())
                > limit;
        let closed = if cut && !self.active.bytes.is_empty() && elapsed > 0 {
            let gap = elapsed > ceiling && dts.saturating_sub(self.active.end_ns) > ceiling;
            let end = if gap { self.active.end_ns } else { dts };
            let segment = self.seal(end)?;
            self.active.discontinuity = gap;
            if gap {
                self.audio = TrackClock::default();
                self.video = TrackClock::default();
            }
            Some(segment)
        } else {
            None
        };
        if self.active.bytes.is_empty() {
            self.active.start_ns = dts;
            self.mux.mark_segment_boundary();
        }
        let end = match frame {
            MediaFrame::Video { .. } => {
                self.active.first_video_is_key.get_or_insert(key);
                self.video.observe(dts, None)?
            }
            MediaFrame::Audio { frame_info, .. } => {
                self.active.contains_mp3 |= frame_info.codec_id == AudioCodecCommon::MP3;
                let duration = frame_info.duration_nano.map(|n| n.get()).or_else(|| {
                    let samples = u64::from(self.audio_config.as_ref()?.fixed_frame_samples()?);
                    let rate = u64::from(frame_info.format.sample_rate.as_hz());
                    (samples * 1_000_000_000 + rate / 2).checked_div(rate)
                });
                self.audio.observe(dts, duration)?
            }
            _ => unreachable!("metadata and configuration handled above"),
        };
        self.active.end_ns = self.active.end_ns.max(end);
        self.mux
            .push_frame(frame, &mut self.active.bytes)
            .map_err(mux_error)?;
        if self.active.bytes.len() > limit {
            return Err(TerminalReason::WindowLimit(WindowLimit::SegmentBytes));
        }
        Ok(closed)
    }

    fn seal(&mut self, end_ns: u64) -> Result<TransportSegment, TerminalReason> {
        let active = std::mem::take(&mut self.active);
        let msn = self.msn;
        self.msn = msn.checked_add(1).ok_or_else(timestamp_error)?;
        let duration_ns = end_ns
            .checked_sub(active.start_ns)
            .filter(|n| *n > 0)
            .ok_or_else(timestamp_error)?;
        Ok(TransportSegment {
            msn,
            start_ns: active.start_ns,
            duration_ns,
            // An MP3 bit reservoir may refer to data in the previous segment.
            independent: !active.contains_mp3
                && active
                    .first_video_is_key
                    .unwrap_or(!self.config.expect_video),
            discontinuity: active.discontinuity,
            has_video: self.config.expect_video,
            bytes: active.bytes.freeze(),
        })
    }

    pub(super) fn finish(&mut self) -> Result<Option<TransportSegment>, TerminalReason> {
        if self.active.bytes.is_empty() {
            return Ok(None);
        }
        self.seal(self.active.end_ns).map(Some)
    }
}
