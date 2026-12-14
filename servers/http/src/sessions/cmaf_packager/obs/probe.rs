use std::{collections::BTreeMap, sync::atomic::Ordering};

use observability::{NodeGuard, ObservabilityHub};
use stream_center::events::SubscriptionId;
use uuid::Uuid;

use super::models::HlsSessionNode;

/// Per-stream CMAF packager observability probe for HLS / LL-HLS.
#[derive(Debug)]
pub struct HlsSessionObs {
    session_id: String,
    stream_key: String,
    guard: Option<NodeGuard<HlsSessionNode>>,
}

impl HlsSessionObs {
    pub fn noop() -> Self {
        Self {
            session_id: Uuid::now_v7().to_string(),
            stream_key: String::new(),
            guard: None,
        }
    }

    pub fn register(hub: &ObservabilityHub, stream_key: String, layer: Option<String>) -> Self {
        let session_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("stream".to_owned(), stream_key.clone());
        labels.insert("role".to_owned(), "play".to_owned());
        if let Some(ref l) = layer {
            labels.insert("layer".to_owned(), l.clone());
        }
        let guard = hub.register(
            &session_id,
            labels,
            HlsSessionNode::new(stream_key.clone(), layer),
        );
        Self {
            session_id,
            stream_key,
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn on_request_status(status: axum::http::StatusCode) {
        observability::counter!(
            "yams.hls.requests_total",
            "status" => status.as_str().to_owned()
        )
        .increment(1);
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn on_connected(
        &self,
        stream_key: &str,
        subscribe_id: SubscriptionId,
        has_video: bool,
        has_audio: bool,
    ) {
        if let Some(ref obs) = self.guard {
            obs.subscribe_info
                .set((subscribe_id.to_string(), has_video, has_audio));
            obs.activate("hls", "play", "hls.disconnected", Some(stream_key));
        }
        let stream_ref = if self.stream_key.is_empty() {
            stream_key
        } else {
            &self.stream_key
        };
        observability::obs_event!(
            self.guard
                .as_ref()
                .map(NodeGuard::events)
                .unwrap_or_default(),
            Info,
            "hls",
            "hls.connected",
            node = (self.session_id).to_string(),
            stream = (stream_ref).to_string(),
            subscribe_id = (subscribe_id).to_string(),
        );
    }

    #[inline]
    pub fn on_init_ready(&self, byte_len: usize) {
        if let Some(ref obs) = self.guard {
            obs.init_ready.store(true, Ordering::Relaxed);
            obs.bytes_produced
                .fetch_add(byte_len as u64, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn on_part_produced(&self, byte_len: usize) {
        if let Some(ref obs) = self.guard {
            obs.parts_produced.inc();
            obs.bytes_produced
                .fetch_add(byte_len as u64, Ordering::Relaxed);
        }
        observability::counter!("yams_transport_bytes_written_total", "protocol" => "hls")
            .increment(byte_len as u64);
    }

    #[inline]
    pub fn on_segment_produced(&self) {
        if let Some(ref obs) = self.guard {
            obs.segments_produced.inc();
        }
    }

    pub fn close(&mut self, _stream_key: &str, reason: &str) {
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }
}
