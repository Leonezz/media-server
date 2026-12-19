pub mod matrix;
pub mod pipe;
pub mod pull;
pub mod push;
pub mod turn;

use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, log_failure};

async fn with_ctrl_c<T>(cancel: &CancellationToken, work: impl Future<Output = T>) -> T {
    with_signal(cancel, work, tokio::signal::ctrl_c()).await
}

// Keep the listener scoped to this command. Signal delivery initiates
// cancellation but the pipeline still owns teardown and the final result.
async fn with_signal<T>(
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
    signal: impl Future<Output = std::io::Result<()>>,
) -> T {
    tokio::pin!(work);
    tokio::select! {
        biased;
        result = &mut work => return result,
        signal = signal => match signal {
            Ok(()) => cancel.cancel(),
            Err(error) => log_failure!(
                WARN, "client.ctrl_c", &error, error.diagnostic_or("client.signal"),
                "Ctrl-C listener unavailable, continuing without signal cancellation"
            ),
        }
    }
    work.await
}

fn reject_tap_out(
    global: &crate::cli::GlobalOpts,
    command: &str,
) -> crate::errors::ClientResult<()> {
    if global.tap_out.is_some() {
        return Err(crate::errors::ClientError::InvalidArgument(format!(
            "--tap-out is not supported by {command}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ctrl_c_waits_for_teardown_and_listener_failure_keeps_work_running() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let cancel = CancellationToken::new();
        let work = async {
            cancel.cancelled().await;
            "cleaned up"
        };
        assert_eq!(
            with_signal(&cancel, work, async { Ok(()) }).await,
            "cleaned up"
        );
        assert!(logs.contents().is_empty());

        let cancel = CancellationToken::new();
        let work = async {
            tokio::task::yield_now().await;
            assert!(!cancel.is_cancelled());
            42
        };
        let failed = async {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "PRIVATE_SIGNAL",
            ))
        };
        assert_eq!(with_signal(&cancel, work, failed).await, 42);
        let output = logs.contents();
        assert_eq!(output.matches("client.ctrl_c").count(), 1, "{output}");
        assert!(output.contains("io.permission_denied") && !output.contains("PRIVATE_"));
    }
}
