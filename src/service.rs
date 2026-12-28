use std::{error::Error, io, process::ExitCode};

use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, DiagnosticReport, log_failure};

/// The binary owns signals. Even a failed signal registration must cancel and
/// drain the service before control leaves the runtime.
pub async fn run<F, E>(name: &'static str, serve: impl FnOnce(CancellationToken) -> F) -> ExitCode
where
    F: Future<Output = Result<(), E>>,
    E: Error + Diagnostic + 'static,
{
    match run_until(name, serve, crate::shutdown::signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Service(error)) => {
            let report =
                DiagnosticReport::capture(&error).with_fallback(error.diagnostic_or("server.run"));
            tracing::error!(operation = "server.run", service = name,
                code = report.code(), truncated = report.truncated(), error = %report,
                "Server terminated unexpectedly");
            crate::logger::stderr(format_args!("{name} failed: {report}"));
            ExitCode::FAILURE
        }
        Err(Failure::Signal(error)) => {
            let reason = error.diagnostic_or("server.signal");
            tracing::error!(
                operation = "server.signal",
                service = name,
                code = reason.code(),
                "Could not receive stop signal"
            );
            crate::logger::stderr(format_args!("{name} stop signal failed: {}", reason.code()));
            ExitCode::FAILURE
        }
    }
}

enum Failure<E> {
    Service(E),
    Signal(io::Error),
}

async fn run_until<F, E>(
    name: &'static str,
    serve: impl FnOnce(CancellationToken) -> F,
    stop: impl Future<Output = io::Result<()>>,
) -> Result<(), Failure<E>>
where
    F: Future<Output = Result<(), E>>,
    E: Error + Diagnostic + 'static,
{
    let shutdown = CancellationToken::new();
    let run = serve(shutdown.clone());
    tokio::pin!(run);
    let signal = tokio::select! {
        // Register the host's signal handlers before a service can announce readiness.
        biased;
        signal = stop => signal,
        result = &mut run => return result.map_err(Failure::Service),
    };
    shutdown.cancel();
    let result = run.await;
    if let Err(error) = signal {
        if let Err(secondary) = result {
            log_failure!(
                WARN,
                "server.drain",
                &secondary,
                secondary.diagnostic_or("server.drain"),
                "Service also failed during shutdown",
                service = name
            );
        }
        return Err(Failure::Signal(error));
    }
    result.map_err(Failure::Service)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn stop_is_armed_before_the_service_can_become_ready() {
        let armed = Cell::new(false);
        let stop = async {
            armed.set(true);
            std::future::pending().await
        };
        let serve = |_| async {
            assert!(armed.get());
            Ok::<_, io::Error>(())
        };
        assert!(run_until("test", serve, stop).await.is_ok());
    }

    #[tokio::test]
    async fn stop_drains_the_service_and_preserves_the_first_failure() {
        let drained = Cell::new(false);
        let serve = |stop: CancellationToken| async {
            stop.cancelled_owned().await;
            drained.set(true);
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        };
        let result = run_until("test", serve, async {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await;
        assert!(drained.get());
        assert!(
            matches!(result, Err(Failure::Signal(e)) if e.kind() == io::ErrorKind::PermissionDenied)
        );
        let result = run_until("test", serve, async { Ok(()) }).await;
        assert!(
            matches!(result, Err(Failure::Service(e)) if e.kind() == io::ErrorKind::BrokenPipe)
        );
    }
}
