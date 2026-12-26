use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, find_source, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum AppError {
    #[context(from = server_utils::tls::ServerTlsError, diagnostic)]
    #[error("invalid STUN TLS configuration")]
    Tls,
    #[context]
    #[error("could not bind STUN listener")]
    Bind,
    #[context]
    #[error("could not read STUN listener address")]
    LocalAddress,
    #[context]
    #[error("STUN listener failed")]
    Serve,
}

impl Diagnostic for AppError {
    fn diagnostic(&self) -> Option<Reason> {
        if let Some(io) = find_source::<std::io::Error>(self) {
            return io.diagnostic();
        }
        Some(match self {
            Self::Tls(err) => err.diagnostic_or("stun.tls"),
            Self::Bind(_) => reason!("stun.bind"),
            Self::LocalAddress(_) => reason!("stun.local_address"),
            Self::Serve(_) => reason!("stun.serve"),
        })
    }
}
