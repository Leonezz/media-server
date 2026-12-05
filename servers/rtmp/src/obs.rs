//! RTMP session runtime introspection (`RtmpSessionNode`, `KIND = "rtmp_session"`),
//! covering C0/C1/C2 Handshake, Chunk Stream parameters, Connect AMF/Enhanced-RTMP negotiation,
//! and mode-branched Publish / Play media telemetry.

use std::{collections::BTreeMap, net::SocketAddr, time::Instant};

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, NodeGuard, ObservabilityHub, RateWindow,
    StallStats, StallTracker, StateCell,
};
use rtmp_formats::commands::ConnectCommandRequestObject;
use serde::{Deserialize, Serialize};
use stream_center::gop::MediaFrame;
use uuid::Uuid;

use crate::chunk_stream::RtmpChunkStream;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RtmpHandshakeSnapshot {
    pub completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handshake_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpChunkSnapshot {
    pub in_chunk_size: u32,
    pub out_chunk_size: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_ack_size: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_bandwidth: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpConnectSnapshot {
    pub app: String,
    pub tc_url: String,
    pub flash_version: String,
    pub object_encoding: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub four_cc_list: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum RtmpModeRole {
    Idle,
    Publish {
        stream_id: String,
    },
    Play {
        stream_id: String,
        subscribe_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RtmpModeSnapshot {
    Idle,
    Publish {
        stream_id: String,
        video_sh_rx: u64,
        audio_sh_rx: u64,
        metadata_rx: u64,
        video_fps_rx: f64,
        audio_fps_rx: f64,
    },
    Play {
        stream_id: String,
        subscribe_id: String,
        video_fps_tx: f64,
        audio_fps_tx: f64,
        pipeline_latency: LatencyStats,
        delivery_stall: StallStats,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtmpSessionSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    pub handshake: RtmpHandshakeSnapshot,
    pub chunk: RtmpChunkSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect: Option<RtmpConnectSnapshot>,
    pub io_rx_kbps: f64,
    pub io_tx_kbps: f64,
    pub mode: RtmpModeSnapshot,
}

#[derive(Debug)]
pub struct RtmpSessionNode {
    pub peer_addr: Option<String>,
    pub handshake: StateCell<RtmpHandshakeSnapshot>,
    pub chunk: StateCell<RtmpChunkSnapshot>,
    pub connect: StateCell<RtmpConnectSnapshot>,
    pub mode_role: StateCell<RtmpModeRole>,

    pub io_rx: RateWindow,
    pub io_tx: RateWindow,

    pub video_sh_rx: Counter,
    pub audio_sh_rx: Counter,
    pub metadata_rx: Counter,
    pub video_frames: RateWindow,
    pub audio_frames: RateWindow,
    pub pipeline_latency: LatencyWindow,
    pub delivery_stall: StallTracker,
}

impl RtmpSessionNode {
    pub fn new(peer_addr: Option<String>, out_chunk_size: u32) -> Self {
        Self {
            peer_addr,
            handshake: StateCell::with_initial(RtmpHandshakeSnapshot::default()),
            chunk: StateCell::with_initial(RtmpChunkSnapshot {
                in_chunk_size: 128,
                out_chunk_size,
                window_ack_size: None,
                peer_bandwidth: None,
            }),
            connect: StateCell::new(),
            mode_role: StateCell::with_initial(RtmpModeRole::Idle),
            io_rx: RateWindow::new(),
            io_tx: RateWindow::new(),
            video_sh_rx: Counter::new(),
            audio_sh_rx: Counter::new(),
            metadata_rx: Counter::new(),
            video_frames: RateWindow::new(),
            audio_frames: RateWindow::new(),
            pipeline_latency: LatencyWindow::new(),
            delivery_stall: StallTracker::new(),
        }
    }
}

impl Introspectable for RtmpSessionNode {
    const KIND: &'static str = "rtmp_session";
    type Snapshot = RtmpSessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let mode = match self.mode_role.get_cloned().unwrap_or(RtmpModeRole::Idle) {
            RtmpModeRole::Idle => RtmpModeSnapshot::Idle,
            RtmpModeRole::Publish { stream_id } => RtmpModeSnapshot::Publish {
                stream_id,
                video_sh_rx: self.video_sh_rx.get(),
                audio_sh_rx: self.audio_sh_rx.get(),
                metadata_rx: self.metadata_rx.get(),
                video_fps_rx: self.video_frames.snapshot(now).per_sec,
                audio_fps_rx: self.audio_frames.snapshot(now).per_sec,
            },
            RtmpModeRole::Play {
                stream_id,
                subscribe_id,
            } => RtmpModeSnapshot::Play {
                stream_id,
                subscribe_id,
                video_fps_tx: self.video_frames.snapshot(now).per_sec,
                audio_fps_tx: self.audio_frames.snapshot(now).per_sec,
                pipeline_latency: self.pipeline_latency.snapshot(),
                delivery_stall: self.delivery_stall.snapshot(now),
            },
        };

        RtmpSessionSnapshot {
            peer_addr: self.peer_addr.clone(),
            handshake: self.handshake.get_cloned().unwrap_or_default(),
            chunk: self.chunk.get_cloned().unwrap_or(RtmpChunkSnapshot {
                in_chunk_size: 128,
                out_chunk_size: 4096,
                window_ack_size: None,
                peer_bandwidth: None,
            }),
            connect: self.connect.get_cloned(),
            io_rx_kbps: self.io_rx.snapshot(now).kbps(),
            io_tx_kbps: self.io_tx.snapshot(now).kbps(),
            mode,
        }
    }
}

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
    pub fn on_ingress_frame(&self, frame: &MediaFrame) {
        if let Some(ref obs) = self.guard {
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
    pub fn on_egress_frame_sent(
        &self,
        ingested_at: Option<Instant>,
        is_coded_video: bool,
        is_coded_audio: bool,
    ) {
        if let Some(ref obs) = self.guard {
            let now = Instant::now();
            if let Some(t0) = ingested_at {
                obs.pipeline_latency
                    .record(now.saturating_duration_since(t0));
            }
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
