use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use observability::{NodeGuard, ObservabilityHub};
use rtsp_formats::{
    consts::methods::RtspMethod, header::transport::TransportHeader, request::RtspRequest,
};
use stream_types::StreamIdentifier;

use uuid::Uuid;

use crate::engine::RtspEngineMode;

use super::{
    models::RtspStandardState,
    node::{RtspSessionNode, RtspTrackObs},
};

/// Receives only the final status and committed state, without a response mutation hook.
pub(crate) struct RtspResponseObserver {
    events: observability::EventSink,
    obs: Arc<RtspSessionNode>,
}

impl RtspResponseObserver {
    pub(crate) fn on_response(
        &self,
        request: &RtspRequest,
        status_code: u16,
        mode: RtspEngineMode,
        session_id: Option<&str>,
        has_tracks: bool,
    ) {
        if !self.events.enabled() {
            return;
        }
        if let Some(id) = session_id {
            self.obs.rtsp_session_id.set(id.to_owned());
        }
        self.obs.state.set(match mode {
            RtspEngineMode::Recording => RtspStandardState::Recording,
            RtspEngineMode::Playing => RtspStandardState::Playing,
            _ if has_tracks => RtspStandardState::Ready,
            _ => RtspStandardState::Init,
        });
        let method = request.method();
        match method {
            RtspMethod::Options => self.obs.options_cnt.inc(),
            RtspMethod::Describe => self.obs.describe_cnt.inc(),
            RtspMethod::Announce => self.obs.announce_cnt.inc(),
            RtspMethod::Setup => self.obs.setup_cnt.inc(),
            RtspMethod::Play => self.obs.play_cnt.inc(),
            RtspMethod::Record => self.obs.record_cnt.inc(),
            RtspMethod::TearDown => self.obs.teardown_cnt.inc(),
            _ => {}
        }

        let method_str = method.to_string();
        observability::counter!(
            "yams.rtsp.requests_total",
            "method" => method_str.clone(),
            "status" => status_code.to_string()
        )
        .increment(1);

        if status_code >= 400 {
            self.obs.error_cnt.inc();
            observability::obs_event!(
                self.events,
                Warn,
                "rtsp",
                "rtsp.error",
                method = method_str,
                status = status_code
            );
        } else {
            observability::obs_event!(
                self.events,
                Info,
                "rtsp",
                "rtsp.method",
                method = method_str,
                status = status_code
            );
        }
    }
}

/// Per-session domain probe for RTSP sessions, encapsulating [`RtspSessionNode`],
/// response observation, track registration, and RAII teardown.
#[derive(Debug)]
pub struct RtspSessionObs {
    obs_id: String,
    node: Option<Arc<RtspSessionNode>>,
    guard: Option<NodeGuard<RtspSessionNode>>,
}

impl RtspSessionObs {
    pub fn noop() -> Self {
        Self {
            obs_id: Uuid::now_v7().to_string(),
            node: None,
            guard: None,
        }
    }

    pub fn register(hub: &ObservabilityHub, peer_addr: SocketAddr) -> Self {
        Self::register_with_id(hub, Uuid::now_v7().to_string(), peer_addr)
    }

    pub fn register_with_id(hub: &ObservabilityHub, obs_id: String, peer_addr: SocketAddr) -> Self {
        let mut labels = BTreeMap::new();
        labels.insert("peer".to_owned(), peer_addr.to_string());
        let guard = hub.register(&obs_id, labels, RtspSessionNode::new(peer_addr.to_string()));
        let node = guard.arc();
        guard.activate("rtsp", "session", "rtsp.closed", None);
        Self {
            obs_id,
            node: Some(node),
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.obs_id
    }

    pub(crate) fn response_observer(&self) -> Option<RtspResponseObserver> {
        let events = self.guard.as_ref()?.events();
        if !events.enabled() {
            return None;
        }
        Some(RtspResponseObserver {
            events,
            obs: self.node.clone()?,
        })
    }

    pub(crate) fn reset_presentation(&self) {
        if let Some(node) = &self.node {
            node.reset_presentation();
        }
    }

    pub fn on_stream_bound(&self, stream_id: &StreamIdentifier) {
        if let Some(ref node) = self.node {
            node.stream_id.set(format!("{}", stream_id));
        }
    }

    pub fn attach_track(&self, track_obs: Arc<RtspTrackObs>, server_transport: &TransportHeader) {
        track_obs.update_transport(server_transport);
        if let Some(ref node) = self.node {
            if let Some(guard) = &self.guard {
                track_obs.events.set(guard.events());
            }
            node.add_track(track_obs);
        }
    }

    pub fn close(&mut self, reason: &str) {
        if let Some(guard) = self.guard.take() {
            if let Some(ref node) = self.node {
                node.state.set(RtspStandardState::Closed);
            }
            guard.close_with(reason);
        }
    }
}
