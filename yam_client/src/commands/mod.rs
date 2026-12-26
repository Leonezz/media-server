pub mod matrix;
pub mod pipe;
pub mod pull;
pub mod push;
pub mod turn;

use std::io;

use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{
    cli::OutputFormat,
    errors::{ClientError, ClientResult},
};

// The media stream owns stdout when it is a pipeline output. Keep reports
// intact under one lock and surface flush failures before the command exits.
fn emit_report(
    command: &'static str,
    media_stdout: bool,
    format: OutputFormat,
    report: &impl serde::Serialize,
    text: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> ClientResult<()> {
    let json = match format {
        OutputFormat::Json => Some(
            serde_json::to_string_pretty(report).ctx(ClientError::ReportJson, |_| {
                frame!("client.encode_report", command)
            })?,
        ),
        OutputFormat::Text => None,
    };
    let render = |writer: &mut dyn io::Write| match json {
        Some(json) => writeln!(writer, "{json}"),
        None => text(writer),
    };
    if media_stdout {
        write_report(&mut io::stderr().lock(), command, "stderr", render)
    } else {
        write_report(&mut io::stdout().lock(), command, "stdout", render)
    }
}

fn write_report(
    writer: &mut dyn io::Write,
    command: &'static str,
    stream: &'static str,
    render: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> ClientResult<()> {
    render(writer).ctx(ClientError::ReportWrite, |e| {
        frame!("client.write_report", command, stream).with_reason(e.diagnostic())
    })?;
    writer.flush().ctx(ClientError::ReportFlush, |e| {
        frame!("client.flush_report", command, stream).with_reason(e.diagnostic())
    })
}

fn finish_report(outcome: ClientResult<()>, output: ClientResult<()>) -> ClientResult<()> {
    if let (Err(_), Err(secondary)) = (&outcome, &output) {
        log_failure!(
            WARN,
            "client.report",
            secondary,
            secondary.reason(),
            "Could not emit the failed command's report"
        );
    }
    outcome.and(output)
}

fn format_optional_bytes(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |v| v.to_string())
}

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

fn reject_tap_out(global: &crate::cli::GlobalOpts, command: &str) -> ClientResult<()> {
    if global.tap_out.is_some() {
        return Err(ClientError::InvalidArgument(format!(
            "--tap-out is not supported by {command}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BrokenWriter {
        fail_on_flush: bool,
    }

    impl io::Write for BrokenWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.fail_on_flush {
                return Ok(data.len());
            }
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "PRIVATE_PIPE"))
        }
        fn flush(&mut self) -> io::Result<()> {
            assert!(self.fail_on_flush, "must stop at the first error");
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "PRIVATE_FILE",
            ))
        }
    }

    #[test]
    fn report_io_preserves_the_first_failure_and_logs_only_secondary_errors() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let output = |fail_on_flush| {
            write_report(
                &mut BrokenWriter { fail_on_flush },
                "pull",
                if fail_on_flush { "stderr" } else { "stdout" },
                |writer| writeln!(writer, "PRIVATE_REPORT"),
            )
        };
        let err = finish_report(Ok(()), output(false)).unwrap_err();
        assert!(matches!(err, ClientError::ReportWrite(_)));
        assert_eq!(
            yams_diagnostics::find_source::<io::Error>(&err)
                .unwrap()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        let message = err.public_message();
        for field in [
            "io.broken_pipe",
            "client.write_report",
            "command=pull",
            "stream=stdout",
        ] {
            assert!(message.contains(field), "{message}");
        }
        assert!(!message.contains("PRIVATE"));
        assert!(matches!(output(true), Err(ClientError::ReportFlush(_))));
        assert!(logs.contents().is_empty());

        let failed = Err(ClientError::AssertionFailed(vec![
            "PRIVATE_ASSERTION".into(),
        ]));
        assert!(matches!(
            finish_report(failed, output(true)),
            Err(ClientError::AssertionFailed(_))
        ));
        let logged = logs.contents();
        assert_eq!(logged.matches("client.report").count(), 1, "{logged}");
        for field in [
            "io.permission_denied",
            "client.flush_report",
            "command=pull",
            "stream=stderr",
        ] {
            assert!(logged.contains(field), "{logged}");
        }
        assert!(!logged.contains("PRIVATE"));
        assert!(matches!(
            finish_report(Err(ClientError::MatrixFailed(2)), Ok(())),
            Err(ClientError::MatrixFailed(2))
        ));
        assert_eq!(logs.contents(), logged);
    }

    #[tokio::test]
    async fn ctrl_c_waits_for_teardown_and_listener_failure_keeps_work_running() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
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
