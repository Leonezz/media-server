//! Pure Sans-I/O HTTP-FLV / Enhanced FLV stream muxing engine (`FlvStreamMuxEngine`).
//!
//! Encapsulates FLV file header generation, mode-specific track filtering,
//! `onMetaData` pruning, sequence-header startup gating,
//! first-video-frame low-latency flush, and `chunk_size` byte coalescing with zero async
//! dependencies or internal clock syscalls.

use std::time::Instant;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use flv_adapter::FlvMuxOptions;
use flv_formats::header::FLVHeader;
use server_utils::{params::FlvMode, playback::AudioFallback};
use stream_center::gop::MediaFrame;
use stream_types::PlaybackOptions;
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteWriter, WireEncode};

use super::{
    errors::{HttpFlvSessionError, HttpFlvSessionResult},
    obs::HttpFlvSessionObs,
};

// Use the same codec conversions as the FLV adapter for the header, metadata,
// and every subsequent packet. The adapter writes only AVC as legacy video.
pub(super) fn mux_options(mode: FlvMode) -> FlvMuxOptions {
    match mode {
        FlvMode::Standard => FlvMuxOptions::STANDARD,
        FlvMode::Enhanced => FlvMuxOptions::enhanced(false),
        FlvMode::EnhancedModex => FlvMuxOptions::enhanced(true),
    }
}

/// A video-only header can mean either an explicit exclusion or a requested
/// companion that was still unknown when the standard FLV probe ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlvAudioPlan {
    Excluded,
    Announced,
    UnresolvedAtHeader,
}

impl FlvAudioPlan {
    pub(super) fn select(
        mode: FlvMode,
        wanted: bool,
        codec: Option<AudioCodecCommon>,
    ) -> HttpFlvSessionResult<Self> {
        if !wanted {
            return Ok(Self::Excluded);
        }
        if let Some(codec) = codec {
            Self::Announced.accepts(mode, codec)?;
        } else if mode == FlvMode::Standard {
            return Ok(Self::UnresolvedAtHeader);
        }
        Ok(Self::Announced)
    }

    pub fn announced(self) -> bool {
        self == Self::Announced
    }

    fn accepts(self, mode: FlvMode, codec: AudioCodecCommon) -> HttpFlvSessionResult<bool> {
        if self == Self::Excluded {
            return Ok(false);
        }
        if !mux_options(mode).supports_audio(codec) {
            return Err(
                if mode == FlvMode::Standard && mux_options(FlvMode::Enhanced).supports_audio(codec)
                {
                    HttpFlvSessionError::UnsupportedStandardAudio(codec)
                } else {
                    HttpFlvSessionError::NoCompatibleTracks
                },
            );
        }
        if self == Self::UnresolvedAtHeader {
            return Err(HttpFlvSessionError::LateAudioTrack(codec));
        }
        Ok(true)
    }
}

#[derive(Debug, Clone)]
pub struct FlvStreamMuxConfig {
    pub chunk_size: usize,
    /// Effective tracks after negotiation, including any mandatory video RID.
    pub playback: PlaybackOptions,
    pub known_audio: bool,
    pub mode: FlvMode,
}

impl Default for FlvStreamMuxConfig {
    fn default() -> Self {
        Self {
            chunk_size: 4096,
            playback: PlaybackOptions::default(),
            known_audio: false,
            mode: FlvMode::Enhanced,
        }
    }
}

#[derive(Debug)]
pub struct FlvStreamMuxEngine {
    config: FlvStreamMuxConfig,
    buf: BytesMut,
    flv_mux: flv_adapter::FlvOutput,
    audio: FlvAudioPlan,
    fallback: AudioFallback<VideoCodecCommon>,
    has_video_sequence_header: bool,
    audio_configured: bool,
    first_video_frame_flushed: bool,
    first_audio_frame_flushed: bool,
    pending_ingested_at: Option<Instant>,
}

impl FlvStreamMuxEngine {
    pub fn new(config: FlvStreamMuxConfig) -> HttpFlvSessionResult<Self> {
        let audio = if config.playback.tracks().audio() {
            FlvAudioPlan::Announced
        } else {
            FlvAudioPlan::Excluded
        };
        Self::for_selection(config, audio, false)
    }

    pub(super) fn for_selection(
        mut config: FlvStreamMuxConfig,
        audio: FlvAudioPlan,
        confirmed_pair: bool,
    ) -> HttpFlvSessionResult<Self> {
        config.chunk_size = config.chunk_size.max(1);
        let tracks = config.playback.tracks();

        let mut buf = BytesMut::with_capacity(config.chunk_size.saturating_mul(2).max(64));
        {
            let flv_file_header = FLVHeader::new(tracks.audio(), tracks.video());
            buf.reserve(9 + 4);
            let mut writer = ByteWriter::new(&mut buf);
            flv_file_header.encode(&mut writer)?;
            writer.write_u32_be(0);
        }

        Ok(Self {
            audio,
            fallback: AudioFallback::new(config.known_audio),
            config,
            buf,
            flv_mux: if confirmed_pair && tracks.video() && tracks.audio() {
                flv_adapter::FlvOutput::for_audio_video()
            } else {
                flv_adapter::FlvOutput::default()
            },
            has_video_sequence_header: !tracks.video(),
            audio_configured: !tracks.audio(),
            first_video_frame_flushed: false,
            first_audio_frame_flushed: false,
            pending_ingested_at: None,
        })
    }

    #[inline]
    pub fn config(&self) -> &FlvStreamMuxConfig {
        &self.config
    }

    #[inline]
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    pub(super) fn audio_deadline(&self) -> Option<Instant> {
        self.fallback.pending().map(|(until, _)| until)
    }

    /// Feed a single `MediaFrame` into the FLV muxer at `now`, returning a frozen HTTP body chunk
    /// once either the first coded frame of a track is written or `chunk_size` bytes have accumulated.
    pub fn push_frame(
        &mut self,
        mut frame: MediaFrame,
        obs: &mut HttpFlvSessionObs,
        now: Instant,
    ) -> HttpFlvSessionResult<Option<Bytes>> {
        // Recheck codecs here too. A publisher can replace a decoder after
        // the immutable FLV header was sent.
        let tracks = self.config.playback.tracks();
        let mux = mux_options(self.config.mode);
        // Inspect a requested late audio track before AudioFallback applies
        // the (possibly video-only) track selection from the immutable header.
        let audio = |codec| self.audio.accepts(self.config.mode, codec);
        match &mut frame {
            MediaFrame::AudioConfig { config, .. } if !audio(config.as_ref().into())? => {
                return Ok(None);
            }
            MediaFrame::Audio { frame_info, .. } if !audio(frame_info.codec_id)? => {
                return Ok(None);
            }
            MediaFrame::Metadata { metadata, .. } => {
                mux.prune_metadata(metadata, tracks.audio(), tracks.video());
            }
            _ => {}
        }
        if !self
            .fallback
            .accepts(
                &self.config.playback,
                &frame,
                mux.unsupported_video(&frame),
                now,
            )
            .map_err(|_| HttpFlvSessionError::NoCompatibleTracks)?
        {
            return Ok(None);
        }
        if !self.audio_configured
            && !self.has_video_sequence_header
            && !frame.is_metadata()
            && !frame.is_sequence_header()
        {
            return Ok(None);
        }

        let audio_config = matches!(frame, MediaFrame::AudioConfig { .. });
        let video_config = matches!(frame, MediaFrame::VideoConfig { .. });
        let dts_ns = frame.get_decode_timestamp_ns();
        let payload_bytes = frame.payload_bytes_len();
        let tags = self
            .flv_mux
            .push(frame, mux)
            .ctx(HttpFlvSessionError::FlvAdapterError, |error| {
                frame!("http.flv_mux", dts_ns, payload_bytes).with_reason(error.diagnostic())
            })?;
        self.audio_configured |= audio_config;
        self.has_video_sequence_header |= video_config;
        self.write_tags(tags, obs, now)
    }

    /// Arm one absolute FlvOutput::COMPANION_WAIT deadline while this is true.
    pub fn has_pending_media(&self) -> bool {
        self.flv_mux.has_pending_media()
    }

    /// Release the first track at its deadline, even on a silent stream.
    pub fn flush_media(
        &mut self,
        obs: &mut HttpFlvSessionObs,
        now: Instant,
    ) -> HttpFlvSessionResult<Option<Bytes>> {
        let tags = self
            .flv_mux
            .flush_media()
            .ctx(HttpFlvSessionError::FlvAdapterError, |error| {
                frame!("http.flv_start").with_reason(error.diagnostic())
            })?;
        self.write_tags(tags, obs, now)
    }

    fn write_tags(
        &mut self,
        tags: impl IntoIterator<Item = (MediaFrame, flv_formats::tag::FLVTag)>,
        obs: &mut HttpFlvSessionObs,
        now: Instant,
    ) -> HttpFlvSessionResult<Option<Bytes>> {
        let mut written = false;
        let mut force_initial_flush = false;
        for (frame, tag) in tags {
            written = true;
            self.write_flv_tag(tag)?;
            obs.on_tag_written(&frame, now, self.config.mode != FlvMode::Standard);
            if let Some(t0) = frame.ingested_at() {
                self.pending_ingested_at = Some(t0);
            }
            let is_coded_video = matches!(frame, MediaFrame::Video { .. });
            let is_coded_audio = matches!(frame, MediaFrame::Audio { .. });
            force_initial_flush |= (!self.first_video_frame_flushed && is_coded_video)
                || (!self.first_audio_frame_flushed && is_coded_audio);
            self.first_video_frame_flushed |= is_coded_video;
            self.first_audio_frame_flushed |= is_coded_audio;
        }
        if !written || (!force_initial_flush && self.buf.len() < self.config.chunk_size) {
            return Ok(None);
        }

        let chunk = self.flush_trailing(obs, now);
        self.buf.reserve(self.config.chunk_size);
        Ok(chunk)
    }

    /// A coalescing timer only flushes committed tags. At clean EOF a stream
    /// with no coded samples still owns any timed script and following headers.
    pub fn finish(
        &mut self,
        obs: &mut HttpFlvSessionObs,
        now: Instant,
    ) -> HttpFlvSessionResult<Option<Bytes>> {
        if self.audio_deadline().is_some() {
            return Err(HttpFlvSessionError::NoCompatibleTracks);
        }
        let tags = self
            .flv_mux
            .finish()
            .ctx(HttpFlvSessionError::FlvAdapterError, |error| {
                frame!("http.flv_finish").with_reason(error.diagnostic())
            })?;
        let chunk = self.write_tags(tags, obs, now)?;
        Ok(chunk.or_else(|| self.flush_trailing(obs, now)))
    }

    /// Capacity and timer flushes deliver already committed tags.
    pub fn flush_trailing(&mut self, obs: &HttpFlvSessionObs, now: Instant) -> Option<Bytes> {
        if self.buf.is_empty() {
            return None;
        }
        let chunk = self.buf.split().freeze();
        obs.on_chunk_flushed_at(now, chunk.len() as u64, self.pending_ingested_at.take());
        Some(chunk)
    }

    fn write_flv_tag(&mut self, tag: flv_formats::tag::FLVTag) -> HttpFlvSessionResult<()> {
        let mut writer = ByteWriter::new(&mut self.buf);
        let tag_start = writer.len();
        writer.transaction(|writer| {
            tag.encode(writer)
                .ctx(super::errors::HttpFlvSessionError::FlvError, |error| {
                    frame!(
                        "http.flv_tag",
                        tag_type = u8::from(tag.tag_header.tag_type),
                        timestamp_ms = tag.tag_header.timestamp,
                        buffered_bytes = tag_start
                    )
                    .with_reason(error.diagnostic())
                })?;
            let prev_tag_size = (writer.len() - tag_start) as u32;
            writer.write_u32_be(prev_tag_size);
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use codec_vp8::vpcc::VpCodecConfigurationRecord;
    use observability::ObservabilityHub;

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
    fn failed_tag_retains_its_adapter_reason_timestamp_and_pending_prefix() {
        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig::default()).unwrap();
        let mut obs = HttpFlvSessionObs::default();
        let now = Instant::now();
        engine
            .push_frame(make_vp8_config_frame(), &mut obs, now)
            .unwrap();
        engine
            .push_frame(make_vp8_video_frame(0, true), &mut obs, now)
            .unwrap();
        engine
            .push_frame(make_vp8_video_frame(33, false), &mut obs, now)
            .unwrap();
        let prefix = engine.buf.clone();
        let timestamp = i32::MAX as u64 + 1;
        let error = engine
            .push_frame(make_vp8_video_frame(timestamp, true), &mut obs, now)
            .unwrap_err();
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "flv.timestamp");
        assert!(matches!(
            yams_diagnostics::find_source::<flv_adapter::errors::FlvAdapterError>(&error),
            Some(flv_adapter::errors::FlvAdapterError::TimestampOutOfRange { dts_ns, .. })
                if *dts_ns == timestamp * 1_000_000
        ));
        assert!(yams_diagnostics::find_source::<std::num::TryFromIntError>(&error).is_some());
        assert_eq!(report.frames()[0].operation(), "http.flv_mux");
        assert!(
            report
                .to_string()
                .contains(&format!("dts_ns={}", timestamp * 1_000_000))
        );
        assert_eq!(engine.buf, prefix);
    }

    #[test]
    fn only_clean_eof_flushes_a_script_only_preamble() {
        use flv_formats::tag::FLVTag;
        use wire_codec::WireDecode;

        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig::default()).unwrap();
        let mut obs = HttpFlvSessionObs::default();
        let now = Instant::now();
        for ms in [100u64, 120] {
            let script = MediaFrame::Metadata {
                timestamp_nano: ms * 1_000_000,
                metadata: Box::default(),
            };
            assert!(engine.push_frame(script, &mut obs, now).unwrap().is_none());
        }
        let header = engine.flush_trailing(&obs, now).unwrap();
        assert_eq!(header.len(), FLVHeader::LEN + 4);
        let tags = engine.finish(&mut obs, now).unwrap().unwrap();
        let (first, rest) = FLVTag::decode_prefix(tags).unwrap();
        let (second, rest) = FLVTag::decode_prefix(&rest[4..]).unwrap();
        assert_eq!(first.tag_header.timestamp, 0);
        assert_eq!(second.tag_header.timestamp, 20);
        assert_eq!(rest.len(), 4);
        assert!(engine.finish(&mut obs, now).unwrap().is_none());
    }

    #[test]
    fn gates_early_frames_flushes_first_video_immediately_and_coalesces_subsequent_chunks() {
        let t0 = Instant::now();
        let mut obs = HttpFlvSessionObs::default();
        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig::default()).unwrap();

        // 9B FLV Header + 4B PreviousTagSize0 buffered initially
        assert_eq!(engine.pending_len(), 13);

        // Coded frame before any sequence header is gated
        assert!(
            engine
                .push_frame(make_vp8_video_frame(0, false), &mut obs, t0)
                .unwrap()
                .is_none()
        );
        assert_eq!(engine.pending_len(), 13);

        // VideoConfig is buffered (< 4096 bytes) until first coded video frame arrives
        assert!(
            engine
                .push_frame(make_vp8_config_frame(), &mut obs, t0)
                .unwrap()
                .is_none()
        );
        assert!(engine.pending_len() > 13);

        // The first frame after a zero bootstrap header can have an
        // arbitrary RTMP epoch and must still flush immediately.
        let epoch = u64::from(u32::MAX) - 1;
        let first_chunk = engine
            .push_frame(make_vp8_video_frame(epoch, true), &mut obs, t0)
            .unwrap()
            .expect("first coded video frame must flush immediately");
        assert_eq!(&first_chunk[..3], b"FLV");
        use flv_formats::tag::FLVTag;
        use wire_codec::WireDecode;
        let (config, rest) = FLVTag::decode_prefix(&first_chunk[13..]).unwrap();
        assert_eq!(config.tag_header.timestamp, 0);
        let (first, rest) = FLVTag::decode_prefix(&rest[4..]).unwrap();
        assert_eq!(first.tag_header.timestamp, 0);
        assert_eq!(rest.len(), 4);

        // The next frame crosses RTMP rollover without resetting the output.
        assert!(
            engine
                .push_frame(make_vp8_video_frame(epoch + 33, false), &mut obs, t0)
                .unwrap()
                .is_none()
        );
        assert!(engine.pending_len() > 0);
        let trailing = engine
            .flush_trailing(&obs, t0)
            .expect("trailing bytes flushed");
        let (second, rest) = FLVTag::decode_prefix(trailing).unwrap();
        assert_eq!(second.tag_header.timestamp, 33);
        assert_eq!(rest.len(), 4);
        assert_eq!(engine.pending_len(), 0);
    }

    #[test]
    fn standard_flv_filters_enhanced_video_and_rejects_unsupported_audio() {
        let t0 = Instant::now();
        let mut obs = HttpFlvSessionObs::default();
        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig {
            mode: FlvMode::Standard,
            ..Default::default()
        })
        .unwrap();
        assert!(
            engine
                .push_frame(make_vp8_config_frame(), &mut obs, t0)
                .unwrap()
                .is_none()
        );
        assert!(
            engine
                .push_frame(make_vp8_video_frame(0, true), &mut obs, t0)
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

        for frame in [opus_cfg, opus_pkt] {
            assert!(matches!(
                engine.push_frame(frame, &mut obs, t0),
                Err(HttpFlvSessionError::UnsupportedStandardAudio(
                    AudioCodecCommon::OPUS
                ))
            ));
        }
        // Still only the 13-byte FLV header (no Enhanced Audio Opus tags written!)
        assert_eq!(engine.pending_len(), 13);
    }

    fn observed_video() -> (FlvStreamMuxEngine, HttpFlvSessionObs) {
        mux_with_observer(&ObservabilityHub::with_defaults())
    }

    fn mux_with_observer(hub: &ObservabilityHub) -> (FlvStreamMuxEngine, HttpFlvSessionObs) {
        let obs = HttpFlvSessionObs::register(
            hub,
            "video",
            None,
            &stream_types::StreamIdentifier::new("live".into(), "test".into()).unwrap(),
            4096,
        );
        let engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig::default()).unwrap();
        (engine, obs)
    }

    #[test]
    fn inband_config_emits_no_tag_and_first_sample_flush_is_independent_of_observation() {
        let now = Instant::now();
        let mut mp3 = vec![0; 480];
        mp3[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x44]);
        let ac3 = include_bytes!("../../../../../codec/ac3/tests/surround.ac3");
        let eac3 = include_bytes!("../../../../../codec/ac3/tests/mono.eac3");
        for (codec, header, payload) in [
            (AudioCodecCommon::MP3, b"\x91.mp3", Bytes::from(mp3)),
            (AudioCodecCommon::AC3, b"\x91ac-3", Bytes::from_static(ac3)),
            (
                AudioCodecCommon::EAC3,
                b"\x91ec-3",
                Bytes::from_static(eac3),
            ),
        ] {
            let (mut engine, mut obs) = mux_with_observer(&ObservabilityHub::with_defaults());
            let (mut silent, mut noop) = mux_with_observer(&ObservabilityHub::noop());
            let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
            let format = config.audio_format().unwrap();
            // This configuration emits no tag and cannot pin the origin.
            let config = MediaFrame::audio_config(100_000_000, config).unwrap();
            assert!(
                engine
                    .push_frame(config.clone(), &mut obs, now)
                    .unwrap()
                    .is_none()
            );
            assert!(silent.push_frame(config, &mut noop, now).unwrap().is_none());
            assert_eq!(engine.pending_len(), 13);
            assert_eq!(obs.inspect_at(now).audio_tags, 0);
            let frame = MediaFrame::Audio {
                frame_info: codec_common::audio::AudioFrameInfo::new(
                    codec,
                    FrameType::CodedFrames,
                    format.sample_rate,
                    format.sample_format,
                    format.channels,
                    0,
                ),
                payload: payload.clone(),
            };
            let chunk = engine
                .push_frame(frame.clone(), &mut obs, now)
                .unwrap()
                .unwrap();
            assert_eq!(
                silent
                    .push_frame(frame.clone(), &mut noop, now)
                    .unwrap()
                    .unwrap(),
                chunk
            );
            assert_eq!(&chunk[24..29], header);
            assert_eq!(&chunk[29..chunk.len() - 4], payload.as_ref());
            let snapshot = obs.inspect_at(now);
            assert_eq!(snapshot.audio_tags, 1);
            assert!(!snapshot.audio_sh_sent);
            assert!(snapshot.enhanced_flv);
            assert_eq!(
                snapshot.audio_codec.as_deref(),
                Some(codec.get_codec_name())
            );

            let previous =
                MediaFrame::audio_config(0, AudioConfig::Opus(OpusConfig::default())).unwrap();
            obs.on_tag_written(&previous, now, true);
            assert!(obs.inspect_at(now).audio_sh_sent);
            obs.on_tag_written(&frame, now, true);
            assert!(!obs.inspect_at(now).audio_sh_sent);
        }
    }

    #[test]
    fn configuration_and_a_single_sample_do_not_establish_video_cadence() {
        let (mut engine, mut obs) = observed_video();
        let now = Instant::now();
        let mut next_config = make_vp8_config_frame();
        next_config.set_decode_timestamp_ms(40);
        let mut sequence_end = make_vp8_video_frame(80, false);
        if let MediaFrame::Video { frame_info, .. } = &mut sequence_end {
            frame_info.frame_type = FrameType::SequenceEnd;
        }
        for frame in [
            make_vp8_config_frame(),
            next_config,
            sequence_end,
            make_vp8_video_frame(120, true),
        ] {
            engine.push_frame(frame, &mut obs, now).unwrap();
            engine.flush_trailing(&obs, now);
            let snapshot =
                serde_json::to_value(obs.inspect_at(now + Duration::from_secs(2))).unwrap();
            assert!(snapshot.get("delivery_stall").is_none());
        }

        // A sample that failed muxing cannot be the second clock reading.
        let mut invalid = make_vp8_video_frame(160, false);
        if let MediaFrame::Video { frame_info, .. } = &mut invalid {
            frame_info.codec_id = VideoCodecCommon::VP9;
        }
        assert!(engine.push_frame(invalid, &mut obs, now).is_err());
        let rejected = obs.inspect_at(now);
        assert_eq!(rejected.video_tags, 4);
        assert!(rejected.delivery_stall.is_none());
    }

    #[test]
    fn sparse_flv_tolerates_normal_gaps_and_a_late_flush_cannot_clear_a_pause() {
        let (mut engine, mut obs) = observed_video();
        let t0 = Instant::now();
        engine
            .push_frame(make_vp8_config_frame(), &mut obs, t0)
            .unwrap();
        for i in 0..5 {
            let now = t0 + Duration::from_secs(i + 1);
            engine
                .push_frame(make_vp8_video_frame(i * 1_000, i == 0), &mut obs, now)
                .unwrap();
            if i < 4 {
                engine.flush_trailing(&obs, now);
            }
        }
        let before = obs
            .inspect_at(t0 + Duration::from_secs(6))
            .delivery_stall
            .unwrap();
        assert_eq!(before.stall_count, 0);
        let pause = t0 + Duration::from_secs(9);
        assert!(engine.flush_trailing(&obs, pause).is_some());
        engine
            .push_frame(make_vp8_config_frame(), &mut obs, pause)
            .unwrap();
        engine.flush_trailing(&obs, pause);
        let after = obs.inspect_at(pause).delivery_stall.unwrap();
        assert_eq!(after.current_freeze_ms, 4_000);
        assert_eq!(after.stall_count, 1);
    }

    #[test]
    fn flv_one_second_fragment_bursts_are_not_repeated_freezes() {
        let (mut engine, mut obs) = observed_video();
        let t0 = Instant::now();
        engine
            .push_frame(make_vp8_config_frame(), &mut obs, t0)
            .unwrap();
        for batch in 0..6 {
            let now = t0 + Duration::from_secs(batch + 1);
            for i in 0..25 {
                let frame = make_vp8_video_frame((batch * 25 + i) * 40, i == 0);
                engine.push_frame(frame, &mut obs, now).unwrap();
            }
            engine.flush_trailing(&obs, now + Duration::from_millis(50));
            let waiting = obs
                .inspect_at(now + Duration::from_millis(950))
                .delivery_stall
                .unwrap();
            assert_eq!(waiting.stall_count, 0);
        }
        let pause = t0 + Duration::from_secs(10);
        let frozen = obs.inspect_at(pause).delivery_stall.unwrap();
        // The last 25 samples already cover 960 ms of this gap.
        assert_eq!(frozen.current_freeze_ms, 3_040);
        engine
            .push_frame(make_vp8_video_frame(6_000, true), &mut obs, pause)
            .unwrap();
        let resumed = obs.inspect_at(pause).delivery_stall.unwrap();
        assert_eq!(resumed.current_freeze_ms, 0);
        assert_eq!(resumed.stall_count, 1);
    }

    #[test]
    fn timer_trailing_flush_and_audio_crossed_chunk_record_stall_and_latency() {
        let t0 = Instant::now();
        let hub = ObservabilityHub::with_defaults();
        let mut obs = HttpFlvSessionObs::register(
            &hub,
            "test-session",
            None,
            &stream_types::StreamIdentifier::new("live".into(), "test".into()).unwrap(),
            4096,
        );
        let mut engine = FlvStreamMuxEngine::new(FlvStreamMuxConfig::default()).unwrap();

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
            .push_frame(make_vp8_config_frame(), &mut obs, t0)
            .unwrap();
        engine.push_frame(opus_cfg, &mut obs, t0).unwrap();

        let mut first_video = make_vp8_video_frame(0, true);
        first_video.set_ingested_at(t0);
        assert!(
            engine
                .push_frame(first_video, &mut obs, t0 + Duration::from_millis(5))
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
                    .push_frame(vf, &mut obs, t + Duration::from_millis(2))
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
        assert!(engine.push_frame(vf, &mut obs, t_v).unwrap().is_none());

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
                .push_frame(big_audio, &mut obs, t_a + Duration::from_millis(3))
                .unwrap()
                .is_some()
        );

        let report = hub
            .get_node(Some("httpflv_session"), "test-session", false)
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
