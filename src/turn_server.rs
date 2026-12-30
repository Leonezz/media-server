use std::process::ExitCode;

use time::macros::format_description;
use tracing_appender::rolling::Rotation;
use tracing_subscriber::{
    EnvFilter, fmt::time::LocalTime, layer::SubscriberExt, util::SubscriberInitExt,
};

use logger::LoggerError;

mod logger;
mod service;
mod shutdown;

#[tokio::main]
async fn main() -> ExitCode {
    let writer = match tracing_appender::rolling::Builder::new()
        .filename_prefix("turn_server")
        .rotation(Rotation::HOURLY)
        .build("./logs/turn")
    {
        Ok(writer) => writer,
        Err(error) => {
            let error = LoggerError::from(error);
            crate::logger::stderr(format_args!(
                "turn_server log initialization failed: {}",
                error.public_message()
            ));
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
                .with_writer(nonblocking_writer)
                .log_internal_errors(false),
        )
        .with(observability::env_filter_or(|| {
            EnvFilter::new("debug,tokio=trace,runtime=trace")
        }))
        .with(tracing_subscriber::filter::filter_fn(
            observability::allow_transport_log,
        ));

    if let Err(error) = registry.try_init() {
        let error = LoggerError::from(error);
        crate::logger::stderr(format_args!(
            "turn_server log initialization failed: {}",
            error.public_message()
        ));
        return ExitCode::FAILURE;
    }
    service::run("turn_server", turn_server::app_run).await
}
