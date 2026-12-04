//! Cross-server `ServiceBus` contracts between `http-server` (WHIP/WHEP routes)
//! and `webrtc-server` (media engine).

use std::collections::HashMap;

use crate::service_bus::ServiceRequest;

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
    type Response = Result<WhipPublishResponse, String>;
}

#[derive(Debug, Clone)]
pub struct WhepPlayRequest {
    pub app: String,
    pub stream_name: String,
    pub offer_sdp: String,
    pub query_params: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct WhepPlayResponse {
    pub session_id: String,
    pub answer_sdp: String,
    pub etag: String,
}

impl ServiceRequest for WhepPlayRequest {
    type Response = Result<WhepPlayResponse, String>;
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
