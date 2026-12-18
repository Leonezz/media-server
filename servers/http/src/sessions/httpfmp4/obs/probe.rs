use std::{sync::atomic::Ordering, time::Instant};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::{ObservabilityHub, VideoProgress};
use stream_center::{
    events::{PublicationKey, SubscriptionId},
    gop::MediaFrame,
};
use stream_types::StreamIdentifier;

use crate::sessions::SessionGuard;

use super::models::{HttpFmp4SessionNode, SubscriptionInfo};

/// Per-session domain probe for HTTP-fMP4 pull sessions.
#[derive(Debug, Default)]
pub struct HttpFmp4SessionObs {
    guard: SessionGuard<HttpFmp4SessionNode>,
    progress: VideoProgress,
}

impl HttpFmp4SessionObs {
    pub(crate) fn register(
        hub: &ObservabilityHub,
        session_id: &str,
        shutdown: Option<&tokio_util::sync::CancellationToken>,
        stream: &StreamIdentifier,
    ) -> Self {
        Self {
            guard: SessionGuard::register(
                hub,
                session_id,
                shutdown,
                stream,
                "play",
                HttpFmp4SessionNode::new,
            ),
            progress: VideoProgress::default(),
        }
    }

    pub fn on_connected(
        &self,
        publication: &PublicationKey,
        subscribe_id: SubscriptionId,
        has_video: bool,
        has_audio: bool,
    ) {
        let Some(obs) = &self.guard.node else {
            return;
        };
        obs.subscribe_info.get_or_init(|| SubscriptionInfo {
            subscribe_id,
            publication_id: publication.id,
            has_video,
            has_audio,
        });
        obs.activate(
            "httpfmp4",
            "play",
            "httpfmp4.disconnected",
            Some(&obs.stream_id),
        );
        observability::obs_event!(
            obs.events(),
            Info,
            "httpfmp4",
            "httpfmp4.connected",
            node = (obs.key()).to_owned(),
            stream = (obs.stream_id).clone(),
            publication_id = (publication.id).to_string(),
            subscribe_id = (subscribe_id).to_string(),
        );
    }

    #[inline]
    pub fn on_frame_observed(&mut self, frame: &MediaFrame) {
        if self.guard.node.is_some() {
            self.on_frame_observed_at(frame, Instant::now());
        }
    }

    fn on_frame_observed_at(&mut self, frame: &MediaFrame, now: Instant) {
        if let Some(ref obs) = self.guard.node {
            match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    let c: VideoCodecCommon = config.as_ref().into();
                    obs.video_codec.set(c.get_codec_name().to_owned());
                }
                MediaFrame::Video { frame_info, .. } => {
                    if let Some(sample) = frame.coded_video_timing() {
                        obs.video_frames.inc();
                        // Accepted samples advance the mux even while it holds a GOP.
                        // A timer flushing an older fragment is not fresh progress.
                        self.progress.observe_at(
                            now,
                            sample.dts_ns,
                            sample.keyframe,
                            &obs.delivery_stall,
                        );
                    }
                    if obs.video_codec.load_arc().is_none() {
                        obs.video_codec
                            .set(frame_info.codec_id.get_codec_name().to_owned());
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    let c: AudioCodecCommon = config.as_ref().into();
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                }
                MediaFrame::Audio { frame_info, .. } => {
                    obs.audio_frames.inc();
                    if obs.audio_codec.load_arc().is_none() {
                        obs.audio_codec
                            .set(frame_info.codec_id.get_codec_name().to_owned());
                    }
                }
                MediaFrame::Metadata { .. } => {}
            }
        }
    }

    #[inline]
    pub fn on_chunk_flushed(
        &self,
        chunk_len: u64,
        init_emitted: bool,
        ingested_at: Option<Instant>,
        is_coded_video: bool,
    ) {
        if let Some(ref obs) = self.guard.node {
            let now = Instant::now();
            if init_emitted {
                obs.init_sent.store(true, Ordering::Relaxed);
            }
            obs.chunks_sent.inc();
            obs.tx_bytes.add_at(chunk_len, now);
            if let Some(t0) = ingested_at {
                obs.pipeline_latency
                    .record(now.saturating_duration_since(t0));
            }
            if is_coded_video {
                obs.video_emitted.store(true, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn on_channel_closed(&self) {
        if let Some(ref obs) = self.guard.node {
            obs.channel_closed_errors.inc();
        }
    }

    pub fn close(&mut self, reason: &str) {
        self.guard.close(reason);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_util::bytes::Bytes;

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};
    use observability::Introspectable;

    use super::*;

    fn probe() -> HttpFmp4SessionObs {
        let stream = StreamIdentifier::new("live".into(), "test".into()).unwrap();
        HttpFmp4SessionObs::register(&ObservabilityHub::with_defaults(), "session", None, &stream)
    }

    fn video(dts_ns: u64, key: bool) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(dts_ns),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x30, 0x01, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xb4, 0]),
            },
        }
    }

    fn config(timestamp_nano: u64) -> MediaFrame {
        MediaFrame::VideoConfig {
            timestamp_nano,
            config: Box::new(VideoConfig::from(Vp8VideoConfig {
                width: Some(320),
                height: Some(180),
                ..Default::default()
            })),
            layer_id: None,
        }
    }

    #[test]
    fn audio_and_initialization_do_not_report_healthy_video() {
        let mut obs = probe();
        let now = Instant::now();
        for stamp in [0, 40_000_000] {
            obs.on_frame_observed_at(&config(stamp), now);
            obs.on_frame_observed_at(
                &MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::AAC,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        stamp,
                    ),
                    payload: Bytes::from_static(&[0x21, 0x10]),
                },
                now,
            );
            obs.on_chunk_flushed(55, true, None, false);
        }
        let node = obs.guard.node.as_ref().unwrap().arc();
        let snapshot = serde_json::to_value(node.inspect(now)).unwrap();
        assert_eq!(snapshot["audio_frames"], 2);
        assert!(snapshot.get("delivery_stall").is_none());
        obs.on_frame_observed_at(&video(80_000_000, true), now);
        obs.on_chunk_flushed(55, true, None, true);
        assert!(node.inspect(now).delivery_stall.is_none());
    }

    #[test]
    fn sparse_video_requires_a_measured_interval_and_allows_normal_gaps() {
        let mut obs = probe();
        let t0 = Instant::now();
        obs.on_frame_observed_at(&video(0, true), t0);
        obs.on_chunk_flushed(55, true, None, true);
        let node = obs.guard.node.as_ref().unwrap().arc();
        assert!(
            node.inspect(t0 + Duration::from_secs(1))
                .delivery_stall
                .is_none()
        );
        for i in 1..=4 {
            obs.on_frame_observed_at(
                &video(i * 1_000_000_000, false),
                t0 + Duration::from_secs(i),
            );
            obs.on_chunk_flushed(55, true, None, true);
        }
        let at = |s| {
            node.inspect(t0 + Duration::from_secs(s))
                .delivery_stall
                .unwrap()
        };
        assert_eq!(at(5).stall_count, 0);
        assert_eq!(at(8).current_freeze_ms, 4_000);
    }

    fn keyframe_mux() -> Fmp4StreamMuxEngine {
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_audio: false,
            fragment_mode: FragmentMode::EveryKeyframe,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame(&config(0)).unwrap();
        mux
    }

    fn accept_video(
        mux: &mut Fmp4StreamMuxEngine,
        obs: &mut HttpFmp4SessionObs,
        frame: MediaFrame,
        now: Instant,
    ) {
        let trace = mux.push_frame_traced(&frame).unwrap();
        assert!(trace.accepted);
        obs.on_frame_observed_at(&frame, now);
        for chunk in trace.all_chunks() {
            obs.on_chunk_flushed(
                chunk.bytes.len() as u64,
                true,
                None,
                chunk.video_samples > 0,
            );
        }
    }

    #[test]
    fn one_second_fragment_bursts_do_not_mask_a_real_pause() {
        let mut mux = keyframe_mux();
        let mut obs = probe();
        let node = obs.guard.node.as_ref().unwrap().arc();
        let t0 = Instant::now();
        for batch in 0..6 {
            let now = t0 + Duration::from_secs(batch + 1);
            for i in 0..25 {
                let frame = video((batch * 25 + i) * 40_000_000, i == 0);
                accept_video(&mut mux, &mut obs, frame, now);
            }
            let waiting = node.inspect(now + Duration::from_millis(950));
            if batch == 0 {
                assert!(waiting.delivery_stall.is_none());
            } else {
                assert_eq!(waiting.delivery_stall.unwrap().stall_count, 0);
            }
        }
        let paused = t0 + Duration::from_secs(10);
        let freeze = node.inspect(paused).delivery_stall.unwrap();
        // 25 frames span 24 DTS intervals, already covering 960 ms.
        assert_eq!(freeze.current_freeze_ms, 3_040);
        assert_eq!(freeze.stall_count, 1);
        accept_video(&mut mux, &mut obs, video(6_000_000_000, true), paused);
        let resumed = node.inspect(paused).delivery_stall.unwrap();
        assert_eq!(resumed.current_freeze_ms, 0);
        assert_eq!(resumed.stall_count, 1);
    }

    #[test]
    fn two_second_gops_make_progress_but_a_real_video_pause_is_counted_once() {
        let mut mux = keyframe_mux();
        let mut obs = probe();
        let node = obs.guard.node.as_ref().unwrap().arc();
        let t0 = Instant::now();
        for i in 0..=120 {
            let dts_ns = i * 1_000_000_000 / 30;
            let now = t0 + Duration::from_nanos(dts_ns);
            let frame = video(dts_ns, i % 60 == 0);
            accept_video(&mut mux, &mut obs, frame, now);
            let snapshot = node.inspect(now);
            if i < 60 {
                assert!(snapshot.delivery_stall.is_none());
            } else {
                assert_eq!(snapshot.delivery_stall.unwrap().stall_count, 0);
            }
        }
        let paused = t0 + Duration::from_secs(5);
        let stall = node.inspect(paused).delivery_stall.unwrap();
        assert_eq!(stall.current_freeze_ms, 1_000);
        // Flushing buffered samples on a timeout is not fresh video progress.
        obs.on_chunk_flushed(55, true, None, true);
        assert_eq!(node.inspect(paused).delivery_stall.unwrap(), stall);
        obs.on_frame_observed_at(&video(5_000_000_000, false), paused);
        let recovered = node.inspect(paused).delivery_stall.unwrap();
        assert_eq!(recovered.stall_count, 1);
        assert_eq!(recovered.current_freeze_ms, 0);
        assert_eq!(recovered.total_stall_ms, 1_000);
    }
}
