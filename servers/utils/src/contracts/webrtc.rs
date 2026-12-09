//! Cross-server `ServiceBus` contracts between `http-server` (WHIP/WHEP routes)
//! and `webrtc-server` (media engine).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;
pub use webrtc_proto::types::{IceMode, IceServerConfig};

use crate::service_bus::ServiceRequest;

/// Structured signaling error returned by `webrtc-server` over `ServiceBus`
/// so `http-server` can map each case to the exact RFC 9725 / WHEP HTTP status code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WebRtcSignalingError {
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
    #[error("{0}")]
    Internal(String),
}

#[derive(Debug, Clone)]
pub struct WhipPublishRequest {
    pub app: String,
    pub stream_name: String,
    pub offer_sdp: String,
    pub query_params: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct WhipPublishResponse {
    pub session_id: String,
    pub answer_sdp: String,
    pub etag: String,
}

impl ServiceRequest for WhipPublishRequest {
    type Response = Result<WhipPublishResponse, WebRtcSignalingError>;
}

#[derive(Debug, Clone)]
pub struct WhepPlayRequest {
    pub app: String,
    pub stream_name: String,
    /// `Some(offer)` for standard client-offer WHEP; `None` for empty-POST server-offer WHEP.
    pub offer_sdp: Option<String>,
    pub query_params: HashMap<String, String>,
}

#[derive(Debug, Clone)]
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

#[derive(Debug, Clone)]
pub enum WebRtcPatchPayload {
    /// `Content-Type: application/trickle-ice-sdpfrag` (Trickle ICE or ICE Restart).
    TrickleIceSdpFrag(String),
    /// `Content-Type: application/sdp` (Client Answer SDP completing empty-POST WHEP).
    AnswerSdp(String),
}

#[derive(Debug, Clone)]
pub struct WebRtcPatchSessionRequest {
    pub session_id: String,
    pub if_match: Option<String>,
    pub payload: WebRtcPatchPayload,
}

#[derive(Debug, Clone)]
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
    pub session_id: String,
}

#[derive(Debug, Clone)]
pub struct WebRtcDeleteSessionResponse {
    pub deleted: bool,
}

impl ServiceRequest for WebRtcDeleteSessionRequest {
    type Response = WebRtcDeleteSessionResponse;
}

#[derive(Debug, Clone)]
pub struct WebRtcSelectLayerRequest {
    pub session_id: String,
    /// `None` selects automatic highest-active-layer mode; `Some(rid)` pins `rid`.
    pub encoding_id: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(
            turn.resolve_socket_addr(),
            Some("127.0.0.1:3478".parse().unwrap())
        );
    }
}
