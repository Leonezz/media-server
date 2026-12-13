use axum::http::StatusCode;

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
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => "201"
        )
        .increment(1);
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
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => status.as_u16().to_string()
        )
        .increment(1);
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

    pub(crate) fn on_service_unavailable(
        hub: &observability::ObservabilityHub,
        endpoint: &'static str,
    ) {
        if !hub.is_active() {
            return;
        }
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => "503"
        )
        .increment(1);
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
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => "patch",
            "status" => status.as_u16().to_string()
        )
        .increment(1);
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

    pub(crate) fn on_deleted(
        hub: &observability::ObservabilityHub,
        session_id: &str,
        deleted: bool,
    ) {
        if !hub.is_active() {
            return;
        }
        if deleted {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "delete",
                "status" => "200"
            )
            .increment(1);
            observability::obs_event!(
                hub.events(),
                Info,
                "webrtc",
                "signaling.deleted",
                node = (session_id).to_string(),
            );
        } else {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "delete",
                "status" => "404"
            )
            .increment(1);
        }
    }
}
