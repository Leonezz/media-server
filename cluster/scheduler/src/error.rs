use axum::{
    Json,
    extract::rejection::{JsonRejection, PathRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use yams_diagnostics::{Reason, find_source, log_failure, with_context};

pub(crate) type SchedulerResult<T> = Result<T, SchedulerError>;

#[with_context]
#[derive(thiserror::Error)]
pub(crate) enum SchedulerError {
    #[context(from = JsonRejection)]
    #[error("scheduler JSON rejected")]
    Json,
    #[context(from = PathRejection)]
    #[error("invalid node instance")]
    Instance,
    #[context(from = tokio::time::error::Elapsed)]
    #[error("scheduler request timed out")]
    Timeout,
    #[error("invalid scheduler request")]
    InvalidRequest,
    #[error("scheduler is at capacity")]
    Busy,
    #[error("node instance already belongs to another address")]
    AddressConflict,
    #[error("protocol does not support the requested action")]
    UnsupportedProtocol,
    #[error("a publication already occupies this name")]
    PublicationConflict,
    #[error("no node supports the requested action")]
    NoEligibleNode,
    #[error("stream not found")]
    StreamNotFound,
    #[error("no ready publication for this stream")]
    StreamNotReady,
}

// Extractor errors may contain arbitrary input. Never echo their messages.
impl std::fmt::Debug for SchedulerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl IntoResponse for SchedulerError {
    fn into_response(self) -> Response {
        #[derive(Serialize)]
        struct Rejection {
            code: &'static str,
        }
        let (status, code) = match &self {
            Self::Json(source)
                if find_source::<JsonRejection>(source)
                    .is_some_and(|e| e.status() == StatusCode::PAYLOAD_TOO_LARGE) =>
            {
                (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
            }
            Self::Json(_) | Self::Instance(_) | Self::InvalidRequest => {
                (StatusCode::BAD_REQUEST, "invalid_request")
            }
            Self::Timeout(_) => (StatusCode::REQUEST_TIMEOUT, "request_timeout"),
            Self::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
            Self::AddressConflict => (StatusCode::CONFLICT, "address_conflict"),
            Self::UnsupportedProtocol => (StatusCode::UNPROCESSABLE_ENTITY, "unsupported_protocol"),
            Self::PublicationConflict => (StatusCode::CONFLICT, "publication_conflict"),
            Self::NoEligibleNode => (StatusCode::SERVICE_UNAVAILABLE, "no_eligible_node"),
            Self::StreamNotFound => (StatusCode::NOT_FOUND, "stream_not_found"),
            Self::StreamNotReady => (StatusCode::SERVICE_UNAVAILABLE, "stream_not_ready"),
        };
        log_failure!(
            DEBUG,
            "scheduler.request",
            &self,
            Reason::new(code),
            "Scheduler request rejected",
            status = status.as_u16()
        );
        (status, Json(Rejection { code })).into_response()
    }
}
