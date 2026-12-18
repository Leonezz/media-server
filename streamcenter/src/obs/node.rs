use std::time::Instant;

use observability::{Introspectable, RateWindow, StallTracker, StateCell, ThrottledCell};

use super::models::{
    AudioConfigSnapshot, GopSyncSnapshot, MetadataSnapshot, StreamSnapshot, StreamTopologySnapshot,
    VideoConfigSnapshot,
};

#[derive(Debug)]
pub struct StreamNode {
    pub publication_id: StateCell<String>,
    pub app: String,
    pub stream_name: String,
    pub video_fps: RateWindow,
    pub video_bytes: RateWindow,
    pub audio_fps: RateWindow,
    pub audio_bytes: RateWindow,
    pub first_video_frame_ms: StateCell<f64>,
    pub first_keyframe_ms: StateCell<f64>,
    pub first_audio_frame_ms: StateCell<f64>,
    pub ingest_stall: StallTracker,
    pub topology: StateCell<StreamTopologySnapshot>,
    pub video_config: StateCell<VideoConfigSnapshot>,
    pub audio_config: StateCell<AudioConfigSnapshot>,
    pub metadata: StateCell<MetadataSnapshot>,
    pub gop_and_sync: ThrottledCell<GopSyncSnapshot>,
}

impl StreamNode {
    pub fn new(app: String, stream_name: String, initial_topology: StreamTopologySnapshot) -> Self {
        Self {
            publication_id: StateCell::new(),
            app,
            stream_name,
            video_fps: RateWindow::new(),
            video_bytes: RateWindow::new(),
            audio_fps: RateWindow::new(),
            audio_bytes: RateWindow::new(),
            first_video_frame_ms: StateCell::new(),
            first_keyframe_ms: StateCell::new(),
            first_audio_frame_ms: StateCell::new(),
            ingest_stall: StallTracker::new(),
            topology: StateCell::with_initial(initial_topology),
            video_config: StateCell::new(),
            audio_config: StateCell::new(),
            metadata: StateCell::new(),
            gop_and_sync: ThrottledCell::new(),
        }
    }
}

impl Introspectable for StreamNode {
    const KIND: &'static str = "stream";
    type Snapshot = StreamSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let v_fps = self.video_fps.snapshot(now);
        let v_bytes = self.video_bytes.snapshot(now);
        let a_fps = self.audio_fps.snapshot(now);
        let a_bytes = self.audio_bytes.snapshot(now);

        StreamSnapshot {
            publication_id: self.publication_id.get_cloned(),
            app: self.app.clone(),
            stream_name: self.stream_name.clone(),
            video_fps: v_fps.per_sec,
            video_bitrate_kbps: v_bytes.kbps(),
            video_frames_total: v_fps.total,
            audio_fps: a_fps.per_sec,
            audio_bitrate_kbps: a_bytes.kbps(),
            audio_frames_total: a_fps.total,
            first_video_frame_ms: self.first_video_frame_ms.get_cloned(),
            first_keyframe_ms: self.first_keyframe_ms.get_cloned(),
            first_audio_frame_ms: self.first_audio_frame_ms.get_cloned(),
            ingest_stall: self.ingest_stall.snapshot_if_started(now),
            topology: self.topology.get_cloned().unwrap_or_default(),
            video_config: self.video_config.get_cloned(),
            audio_config: self.audio_config.get_cloned(),
            metadata: self.metadata.get_cloned(),
            gop_and_sync: self.gop_and_sync.get_cloned().unwrap_or_default(),
        }
    }
}
