use std::{io, process};

use clap::Parser;
use tracing_subscriber::{
    EnvFilter, filter::filter_fn, fmt, layer::SubscriberExt, util::SubscriberInitExt,
};
use yams_diagnostics::{Diagnostic, DiagnosticReport};

use logger::LoggerError;

mod logger;

fn setup_logger(level: &str) -> Result<(), LoggerError> {
    let filter = EnvFilter::try_new(level)?;
    fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        // Avoid tracing's eprintln! fallback on a closed stderr pipe.
        .log_internal_errors(false)
        .finish()
        .with(filter_fn(observability::allow_transport_log))
        .try_init()?;
    Ok(())
}

fn main() {
    let cli = yam_client::cli::ClientCli::parse();
    if let Err(error) = setup_logger(&cli.global.log_level) {
        crate::logger::stderr(format_args!(
            "yam_client log initialization failed: {}",
            error.public_message()
        ));
        process::exit(if matches!(error, LoggerError::Filter(_)) {
            2
        } else {
            1
        });
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("yam-client-worker")
        .build()
        .unwrap_or_else(|error| {
            let report = DiagnosticReport::capture(&error)
                .with_fallback(error.diagnostic_or("client.runtime"));
            crate::logger::stderr(format_args!("failed to build client runtime ({report})"));
            process::exit(1);
        });

    if let Err(err) = runtime.block_on(yam_client::run(cli)) {
        crate::logger::stderr(format_args!("yam_client failed: {}", err.public_message()));
        process::exit(1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_filter_and_duplicate_subscriber_do_not_panic_or_echo_directives() {
        let error = setup_logger("target=PRIVATE").unwrap_err();
        assert!(matches!(error, LoggerError::Filter(_)));
        assert!(
            yams_diagnostics::find_source::<tracing_subscriber::filter::ParseError>(&error)
                .is_some()
        );
        assert!(error.public_message().contains("logger.filter"));
        assert!(!format!("{error:?} {}", error.public_message()).contains("PRIVATE"));

        // This binary test process owns its subscriber.
        setup_logger("info").unwrap();
        let duplicate = setup_logger("info").unwrap_err();
        assert!(matches!(duplicate, LoggerError::Subscriber(_)));
        assert!(
            yams_diagnostics::find_source::<tracing_subscriber::util::TryInitError>(&duplicate)
                .is_some()
        );
        let message = duplicate.public_message();
        assert!(
            message.contains("logger.subscriber") && message.contains("media_client.rs:"),
            "{message}"
        );
    }
}
