//! Both standalone cluster processes own their runtime, logging and shutdown.
use std::{error::Error, io, process::ExitCode};

use tokio_util::sync::CancellationToken;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

use crate::{logger, service};

pub async fn run<F, E>(name: &'static str, serve: impl FnOnce(CancellationToken) -> F) -> ExitCode
where
    F: Future<Output = Result<(), E>>,
    E: Error + yams_diagnostics::Diagnostic + 'static,
{
    let subscriber = tracing_subscriber::registry()
        .with(observability::env_filter_or(|| EnvFilter::new("info")))
        .with(tracing_subscriber::filter::filter_fn(
            observability::allow_transport_log,
        ))
        .with(
            tracing_subscriber::fmt::layer()
                .compact()
                .with_writer(io::stderr),
        );
    if let Err(error) = subscriber.try_init() {
        let error = logger::LoggerError::from(error);
        logger::stderr(format_args!(
            "{name} logging failed: {}",
            error.public_message()
        ));
        return ExitCode::FAILURE;
    }
    service::run(name, serve).await
}
