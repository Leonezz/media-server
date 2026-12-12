use std::{
    process,
    sync::atomic::{AtomicUsize, Ordering},
};

use clap::Parser;
use observability::ObservabilityHub;

use crate::logger::setup_logger_with_observability;

mod logger;

fn main() {
    let config = yam_server::config::AppConfig::load(yam_server::cli::AppCli::parse())
        .unwrap_or_else(|err| {
            eprintln!("invalid configuration: {err}");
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
        .expect("failed to build tokio multi-thread runtime");

    runtime.block_on(async_main(config));
}

async fn async_main(config: yam_server::config::AppConfig) {
    let (obs_hub, event_layer) = ObservabilityHub::with_defaults();
    if let Err(err) = obs_hub.install_prometheus_recorder() {
        eprintln!("warning: failed to install prometheus recorder: {err}");
    }

    let otlp_layer = observability::OtlpTraceLayer::new(config.otlp().clone());
    if let Err(err) = setup_logger_with_observability(config.logger(), event_layer, otlp_layer) {
        eprintln!("logger initialization failed: {err}");
        process::exit(1);
    }

    if let Err(err) = yam_server::app_run_with_observability(config, obs_hub).await {
        eprintln!("media server failed: {err}");
        process::exit(1);
    }
}
