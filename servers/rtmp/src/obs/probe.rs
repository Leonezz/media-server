use std::{
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    sync::atomic::Ordering,
    time::Instant,
};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::{NodeGuard, ObservabilityHub, VideoProgress};
use stream_center::gop::{CodedVideoTiming, MediaFrame};
use stream_types::SubscriptionId;
use uuid::Uuid;

use crate::engine::{RtmpEngineStats, session_engine::RtmpConnectInfo};

use super::{
    models::{RtmpChunkSnapshot, RtmpConnectSnapshot, RtmpHandshakeSnapshot, RtmpModeRole},
    node::RtmpSessionNode,
};

#[derive(Debug)]
struct Egress {
    end: u64,
    ingested_at: Option<Instant>,
    video: Option<CodedVideoTiming>,
    audio: bool,
}

/// Per-session domain probe for RTMP sessions.
#[derive(Debug)]
pub struct RtmpSessionObs {
    session_id: String,
    guard: Option<NodeGuard<RtmpSessionNode>>,
    handshake_started_at: Option<Instant>,
    prev_read_bytes: u64,
    prev_wrote_bytes: u64,
    pending: VecDeque<Egress>,
    progress: VideoProgress,
}

impl RtmpSessionObs {
    pub fn noop() -> Self {
        Self {
            session_id: Uuid::now_v7().to_string(),
            guard: None,
            handshake_started_at: None,
            prev_read_bytes: 0,
            prev_wrote_bytes: 0,
            pending: VecDeque::new(),
            progress: VideoProgress::default(),
        }
    }

    pub fn register(
        hub: &ObservabilityHub,
        peer_addr: Option<SocketAddr>,
        out_chunk_size: u32,
    ) -> Self {
        let session_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        if let Some(addr) = peer_addr {
            labels.insert("peer".to_owned(), addr.to_string());
        }
        let guard = hub.register(
            &session_id,
            labels,
            RtmpSessionNode::new(peer_addr.map(|p| p.to_string()), out_chunk_size),
        );
        Self {
            session_id,
            guard: Some(guard),
            handshake_started_at: None,
            prev_read_bytes: 0,
            prev_wrote_bytes: 0,
            pending: VecDeque::new(),
            progress: VideoProgress::default(),
        }
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn on_session_start(&mut self) {
        if let Some(guard) = &self.guard {
            guard.activate("rtmp", "session", "rtmp.closed", None);
        }
        self.handshake_started_at = Some(Instant::now());
    }

    pub fn on_handshake_done(&self) {
        let hs_ms = self
            .handshake_started_at
            .map(|t0| t0.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        if let Some(ref obs) = self.guard {
            obs.handshake.set(RtmpHandshakeSnapshot {
                completed: true,
                handshake_ms: Some(hs_ms),
            });
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "rtmp",
            "rtmp.handshake_done",
            node = (self.session_id).to_string(),
            handshake_ms = hs_ms,
        );
    }

    pub fn sync_engine(&mut self, stats: &RtmpEngineStats) {
        let cur_rx = stats.total_rx_bytes;
        let cur_tx = stats.total_tx_bytes;
        let rx_delta = cur_rx.saturating_sub(self.prev_read_bytes);
        let tx_delta = cur_tx.saturating_sub(self.prev_wrote_bytes);
        self.prev_read_bytes = cur_rx;
        self.prev_wrote_bytes = cur_tx;

        if let Some(ref obs) = self.guard {
            if rx_delta > 0 {
                obs.io_rx.add(rx_delta);
            }
            if tx_delta > 0 {
                obs.io_tx.add(tx_delta);
            }
            while let Some(frame) = self.pending.pop_front_if(|f| f.end <= cur_tx) {
                let now = Instant::now();
                if let Some(t0) = frame.ingested_at {
                    obs.pipeline_latency
                        .record(now.saturating_duration_since(t0));
                }
                if let Some(video) = frame.video {
                    obs.video_frames.add_at(1, now);
                    self.progress.observe_at(
                        now,
                        video.dts_ns,
                        video.keyframe,
                        &obs.delivery_stall,
                    );
                } else if frame.audio {
                    obs.audio_frames.add_at(1, now);
                }
            }
            obs.chunk.set(RtmpChunkSnapshot {
                in_chunk_size: stats.in_chunk_size,
                out_chunk_size: stats.out_chunk_size,
                window_ack_size: stats.window_ack_size,
                peer_bandwidth: stats.peer_bandwidth,
            });
        }
    }

    pub fn on_connected(&self, info: &RtmpConnectInfo) {
        if let Some(ref obs) = self.guard {
            obs.connect.set(RtmpConnectSnapshot {
                app: info.app.clone(),
                object_encoding: format!("{:?}", info.object_encoding),
                four_cc_list: info.four_cc_list.clone(),
            });
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "rtmp",
            "rtmp.connected",
            node = (self.session_id).to_string(),
            app = (info.app).to_string(),
        );
    }

    pub fn on_publish_started(&self, stream_key: &str) {
        if let Some(ref obs) = self.guard {
            obs.mode_role.set(RtmpModeRole::Publish {
                stream_id: stream_key.to_owned(),
            });
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "rtmp",
            "rtmp.publish_started",
            node = (self.session_id).to_string(),
            stream = (stream_key).to_string(),
        );
    }

    pub fn on_play_started(&self, stream_key: &str, subscribe_id: SubscriptionId) {
        if let Some(ref obs) = self.guard {
            obs.mode_role.set(RtmpModeRole::Play {
                stream_id: stream_key.to_owned(),
                subscribe_id: subscribe_id.to_string(),
            });
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "rtmp",
            "rtmp.play_started",
            node = (self.session_id).to_string(),
            stream = (stream_key).to_string(),
            subscribe_id = (subscribe_id).to_string(),
        );
    }

    pub fn on_stream_deleted(&self) {
        if let Some(ref obs) = self.guard {
            obs.mode_role.set(RtmpModeRole::Idle);
        }
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "rtmp",
            "rtmp.stream_deleted",
            node = (self.session_id).to_string(),
        );
    }

    #[inline]
    fn record_frame_codecs(obs: &RtmpSessionNode, frame: &MediaFrame, enhanced_audio: bool) {
        match frame {
            MediaFrame::VideoConfig { config, .. } => {
                let c: VideoCodecCommon = config.as_ref().into();
                obs.video_codec.set(c.get_codec_name().to_owned());
                if c != VideoCodecCommon::AVC {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Video { frame_info, .. } => {
                let c = frame_info.codec_id;
                if obs.video_codec.get_cloned().is_none() {
                    obs.video_codec.set(c.get_codec_name().to_owned());
                }
                if c != VideoCodecCommon::AVC {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                let c: AudioCodecCommon = config.as_ref().into();
                obs.audio_codec.set(c.get_codec_name().to_owned());
                if matches!(
                    c,
                    AudioCodecCommon::OPUS | AudioCodecCommon::AC3 | AudioCodecCommon::EAC3
                ) || (enhanced_audio && c == AudioCodecCommon::MP3)
                {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Audio { frame_info, .. } => {
                let c = frame_info.codec_id;
                if obs.audio_codec.load_arc().as_deref().map(String::as_str)
                    != Some(c.get_codec_name())
                {
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                }
                if matches!(
                    c,
                    AudioCodecCommon::OPUS | AudioCodecCommon::AC3 | AudioCodecCommon::EAC3
                ) || (enhanced_audio && c == AudioCodecCommon::MP3)
                {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Metadata { .. } => {}
        }
    }

    #[inline]
    pub fn on_ingress_frame(&self, frame: &MediaFrame, enhanced_audio: bool) {
        if let Some(ref obs) = self.guard {
            Self::record_frame_codecs(obs, frame, enhanced_audio);
            match frame {
                MediaFrame::VideoConfig { .. } => obs.video_sh_rx.inc(),
                MediaFrame::AudioConfig { config, .. } => {
                    // In-band configurations have no separate RTMP message.
                    if matches!(
                        AudioCodecCommon::from(config.as_ref()),
                        AudioCodecCommon::AAC | AudioCodecCommon::OPUS
                    ) {
                        obs.audio_sh_rx.inc();
                    }
                }
                MediaFrame::Metadata { .. } => obs.metadata_rx.inc(),
                MediaFrame::Video { .. } => obs.video_frames.add(1),
                MediaFrame::Audio { .. } => obs.audio_frames.add(1),
            }
        }
    }

    pub(crate) fn can_queue_egress(&self) -> bool {
        self.pending.len() < 32
    }

    // Record only a byte offset and timing metadata. A short write must not
    // count as delivery, and the probe must not keep media buffers alive.
    pub(crate) fn queue_egress(&mut self, frame: &MediaFrame, end: u64, enhanced_audio: bool) {
        if let Some(ref obs) = self.guard {
            Self::record_frame_codecs(obs, frame, enhanced_audio);
            self.pending.push_back(Egress {
                end,
                ingested_at: frame.ingested_at(),
                video: frame.coded_video_timing(),
                audio: frame.is_audio() && !frame.is_sequence_header(),
            });
        }
    }

    pub fn close(&mut self, reason: &str) {
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_write_only_completes_frames_at_their_final_byte() {
        let hub = ObservabilityHub::with_defaults();
        let mut probe = RtmpSessionObs::register(&hub, None, 4096);
        probe
            .guard
            .as_ref()
            .unwrap()
            .mode_role
            .set(RtmpModeRole::Play {
                stream_id: "live/test".into(),
                subscribe_id: "sub".into(),
            });
        let report = || {
            hub.get_node(Some("rtmp_session"), probe.session_id(), false)
                .unwrap()
        };
        assert!(report().snapshot["mode"].get("delivery_stall").is_none());
        let mut stats = RtmpEngineStats {
            total_rx_bytes: 0,
            total_tx_bytes: 0,
            in_chunk_size: 128,
            out_chunk_size: 4096,
            window_ack_size: None,
            peer_bandwidth: None,
        };
        for end in [7, 10] {
            probe.pending.push_back(Egress {
                end,
                ingested_at: None,
                video: Some(CodedVideoTiming {
                    dts_ns: (end - 7) * 10_000_000,
                    keyframe: end == 7,
                }),
                audio: false,
            });
        }
        for (delta, delivered) in [(2, 0), (0, 0), (5, 1), (3, 2), (0, 2)] {
            stats.total_tx_bytes += delta;
            probe.sync_engine(&stats);
            assert_eq!(
                probe.guard.as_ref().unwrap().video_frames.total(),
                delivered
            );
        }
        assert!(probe.pending.is_empty());
        let report = hub
            .get_node(Some("rtmp_session"), probe.session_id(), false)
            .unwrap();
        assert_eq!(report.snapshot["mode"]["delivery_stall"]["stall_count"], 0);
    }
}
