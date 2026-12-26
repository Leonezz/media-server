use std::{
    process,
    sync::atomic::{AtomicUsize, Ordering},
};

use clap::Parser;
use time::macros::format_description;
use tracing::Dispatch;
use tracing_appender::rolling::Rotation;
use tracing_subscriber::fmt::time::LocalTime;

use observability::ObservabilityHub;
use yams_diagnostics::{Diagnostic, DiagnosticReport, log_failure};

use crate::logger::LoggerError;

mod logger;

fn main() {
    let config = yam_server::config::AppConfig::load(yam_server::cli::AppCli::parse())
        .and_then(|config| config.validate().map(|()| config))
        .unwrap_or_else(|err| {
            crate::logger::stderr(format_args!(
                "invalid configuration: {}",
                err.public_message()
            ));
            process::exit(1);
        });
    let worker_idx = AtomicUsize::new(0);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name_fn(move || {
            let id = worker_idx.fetch_add(1, Ordering::Relaxed);
            format!("yams-worker-{id}")
        })
        .build()
        .unwrap_or_else(|error| {
            let report = DiagnosticReport::capture(&error)
                .with_fallback(error.diagnostic_or("server.runtime"));
            crate::logger::stderr(format_args!(
                "failed to build the server runtime ({report})"
            ));
            process::exit(1);
        });

    let outcome = std::thread::scope(|scope| runtime.block_on(async_main(config, scope)));
    if outcome.is_err() {
        process::exit(1);
    }
}

async fn async_main<'scope>(
    config: yam_server::config::AppConfig,
    scope: &'scope std::thread::Scope<'scope, '_>,
) -> Result<(), ()> {
    let otlp = observability::OtlpRuntime::start(scope, config.otlp().clone())
        .await
        .map_err(|error| {
            let report =
                DiagnosticReport::capture(&error).with_fallback(error.diagnostic_or("otlp.start"));
            crate::logger::stderr(format_args!(
                "telemetry initialization failed: {error} ({report})"
            ));
        })?;
    if let Err(err) = setup_logger_with_observability(config.logger(), &otlp) {
        crate::logger::stderr(format_args!(
            "logger initialization failed: {}",
            err.public_message()
        ));
        if let Err(error) = otlp.shutdown().await {
            let report = DiagnosticReport::capture(&error)
                .with_fallback(error.diagnostic_or("otlp.shutdown"));
            crate::logger::stderr(format_args!(
                "telemetry rollback failed: {error} ({report})"
            ));
        }
        return Err(());
    }

    let obs_hub = ObservabilityHub::with_defaults();
    let outcome = yam_server::app_run_with_observability(config, obs_hub).await;
    if let Err(error) = &outcome {
        if !error.already_reported() {
            log_failure!(
                ERROR,
                "server.run",
                error,
                error.reason(),
                "Media server terminated unexpectedly"
            );
        }
        crate::logger::stderr(format_args!(
            "media server failed: {}",
            error.public_message()
        ));
    }
    if let Err(error) = otlp.shutdown().await {
        log_failure!(
            WARN,
            "server.telemetry_shutdown",
            &error,
            error.diagnostic_or("otlp.shutdown"),
            "Telemetry shutdown failed"
        );
    }
    outcome.map(|_| ()).map_err(|_| ())
}

fn setup_logger_with_observability(
    config: &yam_server::config::LoggerSection,
    _otlp: &observability::OtlpRuntime<'_>,
) -> Result<(), LoggerError> {
    use tracing_subscriber::{EnvFilter, Layer, filter::filter_fn, layer::SubscriberExt};
    let log_writer = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("yam.log")
        .build(&config.dir)?;
    let filter = EnvFilter::try_new(format!("{},hyper=off", config.level))?;
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_timer(LocalTime::new(format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second] [unix_timestamp]"
        )))
        .compact()
        .with_ansi(true)
        .with_file(true)
        .with_line_number(true)
        .with_thread_ids(false)
        .with_target(false)
        .with_writer(log_writer)
        .log_internal_errors(false)
        .with_filter(filter);

    let registry = tracing_subscriber::registry();
    #[cfg(feature = "otlp")]
    let registry = registry.with(_otlp.layer());
    let subscriber = registry
        .with(fmt_layer)
        .with(filter_fn(observability::allow_transport_log));
    tracing::dispatcher::set_global_default(Dispatch::new(subscriber))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_directory_failure_retains_io_source_without_revealing_the_path() {
        std::thread::scope(|scope| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    let telemetry = observability::OtlpRuntime::start(
                        scope,
                        observability::OtlpConfig {
                            enabled: false,
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                    let config = yam_server::config::LoggerSection {
                        dir: std::env::current_exe().unwrap().join("PRIVATE"),
                        level: tracing::Level::INFO,
                    };
                    let error = setup_logger_with_observability(&config, &telemetry).unwrap_err();
                    assert!(matches!(error, LoggerError::Open(_)));
                    assert!(
                        yams_diagnostics::find_source::<tracing_appender::rolling::InitError>(
                            &error
                        )
                        .is_some()
                    );
                    assert!(yams_diagnostics::find_source::<std::io::Error>(&error).is_some());
                    let message = error.public_message();
                    assert!(
                        message.contains("io.") && message.contains("media_server.rs:"),
                        "{message}"
                    );
                    assert!(!format!("{message} {error:?}").contains("PRIVATE"));
                    telemetry.shutdown().await.unwrap();
                })
        });
    }
}
