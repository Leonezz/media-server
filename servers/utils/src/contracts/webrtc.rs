//! Cross-server `ServiceBus` contracts between `http-server` (WHIP/WHEP routes)
//! and `webrtc-server` (media engine).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    Internal(String),
}

/// ICE server advertisement entry for RFC 9725 §4.3 `Link: <uri>; rel="ice-server"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServerConfig {
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub credential_type: Option<String>,
}

impl IceServerConfig {
    pub fn stun(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            username: None,
            credential: None,
            credential_type: None,
        }
    }

    /// Format as an RFC 9725 §4.3 `Link` header value.
    pub fn to_link_header_value(&self) -> String {
        let mut out = format!("<{}>; rel=\"ice-server\"", self.url);
        if let Some(ref username) = self.username {
            out.push_str(&format!("; username=\"{}\"", escape_quoted(username)));
        }
        if let Some(ref credential) = self.credential {
            out.push_str(&format!("; credential=\"{}\"", escape_quoted(credential)));
            let cred_type = self.credential_type.as_deref().unwrap_or("password");
            out.push_str(&format!(
                "; credential-type=\"{}\"",
                escape_quoted(cred_type)
            ));
        } else if let Some(ref cred_type) = self.credential_type {
            out.push_str(&format!(
                "; credential-type=\"{}\"",
                escape_quoted(cred_type)
            ));
        }
        out
    }
}

fn escape_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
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
    type Response = Result<WhepPlayResponse, WebRtcSignalingError>;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ice_server_link_header_formatting() {
        let stun = IceServerConfig::stun("stun:stun.example.net:3478");
        assert_eq!(
            stun.to_link_header_value(),
            "<stun:stun.example.net:3478>; rel=\"ice-server\""
        );

        let turn = IceServerConfig {
            url: "turn:turn.example.net:3478?transport=udp".to_string(),
            username: Some("user1".to_string()),
            credential: Some("pass\"1".to_string()),
            credential_type: None,
        };
        assert_eq!(
            turn.to_link_header_value(),
            "<turn:turn.example.net:3478?transport=udp>; rel=\"ice-server\"; username=\"user1\"; credential=\"pass\\\"1\"; credential-type=\"password\""
        );
    }
}
