use axum::http::StatusCode;

/// Domain probe for HTTP WHIP / WHEP signaling endpoints.
pub(crate) struct WebRtcSignalingObs;

impl WebRtcSignalingObs {
    pub(crate) fn on_offer_accepted(
        endpoint: &'static str,
        stream_key: &str,
        session_id: &str,
        etag: &str,
    ) {
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => "201"
        )
        .increment(1);
        observability::obs_event!(
            info,
            node = %session_id,
            stream = %stream_key,
            domain = "webrtc",
            kind = "signaling.offer_accepted",
            endpoint = endpoint,
            etag = %etag,
        );
    }

    pub(crate) fn on_offer_rejected(
        endpoint: &'static str,
        stream_key: &str,
        status: StatusCode,
        reason: &str,
    ) {
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => status.as_u16().to_string()
        )
        .increment(1);
        observability::obs_event!(
            warn,
            stream = %stream_key,
            domain = "webrtc",
            kind = "signaling.rejected",
            endpoint = endpoint,
            status = status.as_u16() as u64,
            reason = %reason,
        );
    }

    pub(crate) fn on_service_unavailable(endpoint: &'static str) {
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => endpoint,
            "status" => "503"
        )
        .increment(1);
    }

    pub(crate) fn on_patched(session_id: &str, status: StatusCode, patch_kind: &'static str) {
        observability::counter!(
            "yams.webrtc.signaling_requests_total",
            "endpoint" => "patch",
            "status" => status.as_u16().to_string()
        )
        .increment(1);
        if status.is_success() {
            observability::obs_event!(
                info,
                node = %session_id,
                domain = "webrtc",
                kind = "signaling.patched",
                patch_kind = patch_kind,
                status = status.as_u16() as u64,
            );
        } else {
            observability::obs_event!(
                warn,
                node = %session_id,
                domain = "webrtc",
                kind = "signaling.patch_rejected",
                patch_kind = patch_kind,
                status = status.as_u16() as u64,
            );
        }
    }

    pub(crate) fn on_deleted(session_id: &str, deleted: bool) {
        if deleted {
            observability::counter!(
                "yams.webrtc.signaling_requests_total",
                "endpoint" => "delete",
                "status" => "200"
            )
            .increment(1);
            observability::obs_event!(
                info,
                node = %session_id,
                domain = "webrtc",
                kind = "signaling.deleted",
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
