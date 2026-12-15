use std::{collections::BTreeMap, sync::atomic::Ordering};

use uuid::Uuid;

use observability::{NodeGuard, ObservabilityHub};
use stream_center::events::SubscriptionId;

use super::models::CmafPackagerNode;

/// Per-stream CMAF packager observability probe shared across HLS / LL-HLS / DASH / LL-DASH.
#[derive(Debug)]
pub struct CmafPackagerObs {
    protocol: &'static str,
    session_id: String,
    stream_key: String,
    guard: Option<NodeGuard<CmafPackagerNode>>,
}

impl CmafPackagerObs {
    pub fn noop() -> Self {
        Self {
            protocol: "cmaf",
            session_id: Uuid::now_v7().to_string(),
            stream_key: String::new(),
            guard: None,
        }
    }

    pub fn register(
        hub: &ObservabilityHub,
        protocol: &'static str,
        stream_key: String,
        layer: Option<String>,
    ) -> Self {
        if !hub.is_active() {
            return Self::noop();
        }
        let session_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("stream".to_owned(), stream_key.clone());
        labels.insert("role".to_owned(), "play".to_owned());
        labels.insert("protocol".to_owned(), protocol.to_owned());
        if let Some(ref l) = layer {
            labels.insert("layer".to_owned(), l.clone());
        }
        let guard = hub.register(
            &session_id,
            labels,
            CmafPackagerNode::new(stream_key.clone(), layer),
        );
        Self {
            protocol,
            session_id,
            stream_key,
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn on_hls_request_status(hub: &ObservabilityHub, status: axum::http::StatusCode) {
        if !hub.is_active() {
            return;
        }
        observability::counter!(
            "yams.hls.requests_total",
            "status" => status.as_str().to_owned()
        )
        .increment(1);
    }

    #[inline]
    pub fn on_dash_request_status(hub: &ObservabilityHub, status: axum::http::StatusCode) {
        if !hub.is_active() {
            return;
        }
        observability::counter!(
            "yams.dash.requests_total",
            "status" => status.as_str().to_owned()
        )
        .increment(1);
    }

    #[inline]
    pub fn record_egress_bytes(hub: &ObservabilityHub, protocol: &'static str, bytes: u64) {
        if bytes == 0 || !hub.is_active() {
            return;
        }
        observability::counter!(
            "yams_transport_bytes_written_total",
            "protocol" => protocol
        )
        .increment(bytes);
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
        let Some(ref obs) = self.guard else {
            return;
        };
        obs.subscribe_info
            .set((subscribe_id.to_string(), has_video, has_audio));
        obs.activate(
            "cmaf_packager",
            "play",
            "cmaf_packager.disconnected",
            Some(stream_key),
        );
        let stream_ref = if self.stream_key.is_empty() {
            stream_key
        } else {
            &self.stream_key
        };
        observability::obs_event!(
            obs.events(),
            Info,
            "cmaf_packager",
            "cmaf_packager.connected",
            node = (self.session_id).to_string(),
            protocol = (self.protocol).to_string(),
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
