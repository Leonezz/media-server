use thiserror::Error;
use yams_diagnostics::{DiagnosticReport, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum AppError {
    #[context]
    #[error("could not initialize STUN client logging")]
    Logger,
    #[context]
    #[error("could not write STUN result")]
    Report,
    #[context(from = utils::net::protocol::ParseProtocolError)]
    #[error("unknown STUN transport")]
    UnknownProtocol,
    #[error("STUN server must be a host and port")]
    InvalidServer,
    #[error("--ca-cert and --insecure cannot be combined")]
    ConflictingTlsOptions,
    #[context]
    #[error("invalid --ca-cert")]
    Certificate,
    #[context]
    #[error("could not resolve the STUN server")]
    Resolve,
    #[error("the STUN server resolved to no addresses")]
    NoAddresses,
    #[context]
    #[error("could not construct a STUN binding request")]
    BuildRequest,
    #[context]
    #[error("all STUN binding attempts failed")]
    Request,
    #[context]
    #[error("invalid STUN binding response attribute")]
    Attribute,
    #[error("STUN response has no mapped address")]
    MissingMapping,
    #[error("STUN server rejected binding with code {0}")]
    Rejected(u16),
    #[error("STUN error response has no error code")]
    MissingCode,
    #[error("unexpected STUN response class")]
    UnexpectedResponse,
    #[context]
    #[error("STUN stop signal failed")]
    Signal,
}

impl AppError {
    pub fn reason(&self) -> Reason {
        match self {
            Self::Logger(_) => reason!("logger.subscriber"),
            Self::Report(_) => reason!("stun.report"),
            Self::UnknownProtocol(_) => reason!("stun.protocol"),
            Self::InvalidServer => reason!("stun.server"),
            Self::ConflictingTlsOptions => reason!("stun.tls_conflict"),
            Self::Certificate(_) => reason!("stun.ca_certificate"),
            Self::Resolve(_) => reason!("stun.resolve"),
            Self::NoAddresses => reason!("stun.no_addresses"),
            Self::BuildRequest(_) => reason!("stun.build"),
            Self::Request(_) => reason!("stun.request"),
            Self::Attribute(_) => reason!("stun.attribute"),
            Self::MissingMapping => reason!("stun.missing_mapping"),
            Self::Rejected(code) => reason!("stun.rejected", status = *code),
            Self::MissingCode => reason!("stun.missing_code"),
            Self::UnexpectedResponse => reason!("stun.unexpected_response"),
            Self::Signal(_) => reason!("stun.signal"),
        }
    }

    pub fn public_message(&self) -> String {
        let report = DiagnosticReport::capture(self).with_fallback(self.reason());
        format!("{self} ({report})")
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use utils::net::protocol::{ParseProtocolError, Protocol};

    use super::*;

    #[test]
    fn unknown_transport_keeps_the_parse_source_without_storing_the_argument() {
        let error = AppError::from("private-value".parse::<Protocol>().unwrap_err());
        assert!(matches!(error, AppError::UnknownProtocol(_)));
        assert!(yams_diagnostics::find_source::<ParseProtocolError>(&error).is_some());
        let message = error.public_message();
        assert!(message.contains("stun.protocol"), "{message}");
        assert!(!format!("{error:?} {message}").contains("private-value"));
    }
}
