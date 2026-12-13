use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use server_utils::{auth::AuthError, params::ParamError};
use stream_center::errors::StreamCenterError;
use thiserror::Error;
use webrtc_signaling::WebRtcSignalingError;

use crate::sessions::httpflv::errors::HttpFlvSessionError;

#[derive(Error, Debug)]
pub enum HttpServerError {
    #[error("HTTP server error: {0}")]
    InternalError(String),
    #[error("HTTP request failed ({0})")]
    Request(StatusCode),
    #[error("authentication required")]
    Unauthorized(HeaderValue),
}

pub type HttpServerResult<T> = Result<T, HttpServerError>;

impl From<StatusCode> for HttpServerError {
    fn from(status: StatusCode) -> Self {
        Self::Request(status)
    }
}

impl From<AuthError> for HttpServerError {
    fn from(value: AuthError) -> Self {
        match value {
            AuthError::Unauthorized { challenge, .. } => {
                let mut challenge = HeaderValue::from_str(&challenge.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("Bearer"));
                challenge.set_sensitive(true);
                Self::Unauthorized(challenge)
            }
            AuthError::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into(),
            AuthError::Forbidden { .. } => StatusCode::FORBIDDEN.into(),
        }
    }
}

impl From<ParamError> for HttpServerError {
    fn from(_: ParamError) -> Self {
        StatusCode::BAD_REQUEST.into()
    }
}

impl From<HttpFlvSessionError> for HttpServerError {
    fn from(value: HttpFlvSessionError) -> Self {
        use HttpFlvSessionError::{NoCompatibleTracks, StreamCenterError as Center};
        match value {
            HttpFlvSessionError::Forbidden => StatusCode::FORBIDDEN,
            Center(StreamCenterError::StreamNotFound(_)) => StatusCode::NOT_FOUND,
            Center(StreamCenterError::Busy | StreamCenterError::Closed) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Center(StreamCenterError::InvalidLayer(_)) => StatusCode::BAD_REQUEST,
            NoCompatibleTracks | Center(StreamCenterError::TrackUnavailable) => {
                StatusCode::NOT_ACCEPTABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
        .into()
    }
}

pub(crate) fn signaling_status(error: WebRtcSignalingError) -> StatusCode {
    match error {
        WebRtcSignalingError::Forbidden => StatusCode::FORBIDDEN,
        WebRtcSignalingError::BadRequest(_) => StatusCode::BAD_REQUEST,
        WebRtcSignalingError::NotFound(_) => StatusCode::NOT_FOUND,
        WebRtcSignalingError::Conflict(_) => StatusCode::CONFLICT,
        WebRtcSignalingError::PreconditionFailed(_) => StatusCode::PRECONDITION_FAILED,
        WebRtcSignalingError::PreconditionRequired(_) => StatusCode::PRECONDITION_REQUIRED,
        WebRtcSignalingError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        WebRtcSignalingError::OutcomeUnknown => StatusCode::GATEWAY_TIMEOUT,
        WebRtcSignalingError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl IntoResponse for HttpServerError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized(challenge) => (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, challenge)],
            )
                .into_response(),
            Self::Request(status) => status.into_response(),
            Self::InternalError(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_center_is_not_reported_as_a_missing_stream() {
        for error in [StreamCenterError::Busy, StreamCenterError::Closed] {
            let error = HttpServerError::from(HttpFlvSessionError::from(error));
            assert_eq!(
                error.into_response().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
}
