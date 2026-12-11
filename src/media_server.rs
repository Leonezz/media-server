use std::{
    process,
    sync::atomic::{AtomicUsize, Ordering},
};

use clap::Parser;
use observability::ObservabilityHub;

use crate::logger::{LoggerConfig, setup_logger_with_observability};

mod errors;
mod logger;

fn main() {
    let worker_idx = AtomicUsize::new(0);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name_fn(move || {
            let id = worker_idx.fetch_add(1, Ordering::Relaxed);
            format!("yams-worker-{id}")
        })
        .build()
        .expect("failed to build tokio multi-thread runtime");

    runtime.block_on(async_main());
}

async fn async_main() {
    let cli = yam_server::cli::AppCli::parse();
    let config_path = cli.config.clone().map(|v| v.to_string_lossy().to_string());
    let config = yam_server::config::AppConfig::new(config_path);

    if let Err(err) = config {
        eprintln!("app config is not valid: {err}");
        process::exit(1);
    }

    let mut config = config.unwrap();
    if let Err(err) = config.apply(cli) {
        eprintln!("failed to apply CLI / environment overrides: {err}");
        process::exit(1);
    }
    if let Err(err) = config.validate() {
        panic!("config is not valid: {err}.\nconfig is: {config:?}");
    }

    let logger_config = LoggerConfig {
        level: config.logger.level.clone(),
        dir: config.logger.dir.clone(),
    };

    let (obs_hub, event_layer) = ObservabilityHub::with_defaults();
    if let Err(err) = obs_hub.install_prometheus_recorder() {
        eprintln!("warning: failed to install prometheus recorder: {err}");
    }

    let otlp_cfg = observability::OtlpConfig::new(
        config.observability.otlp_enable,
        &config.observability.otlp_endpoint,
        &config.observability.service_name,
    );
    let otlp_layer = observability::OtlpTraceLayer::new(otlp_cfg);

    setup_logger_with_observability(
        format!("{},hyper=off", logger_config.level),
        logger_config,
        event_layer,
        otlp_layer,
    );

    let shutdown = tokio_util::sync::CancellationToken::new();
    let signal_token = shutdown.clone();
    tokio::spawn(async move {
        yam_server::shutdown_signal().await;
        signal_token.cancel();
    });

    if let Err(err) = yam_server::app_run_with_shutdown(config, obs_hub, shutdown).await {
        tracing::error!("yam_server exited with error: {err}");
        eprintln!("yam_server exited with error: {err}");
        process::exit(1);
    }
}
