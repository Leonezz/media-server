//! Cross-server `ServiceBus` contracts between `http-server` (WHIP/WHEP routes)
//! and `webrtc-server` (media engine).

use std::{collections::HashMap, net::SocketAddr, str::FromStr};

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
    PreconditionFailed(String),
    #[error("{0}")]
    PreconditionRequired(String),
    #[error("{0}")]
    Internal(String),
}

/// ICE mode selectable globally or per-session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IceMode {
    #[default]
    Lite,
    Full,
}

impl IceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lite => "lite",
            Self::Full => "full",
        }
    }
}

impl FromStr for IceMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lite" | "ice-lite" => Ok(Self::Lite),
            "full" | "ice-full" => Ok(Self::Full),
            other => Err(format!(
                "invalid ice_mode '{}': expected 'lite' or 'full'",
                other
            )),
        }
    }
}

/// ICE server advertisement & Full-ICE gatherer entry (`stun:` or `turn:` URI).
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

    pub fn turn(
        url: impl Into<String>,
        username: impl Into<String>,
        credential: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            username: Some(username.into()),
            credential: Some(credential.into()),
            credential_type: Some("password".to_owned()),
        }
    }

    /// Parse compact config token:
    /// - `stun:host:port`
    /// - `turn:user:pass@host:port` (normalized to `url = "turn:host:port"` + `username`/`credential`)
    /// - `turn:host:port`
    pub fn parse_entry(entry: &str) -> Option<Self> {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix("turn:")
            && let Some((userinfo, hostpart)) = rest.rsplit_once('@')
            && let Some((user, pass)) = userinfo.split_once(':')
        {
            return Some(Self::turn(format!("turn:{}", hostpart), user, pass));
        }
        Some(Self::stun(trimmed))
    }

    pub fn is_turn(&self) -> bool {
        self.url.to_ascii_lowercase().starts_with("turn:")
    }

    pub fn is_stun(&self) -> bool {
        self.url.to_ascii_lowercase().starts_with("stun:")
    }

    /// Extract `host:port` from `stun:host:port` or `turn:host:port?...` and resolve first `SocketAddr`.
    pub fn resolve_socket_addr(&self) -> Option<SocketAddr> {
        use std::net::ToSocketAddrs;
        let body = self
            .url
            .split_once(':')
            .map(|(_, rest)| rest)?
            .trim_start_matches("//");
        let host_port = body.split('?').next()?.trim();
        if let Ok(addr) = host_port.parse::<SocketAddr>() {
            return Some(addr);
        }
        let with_default_port = if host_port.contains(':') {
            host_port.to_owned()
        } else {
            format!("{}:3478", host_port)
        };
        with_default_port.to_socket_addrs().ok()?.next()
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
