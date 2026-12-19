use std::{
    process,
    sync::atomic::{AtomicUsize, Ordering},
};

use clap::Parser;
use observability::ObservabilityHub;
use yams_diagnostics::{Diagnostic, DiagnosticReport, log_failure};

use crate::logger::setup_logger_with_observability;

mod logger;

fn main() {
    let config = yam_server::config::AppConfig::load(yam_server::cli::AppCli::parse())
        .and_then(|config| config.validate().map(|()| config))
        .unwrap_or_else(|err| {
            eprintln!("invalid configuration: {}", err.public_message());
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
            eprintln!("failed to build the server runtime ({:?})", error.kind());
            process::exit(1);
        });

    runtime.block_on(async_main(config));
}

async fn async_main(config: yam_server::config::AppConfig) {
    let obs_hub = ObservabilityHub::with_defaults();

    let otlp = observability::OtlpRuntime::start(config.otlp().clone())
        .await
        .unwrap_or_else(|error| {
            let report =
                DiagnosticReport::capture(&error).with_fallback(error.diagnostic_or("otlp.start"));
            eprintln!("telemetry initialization failed: {error} ({report})");
            process::exit(1);
        });
    if let Err(err) = setup_logger_with_observability(config.logger(), &otlp) {
        eprintln!("logger initialization failed: {err}");
        if let Err(error) = otlp.shutdown().await {
            let report = DiagnosticReport::capture(&error)
                .with_fallback(error.diagnostic_or("otlp.shutdown"));
            eprintln!("telemetry rollback failed: {error} ({report})");
        }
        process::exit(1);
    }

    let outcome = yam_server::app_run_with_observability(config, obs_hub).await;
    if let Err(error) = &outcome {
        log_failure!(
            ERROR,
            "server.run",
            error,
            error.reason(),
            "Media server terminated unexpectedly"
        );
        eprintln!("media server failed: {}", error.public_message());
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
    if outcome.is_err() {
        process::exit(1);
    }
}
