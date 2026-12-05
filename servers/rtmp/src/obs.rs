//! RTMP session runtime introspection (`RtmpSessionNode`, `KIND = "rtmp_session"`),
//! covering C0/C1/C2 Handshake, Chunk Stream parameters, Connect AMF/Enhanced-RTMP negotiation,
//! and mode-branched Publish / Play media telemetry.

use std::time::Instant;

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, RateWindow, StallStats, StallTracker,
    StateCell,
};
use serde::{Deserialize, Serialize};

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
