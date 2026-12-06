use std::{
    process,
    sync::atomic::{AtomicUsize, Ordering},
};

use clap::Parser;
use observability::ObservabilityHub;

use crate::logger::{read_logger_config, setup_logger_with_observability};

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
    let config = yam_server::config::AppConfig::new(config_path.clone());

    if config.is_err() {
        eprintln!("app config is not valid: {}", config.unwrap_err());
        process::exit(1);
    }

    let mut config = config.unwrap();
    let logger_config = read_logger_config(config_path);
    if let Err(err) = logger_config.as_ref() {
        eprintln!("read logger config failed: {}", err);
    }
    let logger_config = logger_config.unwrap_or_default();

    let (obs_hub, event_layer) = ObservabilityHub::with_defaults();
    if let Err(err) = obs_hub.install_prometheus_recorder() {
        eprintln!("warning: failed to install prometheus recorder: {}", err);
    }

    let mut otlp_cfg = observability::OtlpConfig::from_env();
    otlp_cfg.enabled = otlp_cfg.enabled && config.observability.otlp_enable;
    if std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_err()
        && std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").is_err()
        && !config.observability.otlp_endpoint.trim().is_empty()
    {
        otlp_cfg.endpoint = config.observability.otlp_endpoint.clone();
    }
    if std::env::var("OTEL_SERVICE_NAME").is_err()
        && !config.observability.service_name.trim().is_empty()
    {
        otlp_cfg.service_name = config.observability.service_name.clone();
    }
    let otlp_layer = observability::OtlpTraceLayer::new(otlp_cfg);

    setup_logger_with_observability(
        format!("{},hyper=off", logger_config.level),
        logger_config,
        event_layer,
        otlp_layer,
    );
    config.apply(cli).unwrap();
    let validate_res = config.validate();
    if validate_res.is_err() {
        panic!(
            "config is not valid: {}.\nconfig is: {:?}",
            validate_res.unwrap_err(),
            config
        );
    }

    yam_server::app_run_with_observability(config, obs_hub).await;
}
