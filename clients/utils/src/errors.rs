use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientUtilsError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid url: {0}")]
    InvalidUrl(String),
    #[error("url parse error: {0}")]
    UrlParse(#[from] url::ParseError),
    #[error("tls error: {0}")]
    Tls(String),
    #[error("http protocol error: {0}")]
    HttpProtocol(String),
    #[error("unexpected http status {status}: {reason}")]
    HttpStatus { status: u16, reason: String },
    #[error("http redirect limit ({0}) exceeded")]
    RedirectLimitExceeded(usize),
    #[error("auth challenge error: {0}")]
    AuthChallenge(String),
    #[cfg(feature = "media-sink")]
    #[error("media delivery failed: {0}")]
    Delivery(#[from] media_core::delivery::DeliveryError),
    #[cfg(feature = "media-sink")]
    #[error("invalid media budget: {0}")]
    Limits(#[from] media_core::delivery::InvalidLimits),
    #[error("client session cancelled")]
    Cancelled,
    #[error("media sink stalled")]
    DeliveryTimeout,
    #[error("media sink closed")]
    SinkClosed,
    #[error("dial timed out during {0:?}")]
    DialTimeout(crate::dial::DialStage),
    #[error("dial failed during {stage:?}: {source}")]
    Dial {
        stage: crate::dial::DialStage,
        #[source]
        source: Box<Self>,
    },
}

pub type ClientUtilsResult<T> = Result<T, ClientUtilsError>;
