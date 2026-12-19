//! Host logging can fail before there is a subscriber to receive the error.
use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source, reason, with_context};

/// Last-resort diagnostics must never replace the exit status with a panic
/// when stderr has gone away. There is no other reliable sink at this boundary.
pub fn stderr(message: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "{message}");
}

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum LoggerError {
    #[context(from = tracing_appender::rolling::InitError)]
    #[error("cannot open log directory for writing")]
    Open,
    #[context(from = tracing::dispatcher::SetGlobalDefaultError)]
    #[error("global logger already installed")]
    Global,
    #[context(from = tracing_subscriber::util::TryInitError)]
    #[error("cannot initialize logging subscriber")]
    Subscriber,
    #[context(from = tracing_subscriber::filter::ParseError)]
    #[error("invalid --log-level, expected a tracing filter")]
    Filter,
}

impl LoggerError {
    pub fn public_message(&self) -> String {
        let reason = match self {
            Self::Open(_) => find_source::<std::io::Error>(self)
                .and_then(Diagnostic::diagnostic)
                .unwrap_or_else(|| reason!("logger.open")),
            Self::Global(_) => reason!("logger.already_installed"),
            Self::Subscriber(_) => reason!("logger.subscriber"),
            Self::Filter(_) => reason!("logger.filter"),
        };
        let report = DiagnosticReport::capture(self).with_fallback(reason);
        format!("{self} ({report})")
    }
}
