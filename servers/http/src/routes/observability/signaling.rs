use axum::http::{Method, StatusCode};

/// Account for the final HTTP result, including errors before dispatch. A
/// dropped request has no status. Domain events below describe separate facts.
pub(crate) struct PendingSignaling(Option<&'static str>);

impl PendingSignaling {
    pub(crate) fn begin(method: &Method, route: &str) -> Option<Self> {
        let endpoint = match (method, route) {
            (&Method::POST, "/webrtc/v1/whip/{app}/{stream}") => "whip",
            (&Method::POST, "/webrtc/v1/whep/{app}/{stream}") => "whep",
            (&Method::PATCH, "/webrtc/v1/resource/{session_id}") => "patch",
            (&Method::DELETE, "/webrtc/v1/resource/{session_id}") => "delete",
            (&Method::PATCH, "/webrtc/v1/resource/{session_id}/layer") => "select_layer",
            (&Method::DELETE, "/webrtc/v1/resource/{session_id}/layer") => "reset_layer",
            _ => return None,
        };
        Some(Self(Some(endpoint)))
    }

    pub(crate) fn on_status(mut self, status: StatusCode) {
        if let Some(endpoint) = self.0.take() {
            observability::counter!("yams.webrtc.signaling_requests_total",
                "endpoint" => endpoint, "status" => status.as_str().to_owned())
            .increment(1);
        }
    }
}

impl Drop for PendingSignaling {
    fn drop(&mut self) {
        if let Some(endpoint) = self.0 {
            observability::counter!("yams.webrtc.signaling_cancelled_before_headers_total",
                "endpoint" => endpoint)
            .increment(1);
        }
    }
}

/// Domain probe for HTTP WHIP / WHEP signaling endpoints.
pub(crate) struct WebRtcSignalingObs;

impl WebRtcSignalingObs {
    pub(crate) fn on_offer_accepted(
        hub: &observability::ObservabilityHub,
        endpoint: &'static str,
        stream_key: &str,
        session_id: &str,
    ) {
        if !hub.is_active() {
            return;
        }
        observability::obs_event!(
            hub.events(),
            Info,
            "webrtc",
            "signaling.offer_accepted",
            node = (session_id).to_string(),
            stream = (stream_key).to_string(),
            endpoint = endpoint,
        );
    }

    pub(crate) fn on_offer_rejected(
        hub: &observability::ObservabilityHub,
        endpoint: &'static str,
        stream_key: &str,
        status: StatusCode,
    ) {
        if !hub.is_active() {
            return;
        }
        observability::obs_event!(
            hub.events(),
            Warn,
            "webrtc",
            "signaling.rejected",
            stream = (stream_key).to_string(),
            endpoint = endpoint,
            status = status.as_u16() as u64,
        );
    }

    pub(crate) fn on_patched(
        hub: &observability::ObservabilityHub,
        session_id: &str,
        status: StatusCode,
        patch_kind: &'static str,
    ) {
        if !hub.is_active() {
            return;
        }
        if status.is_success() {
            observability::obs_event!(
                hub.events(),
                Info,
                "webrtc",
                "signaling.patched",
                node = (session_id).to_string(),
                patch_kind = patch_kind,
                status = status.as_u16() as u64,
            );
        } else {
            observability::obs_event!(
                hub.events(),
                Warn,
                "webrtc",
                "signaling.patch_rejected",
                patch_kind = patch_kind,
                status = status.as_u16() as u64,
            );
        }
    }

    pub(crate) fn on_deleted(hub: &observability::ObservabilityHub, session_id: &str) {
        if hub.is_active() {
            observability::obs_event!(
                hub.events(),
                Info,
                "webrtc",
                "signaling.deleted",
                node = (session_id).to_string(),
            );
        }
    }
}
