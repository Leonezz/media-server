use std::process::ExitCode;

use time::macros::format_description;
use tracing_appender::rolling::Rotation;
use tracing_subscriber::{
    EnvFilter, fmt::time::LocalTime, layer::SubscriberExt, util::SubscriberInitExt,
};

mod signal;

#[tokio::main]
async fn main() -> ExitCode {
    let writer = match tracing_appender::rolling::Builder::new()
        .filename_prefix("turn_server")
        .rotation(Rotation::HOURLY)
        .build("./logs/turn")
    {
        Ok(writer) => writer,
        Err(error) => {
            use yams_diagnostics::{Diagnostic, find_source, reason};
            let reason = find_source::<std::io::Error>(&error)
                .and_then(Diagnostic::diagnostic)
                .unwrap_or_else(|| reason!("turn.log_writer"));
            eprintln!("turn_server log initialization failed: {}", reason.code());
            return ExitCode::FAILURE;
        }
    };
    let (nonblocking_writer, _guard) = tracing_appender::non_blocking(writer);

    let registry = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_timer(LocalTime::new(format_description!(
                    "[hour]:[minute]:[second]"
                )))
                .with_file(true)
                .with_line_number(true)
                .compact()
                .with_ansi(false)
                .with_writer(nonblocking_writer),
        )
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("debug,tokio=trace,runtime=trace")),
        );

    registry.init();
    signal::run("turn_server", turn_server::app_run).await
}
