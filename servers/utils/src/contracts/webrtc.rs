//! Cross-server `ServiceBus` contracts between `http-server` (WHIP/WHEP routes)
//! and `webrtc-server` (media engine).

use std::fmt;

use stream_types::LayerSelection;

pub use ice_formats::{IceMode, IceServerConfig};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    auth::{AuthorizedRequest, PlayIntent, PublishIntent, ResourceIntent},
    service_bus::ServiceRequest,
};

/// Structured signaling error returned by `webrtc-server` over `ServiceBus`
/// so `http-server` can map each case to the exact RFC 9725 / WHEP HTTP status code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WebRtcSignalingError {
    #[error("resource access forbidden")]
    Forbidden,
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    PreconditionFailed(String),
    #[error("{0}")]
    PreconditionRequired(String),
    #[error("signaling service unavailable")]
    Unavailable,
    #[error("{0}")]
    Internal(String),
}

#[derive(Clone)]
pub struct WhipPublishRequest {
    pub authorization: AuthorizedRequest<PublishIntent>,
    pub offer_sdp: String,
}

#[derive(Clone)]
pub struct WhipPublishResponse {
    pub session_id: String,
    pub answer_sdp: String,
    pub etag: String,
}

impl ServiceRequest for WhipPublishRequest {
    type Response = Result<WhipPublishResponse, WebRtcSignalingError>;
}

#[derive(Clone)]
pub struct WhepPlayRequest {
    pub authorization: AuthorizedRequest<PlayIntent>,
    /// `Some(offer)` for standard client-offer WHEP; `None` for empty-POST server-offer WHEP.
    pub offer_sdp: Option<String>,
}

#[derive(Clone)]
pub struct WhepPlayResponse {
    pub session_id: String,
    /// Answer SDP (when client sent Offer) or Server Offer SDP (when client sent empty POST).
    pub sdp: String,
    pub etag: String,
    /// Whether the upstream stream exposes Simulcast layers selectable via `/layer`.
    pub has_simulcast: bool,
}

impl ServiceRequest for WhepPlayRequest {
    type Response = Result<WhepPlayResponse, WebRtcSignalingError>;
}

#[derive(Clone)]
pub enum WebRtcPatchPayload {
    /// `Content-Type: application/trickle-ice-sdpfrag` (Trickle ICE or ICE Restart).
    TrickleIceSdpFrag(String),
    /// `Content-Type: application/sdp` (Client Answer SDP completing empty-POST WHEP).
    AnswerSdp(String),
}

#[derive(Clone)]
pub struct WebRtcPatchSessionRequest {
    pub authorization: AuthorizedRequest<ResourceIntent>,
    pub if_match: Option<String>,
    pub payload: WebRtcPatchPayload,
}

#[derive(Clone)]
pub enum WebRtcPatchSessionResponse {
    /// `204 No Content` (Trickle ICE candidates accepted or WHEP Answer SDP applied).
    NoContent,
    /// `200 OK` with `application/trickle-ice-sdpfrag` and updated `ETag` (ICE Restart).
    IceRestart { sdpfrag: String, new_etag: String },
}

impl ServiceRequest for WebRtcPatchSessionRequest {
    type Response = Result<WebRtcPatchSessionResponse, WebRtcSignalingError>;
}

#[derive(Debug, Clone)]
pub struct WebRtcDeleteSessionRequest {
    pub authorization: AuthorizedRequest<ResourceIntent>,
}

#[derive(Debug, Clone)]
pub struct WebRtcDeleteSessionResponse {
    pub deleted: bool,
}

impl ServiceRequest for WebRtcDeleteSessionRequest {
    type Response = Result<WebRtcDeleteSessionResponse, WebRtcSignalingError>;
}

#[derive(Debug, Clone)]
pub struct WebRtcSelectLayerRequest {
    pub authorization: AuthorizedRequest<ResourceIntent>,
    pub layer: LayerSelection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebRtcSelectLayerResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_layer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_layer: Option<String>,
    pub available_layers: Vec<String>,
    pub switch_count: u64,
}

impl ServiceRequest for WebRtcSelectLayerRequest {
    type Response = Result<WebRtcSelectLayerResponse, WebRtcSignalingError>;
}

// These messages can carry SDP, ICE credentials or If-Match. A diagnostic
// may identify a failed message, but must never render its signaling payload.
macro_rules! opaque_signaling_debug {
    ($($ty:ident),+ $(,)?) => {$(
        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($ty)).finish_non_exhaustive()
            }
        }
    )+};
}
opaque_signaling_debug!(
    WhipPublishRequest,
    WhipPublishResponse,
    WhepPlayRequest,
    WhepPlayResponse,
    WebRtcPatchPayload,
    WebRtcPatchSessionRequest,
    WebRtcPatchSessionResponse,
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_omit_sdp_and_ice_material() {
        let marker = "private-wire-data";
        let patch = WebRtcPatchPayload::AnswerSdp(marker.into());
        let answer = WhipPublishResponse {
            session_id: "session".into(),
            answer_sdp: marker.into(),
            etag: marker.into(),
        };
        let restart = WebRtcPatchSessionResponse::IceRestart {
            sdpfrag: marker.into(),
            new_etag: marker.into(),
        };
        assert!(!format!("{patch:?} {answer:?} {restart:?}").contains(marker));
    }

    #[test]
    fn test_ice_server_link_header_and_compact_turn_parse() {
        let stun = IceServerConfig::stun("stun:stun.example.net:3478");
        assert_eq!(
            stun.to_link_header_value(),
            "<stun:stun.example.net:3478>; rel=\"ice-server\""
        );

        let turn = IceServerConfig::parse_entry("turn:alice:pass123@127.0.0.1:3478").unwrap();
        assert!(turn.is_turn());
        assert_eq!(turn.url, "turn:127.0.0.1:3478");
        assert_eq!(turn.username.as_deref(), Some("alice"));
        assert_eq!(turn.credential.as_deref(), Some("pass123"));
        assert_eq!(turn.host_port(), Some(("127.0.0.1", 3478)));
    }
}
