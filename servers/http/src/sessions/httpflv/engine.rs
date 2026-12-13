//! Pure Sans-I/O HTTP-FLV / Enhanced FLV stream muxing engine (`FlvStreamMuxEngine`).
//!
//! Encapsulates FLV file header generation, mode-specific track filtering,
//! `onMetaData` pruning, sequence-header startup gating,
//! first-video-frame low-latency flush, and `chunk_size` byte coalescing with zero async
//! dependencies or internal clock syscalls.

use std::time::Instant;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use flv_formats::{
    header::FLVHeader,
    tag::{
        audio_tag_header::SoundFormat,
        enhanced::{
            ex_audio::ex_audio_header::AudioFourCC, ex_video::ex_video_header::VideoFourCC,
        },
    },
};
use server_utils::params::FlvMode;
use stream_center::gop::MediaFrame;
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireEncode};

use super::{errors::HttpFlvSessionResult, obs::HttpFlvSessionObs};

// Use the same codec conversions as the FLV adapter for the header, metadata,
// and every subsequent packet. The adapter writes only AVC as legacy video.
pub(super) fn supports_audio(mode: FlvMode, codec: AudioCodecCommon) -> bool {
    TryInto::<SoundFormat>::try_into(codec).is_ok()
        || (mode != FlvMode::Standard && TryInto::<AudioFourCC>::try_into(codec).is_ok())
}

pub(super) fn supports_video(mode: FlvMode, codec: VideoCodecCommon) -> bool {
    codec == VideoCodecCommon::AVC
        || (mode != FlvMode::Standard && TryInto::<VideoFourCC>::try_into(codec).is_ok())
}

#[derive(Debug, Clone, Copy)]
pub struct FlvStreamMuxConfig {
    pub chunk_size: usize,
    pub has_video: bool,
    pub has_audio: bool,
    pub mode: FlvMode,
}

impl Default for FlvStreamMuxConfig {
    fn default() -> Self {
        Self {
            chunk_size: 4096,
            has_video: true,
            has_audio: true,
            mode: FlvMode::Enhanced,
        }
    }
}

#[derive(Debug)]
pub struct FlvStreamMuxEngine {
    config: FlvStreamMuxConfig,
    buf: BytesMut,
    flv_mux: flv_adapter::FlvMuxState,
    has_video_sequence_header: bool,
    has_audio_sequence_header: bool,
    first_video_frame_flushed: bool,
    first_audio_frame_flushed: bool,
    pending_has_coded_video: bool,
    pending_ingested_at: Option<Instant>,
}

impl FlvStreamMuxEngine {
    pub fn new(mut config: FlvStreamMuxConfig) -> HttpFlvSessionResult<Self> {
        config.chunk_size = config.chunk_size.max(1);
        if !config.has_audio && !config.has_video {
            return Err(super::errors::HttpFlvSessionError::NoCompatibleTracks);
        }

        let mut buf = BytesMut::with_capacity(config.chunk_size.saturating_mul(2).max(64));
        {
            let flv_file_header = FLVHeader::new(config.has_audio, config.has_video);
            buf.reserve(9 + 4);
            let mut writer = ByteWriter::new(&mut buf);
            flv_file_header.encode(&mut writer)?;
            writer.write_u32_be(0);
        }

        Ok(Self {
            config,
            buf,
            flv_mux: flv_adapter::FlvMuxState::default(),
            has_video_sequence_header: !config.has_video,
            has_audio_sequence_header: !config.has_audio,
            first_video_frame_flushed: false,
            first_audio_frame_flushed: false,
            pending_has_coded_video: false,
            pending_ingested_at: None,
        })
    }

    #[inline]
    pub fn config(&self) -> FlvStreamMuxConfig {
        self.config
    }

    #[inline]
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    /// Feed a single `MediaFrame` into the FLV muxer at `now`, returning a frozen HTTP body chunk
    /// once either the first coded frame of a track is written or `chunk_size` bytes have accumulated.
    pub fn push_frame(
        &mut self,
        mut frame: MediaFrame,
        obs: &HttpFlvSessionObs,
        now: Instant,
    ) -> HttpFlvSessionResult<Option<Bytes>> {
        // Recheck codecs here too. A publisher can replace a decoder after
        // the immutable FLV header was sent.
        let audio = |codec| self.config.has_audio && supports_audio(self.config.mode, codec);
        let video = |codec| self.config.has_video && supports_video(self.config.mode, codec);
        match &mut frame {
            MediaFrame::VideoConfig { config, .. } if !video(config.as_ref().into()) => {
                return Ok(None);
            }
            MediaFrame::Video { frame_info, .. } if !video(frame_info.codec_id) => return Ok(None),
            MediaFrame::AudioConfig { config, .. } if !audio(config.as_ref().into()) => {
                return Ok(None);
            }
            MediaFrame::Audio { frame_info, .. } if !audio(frame_info.codec_id) => return Ok(None),
            MediaFrame::Metadata { metadata, .. } => {
                if !self.config.has_video || metadata.video_codec.is_some_and(|codec| !video(codec))
                {
                    metadata.video_codec = None;
                    metadata.width = None;
                    metadata.height = None;
                    metadata.frame_rate = None;
                    metadata.video_data_rate = None;
                }
                if !self.config.has_audio || metadata.audio_codec.is_some_and(|codec| !audio(codec))
                {
                    metadata.audio_codec = None;
                    metadata.audio_sample_rate = None;
                    metadata.audio_sample_size = None;
                    metadata.audio_channels = None;
                    metadata.audio_data_rate = None;
                }
            }
            _ => {}
        }

        if !self.has_audio_sequence_header {
            self.has_audio_sequence_header = frame.is_audio() && frame.is_sequence_header();
        }
        if !self.has_video_sequence_header {
            self.has_video_sequence_header = frame.is_video() && frame.is_sequence_header();
        }

        if !self.has_audio_sequence_header
            && !self.has_video_sequence_header
            && !frame.is_metadata()
        {
            return Ok(None);
        }

        obs.on_frame_observed(&frame);
        let (ingested_at, is_video_seq, is_audio_seq, is_video, is_audio, is_coded_video) =
            HttpFlvSessionObs::inspect_frame_meta(&frame);

        let is_coded_audio = matches!(frame, MediaFrame::Audio { .. });
        self.write_flv_tag(frame)?;
        obs.on_tag_written(is_video_seq, is_audio_seq, is_video, is_audio);
        self.pending_has_coded_video |= is_coded_video;
        if let Some(t0) = ingested_at {
            self.pending_ingested_at = Some(t0);
        }

        let force_initial_flush = (!self.first_video_frame_flushed && is_coded_video)
            || (!self.first_audio_frame_flushed && is_coded_audio);
        if !force_initial_flush && self.buf.len() < self.config.chunk_size {
            return Ok(None);
        }
        self.first_video_frame_flushed |= is_coded_video;
        self.first_audio_frame_flushed |= is_coded_audio;

        let chunk = self.buf.split().freeze();
        self.buf.reserve(self.config.chunk_size);
        let has_coded_video = std::mem::take(&mut self.pending_has_coded_video);
        let chunk_ingested_at = self.pending_ingested_at.take();
        obs.on_chunk_flushed_at(now, chunk.len() as u64, chunk_ingested_at, has_coded_video);
        Ok(Some(chunk))
    }

    /// Flush any trailing buffered FLV tag bytes when the upstream stream closes cleanly.
    pub fn flush_trailing(&mut self, obs: &HttpFlvSessionObs, now: Instant) -> Option<Bytes> {
        if self.buf.is_empty() {
            return None;
        }
        let chunk = self.buf.split().freeze();
        let has_coded_video = std::mem::take(&mut self.pending_has_coded_video);
        let chunk_ingested_at = self.pending_ingested_at.take();
        if has_coded_video || chunk_ingested_at.is_some() {
            obs.on_chunk_flushed_at(now, chunk.len() as u64, chunk_ingested_at, has_coded_video);
        } else {
            obs.on_trailing_bytes_flushed_at(now, chunk.len() as u64);
        }
        Some(chunk)
    }

    fn write_flv_tag(&mut self, frame: MediaFrame) -> HttpFlvSessionResult<()> {
        let tag = self
            .flv_mux
            .mux(&frame, self.config.mode == FlvMode::EnhancedModex)?;
        let mut writer = ByteWriter::new(&mut self.buf);
        let tag_start = writer.len();
        tag.encode(&mut writer)?;
        let prev_tag_size = (writer.len() - tag_start) as u32;
        writer.write_u32_be(prev_tag_size);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use codec_vp8::vpcc::VpCodecConfigurationRecord;

    use super::*;

    fn make_vp8_config_frame() -> MediaFrame {
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
                width: Some(320),
                height: Some(240),
                vpcc: VpCodecConfigurationRecord::vp8_default(),
            })),
            layer_id: None,
        }
    }

    fn make_vp8_video_frame(ts_ms: u64, is_key: bool) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[
                    0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
                ]),
            },
        }
    }

    #[test]
    fn gates_early_frames_flushes_first_video_immediately_and_coalesces_subsequent_chunks() {
        let t0 = Instant::now();
        let obs = HttpFlvSessionObs::noop();
        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig {
            chunk_size: 4096,
            has_video: true,
            has_audio: true,
            mode: FlvMode::Enhanced,
        })
        .unwrap();

        // 9B FLV Header + 4B PreviousTagSize0 buffered initially
        assert_eq!(engine.pending_len(), 13);

        // Coded frame before any sequence header is gated
        assert!(
            engine
                .push_frame(make_vp8_video_frame(0, false), &obs, t0)
                .unwrap()
                .is_none()
        );
        assert_eq!(engine.pending_len(), 13);

        // VideoConfig is buffered (< 4096 bytes) until first coded video frame arrives
        assert!(
            engine
                .push_frame(make_vp8_config_frame(), &obs, t0)
                .unwrap()
                .is_none()
        );
        assert!(engine.pending_len() > 13);

        // First coded video frame forces immediate TTFF flush even when < 4096 bytes!
        let first_chunk = engine
            .push_frame(make_vp8_video_frame(33, true), &obs, t0)
            .unwrap()
            .expect("first coded video frame must flush immediately");
        assert_eq!(&first_chunk[..3], b"FLV");

        // Second small video frame stays buffered until chunk_size or trailing flush
        assert!(
            engine
                .push_frame(make_vp8_video_frame(66, false), &obs, t0)
                .unwrap()
                .is_none()
        );
        assert!(engine.pending_len() > 0);
        let trailing = engine
            .flush_trailing(&obs, t0)
            .expect("trailing bytes flushed");
        assert!(!trailing.is_empty());
        assert_eq!(engine.pending_len(), 0);
    }

    #[test]
    fn standard_flv_drops_enhanced_video_and_audio_after_decoder_changes() {
        let t0 = Instant::now();
        let obs = HttpFlvSessionObs::noop();
        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig {
            chunk_size: 4096,
            has_video: true,
            has_audio: true,
            mode: FlvMode::Standard,
        })
        .unwrap();
        assert!(
            engine
                .push_frame(make_vp8_config_frame(), &obs, t0)
                .unwrap()
                .is_none()
        );
        assert!(
            engine
                .push_frame(make_vp8_video_frame(0, true), &obs, t0)
                .unwrap()
                .is_none()
        );

        let opus_cfg = MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        };
        let opus_pkt = MediaFrame::Audio {
            frame_info: codec_common::audio::AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(&[0xF8, 0x01, 0x02]),
        };

        assert!(engine.push_frame(opus_cfg, &obs, t0).unwrap().is_none());
        assert!(engine.push_frame(opus_pkt, &obs, t0).unwrap().is_none());
        // Still only the 13-byte FLV header (no Enhanced Audio Opus tags written!)
        assert_eq!(engine.pending_len(), 13);
    }

    #[test]
    fn timer_trailing_flush_and_audio_crossed_chunk_record_stall_and_latency() {
        use std::time::Duration;

        use observability::ObservabilityHub;

        let t0 = Instant::now();
        let hub = ObservabilityHub::with_defaults();
        let obs = HttpFlvSessionObs::register(&hub, "live/test".to_owned(), 4096);
        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig {
            chunk_size: 4096,
            has_video: true,
            has_audio: true,
            mode: FlvMode::Enhanced,
        })
        .unwrap();

        let opus_cfg = MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        };
        engine
            .push_frame(make_vp8_config_frame(), &obs, t0)
            .unwrap();
        engine.push_frame(opus_cfg, &obs, t0).unwrap();

        let mut first_video = make_vp8_video_frame(0, true);
        first_video.set_ingested_at(t0);
        assert!(
            engine
                .push_frame(first_video, &obs, t0 + Duration::from_millis(5))
                .unwrap()
                .is_some()
        );

        // Simulate low-bitrate video frames (<4096B) flushed by the 50ms timer via flush_trailing.
        let mut t = t0;
        for i in 1..=8 {
            t = t0 + Duration::from_millis(i * 50);
            let mut vf = make_vp8_video_frame(i * 50, false);
            vf.set_ingested_at(t);
            assert!(
                engine
                    .push_frame(vf, &obs, t + Duration::from_millis(2))
                    .unwrap()
                    .is_none()
            );
            let flushed = engine
                .flush_trailing(&obs, t + Duration::from_millis(12))
                .expect("timer flush should emit buffered video tag");
            assert!(!flushed.is_empty());
        }

        // Now buffer a coded video frame followed by a large audio frame that crosses chunk_size.
        let t_v = t + Duration::from_millis(50);
        let mut vf = make_vp8_video_frame(450, false);
        vf.set_ingested_at(t_v);
        assert!(engine.push_frame(vf, &obs, t_v).unwrap().is_none());

        let mut big_audio = MediaFrame::Audio {
            frame_info: codec_common::audio::AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                470_000_000,
            ),
            payload: Bytes::from(vec![0xF8; 4100]),
        };
        let t_a = t_v + Duration::from_millis(20);
        big_audio.set_ingested_at(t_a);
        assert!(
            engine
                .push_frame(big_audio, &obs, t_a + Duration::from_millis(3))
                .unwrap()
                .is_some()
        );

        let report = hub
            .get_node(Some("httpflv_session"), obs.session_id(), false)
            .expect("httpflv session registered");
        let stall = &report.snapshot["delivery_stall"];
        assert_eq!(stall["current_freeze_ms"], 0);
        assert_eq!(stall["stall_count"], 0);
        assert!(
            report.snapshot["pipeline_latency"]["count"]
                .as_u64()
                .unwrap()
                >= 10
        );
    }
}
