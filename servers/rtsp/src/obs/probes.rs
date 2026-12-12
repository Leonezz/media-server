use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use observability::{NodeGuard, ObservabilityHub};
use rtsp_formats::{
    consts::methods::RtspMethod,
    header::{RtspHeader, transport::TransportHeader},
    request::RtspRequest,
    response::RtspResponse,
};
use stream_center::stream_source::StreamIdentifier;
use uuid::Uuid;

use crate::{errors::RtspServerResult, middleware::RtspMiddleware};

use super::{
    models::RtspStandardState,
    node::{RtspSessionNode, RtspTrackObs},
};

/// Zero-intrusion RTSP signaling middleware updating [`RtspSessionNode`] state machine,
/// method counters, Prometheus metrics, and `obs_event!` timeline.
pub struct RtspObservabilityMiddleware {
    node_key: String,
    obs: Arc<RtspSessionNode>,
}

impl RtspObservabilityMiddleware {
    pub fn new(node_key: String, obs: Arc<RtspSessionNode>) -> Self {
        Self { node_key, obs }
    }
}

impl RtspMiddleware for RtspObservabilityMiddleware {
    fn pre_response(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<RtspResponse> {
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

        let status_code: u16 = response.status().into();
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
                warn,
                node = %self.node_key,
                domain = "rtsp",
                kind = "rtsp.error",
                method = %method_str,
                status = status_code as u64,
                uri = %request.uri(),
            );
        } else {
            if let Some(sess_hdr) = response.headers().get_unique(RtspHeader::Session) {
                let clean_id = sess_hdr.split(';').next().unwrap_or(sess_hdr).to_owned();
                self.obs.rtsp_session_id.set(clean_id);
            }
            match method {
                RtspMethod::Setup => self.obs.state.set(RtspStandardState::Ready),
                RtspMethod::Play => self.obs.state.set(RtspStandardState::Playing),
                RtspMethod::Record => self.obs.state.set(RtspStandardState::Recording),
                RtspMethod::TearDown => self.obs.state.set(RtspStandardState::Closed),
                _ => {}
            }
            observability::obs_event!(
                info,
                node = %self.node_key,
                domain = "rtsp",
                kind = "rtsp.method",
                method = %method_str,
                status = status_code as u64,
                uri = %request.uri(),
            );
        }

        Ok(response)
    }
}

/// Per-session domain probe for RTSP sessions, encapsulating [`RtspSessionNode`],
/// [`RtspObservabilityMiddleware`], track registration, and RAII teardown.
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
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "rtsp",
            "role" => "session"
        )
        .increment(1.0);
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

    pub fn make_middleware(&self) -> Option<Box<dyn RtspMiddleware + Send>> {
        self.node.as_ref().map(|node| {
            Box::new(RtspObservabilityMiddleware::new(
                self.obs_id.clone(),
                Arc::clone(node),
            )) as Box<dyn RtspMiddleware + Send>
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
            track_obs.node_key.set(self.obs_id.clone());
            node.add_track(track_obs);
        }
    }

    pub fn close(&mut self, reason: &str) {
        if let Some(guard) = self.guard.take() {
            if let Some(ref node) = self.node {
                node.state.set(RtspStandardState::Closed);
            }
            observability::gauge!(
                "yams.sessions.active",
                "protocol" => "rtsp",
                "role" => "session"
            )
            .decrement(1.0);
            observability::obs_event!(
                info,
                node = %self.obs_id,
                domain = "rtsp",
                kind = "rtsp.closed",
                reason = %reason,
            );
            guard.close_with(reason);
        }
    }
}
