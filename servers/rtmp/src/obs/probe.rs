use std::{collections::BTreeMap, net::SocketAddr, sync::atomic::Ordering, time::Instant};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::{NodeGuard, ObservabilityHub};
use rtmp_formats::commands::ConnectCommandRequestObject;
use stream_center::gop::MediaFrame;
use uuid::Uuid;

use crate::chunk_stream::RtmpChunkStream;

use super::{
    models::{RtmpChunkSnapshot, RtmpConnectSnapshot, RtmpHandshakeSnapshot, RtmpModeRole},
    node::RtmpSessionNode,
};

/// Per-session domain probe for RTMP sessions.
#[derive(Debug)]
pub struct RtmpSessionObs {
    session_id: String,
    guard: Option<NodeGuard<RtmpSessionNode>>,
    handshake_started_at: Option<Instant>,
    prev_read_bytes: u64,
    prev_wrote_bytes: u64,
}

impl RtmpSessionObs {
    pub fn noop() -> Self {
        Self {
            session_id: Uuid::now_v7().to_string(),
            guard: None,
            handshake_started_at: None,
            prev_read_bytes: 0,
            prev_wrote_bytes: 0,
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
        }
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn on_session_start(&mut self) {
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "rtmp",
            "role" => "session"
        )
        .increment(1.0);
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
            info,
            node = %self.session_id,
            domain = "rtmp",
            kind = "rtmp.handshake_done",
            handshake_ms = hs_ms,
        );
    }

    pub fn sync_chunk_and_io(&mut self, chunk_stream: &RtmpChunkStream) {
        let cur_rx = chunk_stream.total_read_bytes();
        let cur_tx = chunk_stream.total_wrote_bytes();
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
            let (in_cs, out_cs, win_ack, peer_bw) = chunk_stream.chunk_params();
            obs.chunk.set(RtmpChunkSnapshot {
                in_chunk_size: in_cs,
                out_chunk_size: out_cs,
                window_ack_size: win_ack,
                peer_bandwidth: peer_bw,
            });
        }
    }

    pub fn on_connected(&self, info: &ConnectCommandRequestObject) {
        if let Some(ref obs) = self.guard {
            obs.connect.set(RtmpConnectSnapshot {
                app: info.app.clone(),
                tc_url: info.tc_url.clone(),
                flash_version: info.flash_version.clone(),
                object_encoding: format!("{:?}", info.object_encoding),
                four_cc_list: info.four_cc_list.clone().unwrap_or_default(),
            });
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            domain = "rtmp",
            kind = "rtmp.connected",
            app = %info.app,
            tc_url = %info.tc_url,
        );
    }

    pub fn on_publish_started(&self, stream_key: &str) {
        if let Some(ref obs) = self.guard {
            obs.mode_role.set(RtmpModeRole::Publish {
                stream_id: stream_key.to_owned(),
            });
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %stream_key,
            domain = "rtmp",
            kind = "rtmp.publish_started",
        );
    }

    pub fn on_play_started(&self, stream_key: &str, subscribe_id: Uuid) {
        if let Some(ref obs) = self.guard {
            obs.mode_role.set(RtmpModeRole::Play {
                stream_id: stream_key.to_owned(),
                subscribe_id: subscribe_id.to_string(),
            });
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %stream_key,
            domain = "rtmp",
            kind = "rtmp.play_started",
            subscribe_id = %subscribe_id,
        );
    }

    pub fn on_stream_deleted(&self) {
        if let Some(ref obs) = self.guard {
            obs.mode_role.set(RtmpModeRole::Idle);
        }
        observability::obs_event!(
            info,
            node = %self.session_id,
            domain = "rtmp",
            kind = "rtmp.stream_deleted",
        );
    }

    #[inline]
    fn record_frame_codecs(obs: &RtmpSessionNode, frame: &MediaFrame) {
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
                if c == AudioCodecCommon::OPUS {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Audio { frame_info, .. } => {
                let c = frame_info.codec_id;
                if obs.audio_codec.get_cloned().is_none() {
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                }
                if c == AudioCodecCommon::OPUS {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Metadata { .. } => {}
        }
    }

    #[inline]
    pub fn on_ingress_frame(&self, frame: &MediaFrame) {
        if let Some(ref obs) = self.guard {
            Self::record_frame_codecs(obs, frame);
            match frame {
                MediaFrame::VideoConfig { .. } => obs.video_sh_rx.inc(),
                MediaFrame::AudioConfig { .. } => obs.audio_sh_rx.inc(),
                MediaFrame::Metadata { .. } => obs.metadata_rx.inc(),
                MediaFrame::Video { .. } => obs.video_frames.add(1),
                MediaFrame::Audio { .. } => obs.audio_frames.add(1),
            }
        }
    }

    #[inline]
    pub fn on_egress_frame_sent(&self, frame: &MediaFrame) {
        if let Some(ref obs) = self.guard {
            Self::record_frame_codecs(obs, frame);
            let now = Instant::now();
            if let Some(t0) = frame.ingested_at() {
                obs.pipeline_latency
                    .record(now.saturating_duration_since(t0));
            }
            let is_coded_video = frame.is_video() && !frame.is_sequence_header();
            let is_coded_audio = frame.is_audio() && !frame.is_sequence_header();
            if is_coded_video {
                obs.video_frames.add_at(1, now);
                obs.delivery_stall.beat_at(now, 250);
            } else if is_coded_audio {
                obs.audio_frames.add_at(1, now);
            }
        }
    }

    pub fn close(&mut self, reason: &str) {
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "rtmp",
            "role" => "session"
        )
        .decrement(1.0);
        observability::obs_event!(
            info,
            node = %self.session_id,
            domain = "rtmp",
            kind = "rtmp.closed",
            reason = reason,
        );
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }
}
