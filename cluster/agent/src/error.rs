use client_utils::errors::ClientUtilsError;
use yams_diagnostics::{Diagnostic, Reason, find_source, reason, with_context};

/// No URL or peer-supplied field reaches Display, Debug, or the log projection.
#[with_context]
#[derive(thiserror::Error)]
pub enum AgentError {
    #[context(from = url::ParseError)]
    #[error("invalid HTTP origin syntax")]
    Url,
    #[error("expected an HTTP(S) origin without credentials, path, query or fragment")]
    Origin,
    #[context(from = ClientUtilsError)]
    #[error("agent HTTP request failed")]
    Http,
    #[error("unexpected HTTP status {0}")]
    Status(u16),
    #[error("unexpected HTTP content type")]
    ContentType,
    #[context(from = tokio::time::error::Elapsed)]
    #[error("agent operation timed out")]
    Timeout,
    #[context(from = serde_json::Error)]
    #[error("invalid node data")]
    Json,
    #[context]
    #[error("cannot encode a complete node report within the size limit")]
    Encode,
    #[error("node watch ended")]
    Eof,
    #[context(from = std::str::Utf8Error)]
    #[error("invalid node event encoding")]
    Encoding,
    #[error("node left ready state")]
    NotReady,
    #[error("invalid node event framing")]
    Frame,
    #[error("inconsistent node state")]
    State,
    #[error("node data exceeds the size limit")]
    Limit,
}

impl std::fmt::Debug for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl Diagnostic for AgentError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Url(_) | Self::Origin => reason!("agent.invalid_origin"),
            Self::Http(_) => find_source::<ClientUtilsError>(self)
                .map(ClientUtilsError::reason)
                .unwrap_or_else(|| reason!("agent.http")),
            Self::Status(status) => reason!("agent.status", status = *status),
            Self::ContentType => reason!("agent.content_type"),
            Self::Timeout(_) => reason!("agent.timeout"),
            Self::Json(_) => reason!("agent.invalid_json"),
            Self::Eof => reason!("agent.watch_ended"),
            Self::NotReady => reason!("agent.not_ready"),
            Self::Encoding(_) | Self::Frame => reason!("agent.invalid_frame"),
            Self::State => reason!("agent.inconsistent_state"),
            Self::Limit | Self::Encode(_) => reason!("agent.data_limit"),
        })
    }
}
