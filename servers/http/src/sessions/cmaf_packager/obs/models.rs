use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};

use observability::{Counter, Introspectable, StateCell};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CmafPackagerSnapshot {
    pub stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe_id: Option<String>,
    pub has_video: bool,
    pub has_audio: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    pub init_ready: bool,
    pub segments_produced: u64,
    pub parts_produced: u64,
    pub bytes_produced: u64,
}

#[derive(Debug)]
pub struct CmafPackagerNode {
    pub stream_id: String,
    pub layer: Option<String>,
    pub subscribe_info: StateCell<(String, bool, bool)>,
    pub init_ready: AtomicBool,
    pub segments_produced: Counter,
    pub parts_produced: Counter,
    pub bytes_produced: AtomicU64,
}

impl CmafPackagerNode {
    pub fn new(stream_id: String, layer: Option<String>) -> Self {
        Self {
            stream_id,
            layer,
            subscribe_info: StateCell::new(),
            init_ready: AtomicBool::new(false),
            segments_produced: Counter::new(),
            parts_produced: Counter::new(),
            bytes_produced: AtomicU64::new(0),
        }
    }
}

impl Introspectable for CmafPackagerNode {
    const KIND: &'static str = "cmaf_packager_session";
    type Snapshot = CmafPackagerSnapshot;

    fn inspect(&self, _now: Instant) -> Self::Snapshot {
        let (subscribe_id, has_video, has_audio) = self
            .subscribe_info
            .get_cloned()
            .map_or((None, true, true), |(id, hv, ha)| (Some(id), hv, ha));
        CmafPackagerSnapshot {
            stream_id: self.stream_id.clone(),
            subscribe_id,
            has_video,
            has_audio,
            layer: self.layer.clone(),
            init_ready: self.init_ready.load(Ordering::Relaxed),
            segments_produced: self.segments_produced.get(),
            parts_produced: self.parts_produced.get(),
            bytes_produced: self.bytes_produced.load(Ordering::Relaxed),
        }
    }
}
