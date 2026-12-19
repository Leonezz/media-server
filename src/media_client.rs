use std::{io, process};

use clap::Parser;
use tracing_subscriber::{EnvFilter, fmt};

fn main() {
    let cli = yam_client::cli::ClientCli::parse();
    let filter = EnvFilter::try_new(&cli.global.log_level).unwrap_or_else(|_| {
        eprintln!("invalid --log-level, expected a tracing filter");
        process::exit(2);
    });
    fmt().with_env_filter(filter).with_writer(io::stderr).init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("yam-client-worker")
        .build()
        .unwrap_or_else(|error| {
            eprintln!("failed to build client runtime ({:?})", error.kind());
            process::exit(1);
        });

    if let Err(err) = runtime.block_on(yam_client::run(cli)) {
        eprintln!("yam_client failed: {}", err.public_message());
        process::exit(1);
    }
}
