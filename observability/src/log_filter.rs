//! Log filter selection for binaries, before a subscriber is available.
use std::{env, io};

use tracing_subscriber::EnvFilter;
use yams_diagnostics::{ContextError, DiagnosticReport, reason};

/// Missing RUST_LOG uses the host default. Reject a malformed override as a
/// unit so a partially parsed directive cannot increase log verbosity.
/// EnvFilter's lossy parser would print the raw input to stderr.
#[track_caller]
pub fn env_filter_or(default: impl FnOnce() -> EnvFilter) -> EnvFilter {
    select(env::var("RUST_LOG"), default, io::stderr().lock())
}

#[track_caller]
fn select(
    value: Result<String, env::VarError>,
    default: impl FnOnce() -> EnvFilter,
    mut warning: impl io::Write,
) -> EnvFilter {
    let error = match value {
        Err(env::VarError::NotPresent) => return default(),
        Err(error) => ContextError::new(error),
        Ok(value) if value.is_empty() => return default(),
        Ok(value) => match EnvFilter::try_new(value) {
            Ok(filter) => return filter,
            Err(error) => ContextError::new(error),
        },
    };
    let report = DiagnosticReport::capture(&error).with_fallback(reason!("logger.filter"));
    // There is no other sink during logger initialization.
    let _ = writeln!(
        warning,
        "Invalid RUST_LOG, using the default log filter ({report})"
    );
    default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_overrides_warn_once_without_echo_or_partial_application() {
        let default = || EnvFilter::new("info");
        let mut warnings = Vec::new();
        let absent = select(Err(env::VarError::NotPresent), default, &mut warnings);
        assert_eq!(absent.to_string(), "info");
        let empty = select(Ok(String::new()), default, &mut warnings);
        assert_eq!(empty.to_string(), "info");
        let valid = select(Ok("debug".into()), default, &mut warnings);
        assert_eq!(valid.to_string(), "debug");
        assert!(warnings.is_empty());

        for value in [
            Ok("trace,example=PRIVATE_FILTER".into()),
            Err(env::VarError::NotUnicode("PRIVATE_VALUE".into())),
        ] {
            let chosen = select(value, default, &mut warnings);
            assert_eq!(chosen.to_string(), "info");
            let output = std::str::from_utf8(&warnings).unwrap();
            assert_eq!(output.matches("logger.filter").count(), 1, "{output}");
            assert!(!output.contains("PRIVATE_"), "{output}");
            warnings.clear();
        }

        let (read, write) = io::pipe().unwrap();
        drop(read);
        let chosen = select(Ok("example=PRIVATE_FILTER".into()), default, write);
        assert_eq!(chosen.to_string(), "info");
    }
}
