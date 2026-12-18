use std::io;

use thiserror::Error;
use yams_diagnostics::{Reason, reason, with_context};

use crate::dial::DialStage;

#[with_context]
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
    #[context]
    #[error("invalid TLS server name")]
    ServerName,
    #[context]
    #[error("TLS initialization failed")]
    TlsInit,
    #[context]
    #[error("TLS handshake failed")]
    TlsHandshake,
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

impl ClientUtilsError {
    pub fn reason(&self) -> Reason {
        let stage = |value: &DialStage| match value {
            DialStage::Resolve => "resolve",
            DialStage::Connect => "connect",
            DialStage::Configure => "configure",
            DialStage::Tls => "tls",
            DialStage::Protocol => "protocol",
        };
        match self {
            Self::Io(_) => reason!("client.io"),
            Self::InvalidUrl(_) | Self::UrlParse(_) => reason!("client.invalid_url"),
            Self::Tls(_) | Self::TlsInit(_) | Self::TlsHandshake(_) | Self::ServerName(_) => {
                reason!("client.tls")
            }
            Self::HttpProtocol(_) => reason!("http.protocol"),
            Self::HttpStatus { status, .. } => reason!("http.status", status = *status),
            Self::RedirectLimitExceeded(limit) => reason!("http.redirect_limit", limit = *limit),
            Self::AuthChallenge(_) => reason!("http.auth_challenge"),
            #[cfg(feature = "media-sink")]
            Self::Delivery(_) => reason!("client.delivery"),
            #[cfg(feature = "media-sink")]
            Self::Limits(_) => reason!("client.invalid_budget"),
            Self::Cancelled => reason!("client.cancelled"),
            Self::DeliveryTimeout => reason!("client.delivery_timeout"),
            Self::SinkClosed => reason!("client.sink_closed"),
            Self::DialTimeout(at) => reason!("client.dial_timeout", stage = stage(at)),
            Self::Dial { stage: at, .. } => reason!("client.dial", stage = stage(at)),
        }
    }
}

pub type ClientUtilsResult<T> = Result<T, ClientUtilsError>;
