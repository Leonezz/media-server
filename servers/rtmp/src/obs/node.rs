use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use observability::{Counter, Introspectable, LatencyWindow, RateWindow, StallTracker, StateCell};

use super::models::{
    RtmpChunkSnapshot, RtmpConnectSnapshot, RtmpHandshakeSnapshot, RtmpModeRole, RtmpModeSnapshot,
    RtmpSessionSnapshot,
};

#[derive(Debug)]
pub struct RtmpSessionNode {
    pub peer_addr: Option<String>,
    pub handshake: StateCell<RtmpHandshakeSnapshot>,
    pub chunk: StateCell<RtmpChunkSnapshot>,
    pub connect: StateCell<RtmpConnectSnapshot>,
    pub mode_role: StateCell<RtmpModeRole>,
    pub video_codec: StateCell<String>,
    pub audio_codec: StateCell<String>,
    pub enhanced_flv: AtomicBool,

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
            video_codec: StateCell::new(),
            audio_codec: StateCell::new(),
            enhanced_flv: AtomicBool::new(false),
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
        let video_codec = self.video_codec.get_cloned();
        let audio_codec = self.audio_codec.get_cloned();
        let enhanced_flv = self.enhanced_flv.load(Ordering::Relaxed);
        let mode = match self.mode_role.get_cloned().unwrap_or(RtmpModeRole::Idle) {
            RtmpModeRole::Idle => RtmpModeSnapshot::Idle,
            RtmpModeRole::Publish { stream_id } => RtmpModeSnapshot::Publish {
                stream_id,
                video_codec,
                audio_codec,
                enhanced_flv,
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
                video_codec,
                audio_codec,
                enhanced_flv,
                video_fps_tx: self.video_frames.snapshot(now).per_sec,
                audio_fps_tx: self.audio_frames.snapshot(now).per_sec,
                pipeline_latency: self.pipeline_latency.snapshot(),
                delivery_stall: self.delivery_stall.snapshot_if_started(now),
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
