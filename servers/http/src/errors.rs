use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use thiserror::Error;

use mp4_adapter::errors::Mp4AdapterError;
use server_utils::{auth::AuthError, params::ParamError};
use stream_center::errors::StreamCenterError;
use webrtc_signaling::WebRtcSignalingError;

use crate::sessions::{
    cmaf::errors::CmafIngestSessionError, cmaf_packager::errors::CmafPackagerError,
    httpflv::errors::HttpFlvSessionError, httpfmp4::errors::HttpFmp4SessionError,
};

#[derive(Error, Debug)]
pub enum HttpServerError {
    #[error("HTTP server error: {0}")]
    InternalError(String),
    #[error("HTTP request failed ({0})")]
    Request(StatusCode),
    #[error("authentication required")]
    Unauthorized(HeaderValue),
    #[error("signaling outcome unknown")]
    OutcomeUnknown,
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
            Center(
                StreamCenterError::Busy
                | StreamCenterError::Closed
                | StreamCenterError::Delivery(_),
            ) => StatusCode::SERVICE_UNAVAILABLE,
            Center(StreamCenterError::InvalidLayer(_)) => StatusCode::BAD_REQUEST,
            NoCompatibleTracks | Center(StreamCenterError::TrackUnavailable) => {
                StatusCode::NOT_ACCEPTABLE
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
        .into()
    }
}

impl From<HttpFmp4SessionError> for HttpServerError {
    fn from(value: HttpFmp4SessionError) -> Self {
        use HttpFmp4SessionError as E;
        match value {
            E::Forbidden => StatusCode::FORBIDDEN,
            E::StreamCenterError(StreamCenterError::StreamNotFound(_)) => StatusCode::NOT_FOUND,
            E::StreamCenterError(
                StreamCenterError::Busy
                | StreamCenterError::Closed
                | StreamCenterError::Delivery(_),
            )
            | E::LookaheadOverflow
            | E::InitTimeout => StatusCode::SERVICE_UNAVAILABLE,
            E::StreamCenterError(StreamCenterError::InvalidLayer(_)) => StatusCode::BAD_REQUEST,
            E::NoCompatibleTracks
            | E::StreamCenterError(StreamCenterError::TrackUnavailable)
            | E::Mp4AdapterError(
                Mp4AdapterError::UnsupportedCodec(_) | Mp4AdapterError::NoSupportedTracks,
            ) => StatusCode::NOT_ACCEPTABLE,
            E::StreamCenterError(StreamCenterError::RequestTooLarge) => {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            E::Mp4AdapterError(_) | E::Io(_) | E::StreamCenterError(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
        .into()
    }
}

impl From<CmafIngestSessionError> for HttpServerError {
    fn from(value: CmafIngestSessionError) -> Self {
        use CmafIngestSessionError as E;
        match value {
            E::Forbidden => StatusCode::FORBIDDEN,
            E::StreamCenterError(StreamCenterError::DuplicateStream(_)) => StatusCode::CONFLICT,
            E::StreamCenterError(
                StreamCenterError::Busy
                | StreamCenterError::Closed
                | StreamCenterError::Delivery(_),
            )
            | E::PublishClosed(_) => StatusCode::SERVICE_UNAVAILABLE,
            E::InvalidStream(_) | E::Mp4AdapterError(_) | E::BodyRead(_) => StatusCode::BAD_REQUEST,
            E::StreamCenterError(StreamCenterError::RequestTooLarge) | E::FrameTooLarge(_) => {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            E::InitTimeout | E::ReadIdleTimeout => StatusCode::REQUEST_TIMEOUT,
            E::Io(_) | E::StreamCenterError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
        .into()
    }
}

impl From<CmafPackagerError> for HttpServerError {
    fn from(value: CmafPackagerError) -> Self {
        use CmafPackagerError as E;
        match value {
            E::Forbidden => StatusCode::FORBIDDEN,
            E::StreamCenterError(
                StreamCenterError::StreamNotFound(_) | StreamCenterError::InvalidLayer(_),
            )
            | E::NotFound => StatusCode::NOT_FOUND,
            E::StreamCenterError(
                StreamCenterError::Busy
                | StreamCenterError::Closed
                | StreamCenterError::Delivery(_),
            )
            | E::LookaheadOverflow
            | E::InitTimeout
            | E::BlockTimeout => StatusCode::SERVICE_UNAVAILABLE,
            E::BadRequest(_) => StatusCode::BAD_REQUEST,
            E::NoCompatibleTracks
            | E::StreamCenterError(StreamCenterError::TrackUnavailable)
            | E::Mp4AdapterError(
                Mp4AdapterError::UnsupportedCodec(_) | Mp4AdapterError::NoSupportedTracks,
            ) => StatusCode::NOT_ACCEPTABLE,
            E::StreamCenterError(StreamCenterError::RequestTooLarge) => {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            E::Mp4AdapterError(_) | E::StreamCenterError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
        .into()
    }
}

impl From<WebRtcSignalingError> for HttpServerError {
    fn from(error: WebRtcSignalingError) -> Self {
        match error {
            WebRtcSignalingError::OutcomeUnknown => Self::OutcomeUnknown,
            other => Self::Request(signaling_status(&other)),
        }
    }
}

pub(crate) fn signaling_status(error: &WebRtcSignalingError) -> StatusCode {
    match error {
        WebRtcSignalingError::Forbidden => StatusCode::FORBIDDEN,
        WebRtcSignalingError::BadRequest(_) => StatusCode::BAD_REQUEST,
        WebRtcSignalingError::NotFound(_) => StatusCode::NOT_FOUND,
        WebRtcSignalingError::Conflict(_) => StatusCode::CONFLICT,
        WebRtcSignalingError::PreconditionFailed(_) => StatusCode::PRECONDITION_FAILED,
        WebRtcSignalingError::PreconditionRequired(_) => StatusCode::PRECONDITION_REQUIRED,
        WebRtcSignalingError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        WebRtcSignalingError::OutcomeUnknown => StatusCode::SERVICE_UNAVAILABLE,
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
            Self::OutcomeUnknown => (
                StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(serde_json::json!({"code": "outcome_unknown"})),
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

    #[tokio::test]
    async fn unknown_mutation_outcome_has_a_distinct_retry_signal() {
        let response = HttpServerError::from(WebRtcSignalingError::OutcomeUnknown).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
            "outcome_unknown"
        );
    }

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

    #[test]
    fn pull_and_push_status_mappings_distinguish_codec_budget_and_internal_errors() {
        assert_eq!(
            HttpServerError::from(HttpFmp4SessionError::Mp4AdapterError(
                Mp4AdapterError::UnsupportedCodec("pcm".into())
            ))
            .into_response()
            .status(),
            StatusCode::NOT_ACCEPTABLE
        );
        assert_eq!(
            HttpServerError::from(HttpFmp4SessionError::Mp4AdapterError(
                Mp4AdapterError::InvalidFragment("internal".into())
            ))
            .into_response()
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            HttpServerError::from(HttpFmp4SessionError::LookaheadOverflow)
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            HttpServerError::from(CmafPackagerError::Mp4AdapterError(
                Mp4AdapterError::UnsupportedCodec("pcm".into())
            ))
            .into_response()
            .status(),
            StatusCode::NOT_ACCEPTABLE
        );
        assert_eq!(
            HttpServerError::from(CmafPackagerError::Mp4AdapterError(
                Mp4AdapterError::InvalidFragment("internal".into())
            ))
            .into_response()
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            HttpServerError::from(CmafPackagerError::LookaheadOverflow)
                .into_response()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            HttpServerError::from(CmafIngestSessionError::FrameTooLarge(1_000_000))
                .into_response()
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }
}
