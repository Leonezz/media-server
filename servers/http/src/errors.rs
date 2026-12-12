use axum::{body::Body, response::IntoResponse};
use stream_center::errors::StreamCenterError;
use thiserror::Error;

use crate::sessions::httpflv::errors::HttpFlvSessionError;

#[derive(Error, Debug)]
pub enum HttpServerError {
    #[error("common http not found error: {0}")]
    NotFound(String),
    #[error("bad request error: {0}")]
    BadRequest(String),
    #[error("unauthorized: {reason}")]
    Unauthorized {
        reason: String,
        challenge: Option<String>,
    },
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("common http internal error: {0}")]
    InternalError(String),
    #[error("media service unavailable")]
    ServiceUnavailable,
    #[error("invalid request payload type: {0}")]
    InvalidRequestPayloadType(String),
}

pub type HttpServerResult<T> = Result<T, HttpServerError>;

impl From<HttpFlvSessionError> for HttpServerError {
    fn from(value: HttpFlvSessionError) -> Self {
        match value {
            HttpFlvSessionError::StreamCenterError(err) => match err {
                StreamCenterError::StreamNotFound(id) => Self::NotFound(format!(
                    "stream not found, app: {}, stream: {}",
                    id.app, id.stream_name
                )),
                StreamCenterError::Busy | StreamCenterError::Closed => Self::ServiceUnavailable,
                _ => Self::InternalError("internal error".to_string()),
            },
            _ => Self::InternalError("internal error".to_string()),
        }
    }
}

impl IntoResponse for HttpServerError {
    fn into_response(self) -> axum::response::Response {
        let response_builder = axum::response::Response::builder();
        match self {
            Self::BadRequest(body) => response_builder
                .status(axum::http::StatusCode::BAD_REQUEST)
                .body(Body::from(body))
                .unwrap(),
            Self::Unauthorized { reason, challenge } => {
                let mut builder = response_builder.status(axum::http::StatusCode::UNAUTHORIZED);
                if let Some(ch) = challenge {
                    builder = builder.header(axum::http::header::WWW_AUTHENTICATE, ch);
                }
                builder.body(Body::from(reason)).unwrap()
            }
            Self::Forbidden(body) => response_builder
                .status(axum::http::StatusCode::FORBIDDEN)
                .body(Body::from(body))
                .unwrap(),
            Self::InternalError(body) => response_builder
                .status(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
                .body(Body::from(body))
                .unwrap(),
            Self::ServiceUnavailable => response_builder
                .status(axum::http::StatusCode::SERVICE_UNAVAILABLE)
                .body(Body::from("media service unavailable"))
                .unwrap(),
            Self::NotFound(body) => response_builder
                .status(axum::http::StatusCode::NOT_FOUND)
                .body(Body::from(body))
                .unwrap(),
            Self::InvalidRequestPayloadType(body) => response_builder
                .status(axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE)
                .body(Body::from(body))
                .unwrap(),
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
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
}
