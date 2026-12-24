use thiserror::Error;
use yams_diagnostics::{
    ContextError, Diagnostic, DiagnosticReport, Reason, find_source, frame, reason, with_context,
};

#[with_context]
#[derive(Debug, Error)]
pub enum AppError {
    #[error("invalid {field} ({origin}): {reason}")]
    InvalidConfig {
        field: String,
        origin: &'static str,
        reason: &'static str,
        source: Option<ContextError>,
    },
    #[context]
    #[error("cannot read configuration file")]
    ReadConfig,
    #[error("{name} failed")]
    Service {
        name: &'static str,
        source: ContextError,
    },
    #[error("{0} exited unexpectedly")]
    UnexpectedExit(&'static str),
    #[context(from = tokio::task::JoinError)]
    #[error("service task failed")]
    Task,
    #[context]
    #[error("shutdown signal failed")]
    Signal,
    #[context]
    #[error("timed out shutting down services")]
    ShutdownTimeout,
}

impl AppError {
    /// A supervised relay logs worker and release failures as they happen.
    /// Its first failure still determines the process outcome at shutdown.
    pub fn already_reported(&self) -> bool {
        matches!(self, Self::Service { source, .. } if find_source::<stream_relay::ServiceError>(source).is_some())
    }

    #[track_caller]
    pub(crate) fn service(
        name: &'static str,
        stage: &'static str,
        source: impl std::error::Error + Diagnostic + Send + Sync + 'static,
    ) -> Self {
        let reason = source.diagnostic();
        Self::Service {
            name,
            source: ContextError::with_frame(
                source,
                frame!("server.service", service = name, stage).with_reason(reason),
            ),
        }
    }

    pub fn reason(&self) -> Reason {
        if let Some(reason) = find_source::<std::io::Error>(self).and_then(Diagnostic::diagnostic) {
            return reason;
        }
        match self {
            Self::InvalidConfig {
                source: Some(source),
                ..
            } => source.diagnostic_or("server.invalid_config"),
            Self::InvalidConfig { source: None, .. } => reason!("server.invalid_config"),
            Self::ReadConfig(_) => reason!("server.read_config"),
            Self::Service { source, .. } => source.diagnostic_or("server.service"),
            Self::UnexpectedExit(name) => reason!("server.unexpected_exit", service = *name),
            Self::Task(_) => match find_source::<tokio::task::JoinError>(self) {
                Some(error) if error.is_cancelled() => reason!("task.cancelled"),
                Some(_) => reason!("task.panicked"),
                None => reason!("task.failure"),
            },
            Self::Signal(_) => reason!("server.signal"),
            Self::ShutdownTimeout(_) => reason!("server.shutdown_timeout"),
        }
    }

    /// Command-line text never formats an arbitrary service error or panic payload.
    pub fn public_message(&self) -> String {
        match self {
            Self::InvalidConfig { source: None, .. } => self.to_string(),
            _ => format!(
                "{} ({})",
                self,
                DiagnosticReport::capture(self).with_fallback(self.reason())
            ),
        }
    }
}

pub type AppResult<T> = Result<T, AppError>;
