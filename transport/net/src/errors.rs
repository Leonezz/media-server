use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use crate::dial::DialStage;

#[with_context]
#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("I/O failed: {0}")]
    Io(#[from] io::Error),
    #[context]
    #[error("invalid TLS server name")]
    ServerName,
    #[context]
    #[error("TLS initialization failed")]
    TlsInit,
    #[error(
        "system TLS root certificate store is empty (load_errors={load_errors}, rejected={rejected})"
    )]
    EmptySystemRootStore { load_errors: usize, rejected: usize },
    #[context]
    #[error("TLS handshake failed")]
    TlsHandshake,
    #[error("timeout must be positive and within representable clock range")]
    InvalidTimeout,
    #[error("dial timed out during {0:?}")]
    DialTimeout(crate::dial::DialStage),
    #[error("dial failed during {stage:?}: {source}")]
    Dial {
        stage: crate::dial::DialStage,
        #[source]
        source: Box<Self>,
    },
}

impl NetworkError {
    pub fn reason(&self) -> Reason {
        let stage = |value: &DialStage| match value {
            DialStage::Resolve => "resolve",
            DialStage::Connect => "connect",
            DialStage::Configure => "configure",
            DialStage::Tls => "tls",
            DialStage::Protocol => "protocol",
        };
        match self {
            Self::Io(error) => error.diagnostic_or("client.io"),
            Self::InvalidTimeout => reason!("client.invalid_timeout"),
            Self::TlsInit(_) | Self::TlsHandshake(_) | Self::ServerName(_) => {
                reason!("client.tls")
            }
            Self::EmptySystemRootStore {
                load_errors,
                rejected,
            } => reason!(
                "client.system_roots_empty",
                load_errors = *load_errors,
                rejected = *rejected
            ),
            Self::DialTimeout(at) => reason!("client.dial_timeout", stage = stage(at)),
            Self::Dial { stage: at, .. } => reason!("client.dial", stage = stage(at)),
        }
    }
}

impl Diagnostic for NetworkError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(self.reason())
    }
}

pub type NetworkResult<T> = Result<T, NetworkError>;
