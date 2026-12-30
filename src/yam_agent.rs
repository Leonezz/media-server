use std::process::ExitCode;

use clap::Parser;

mod cluster;
mod logger;
mod service;
mod shutdown;

/// Report a local YAMS server's media endpoints and live streams to a scheduler.
#[derive(Parser)]
#[command(name = "yam_agent", version)]
struct Args {
    /// Local Media Server HTTP(S) origin. Media ports are discovered automatically.
    #[arg(long, default_value = "http://127.0.0.1:8000")]
    server: String,
    /// Scheduler HTTP(S) origin on the trusted test network.
    #[arg(long, default_value = "http://127.0.0.1:9000")]
    scheduler: String,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    cluster::run("yam_agent", |stop| async move {
        let agent = yam_agent::Agent::try_new(&args.server, &args.scheduler)?;
        agent.run(stop).await;
        Ok::<_, yam_agent::AgentError>(())
    })
    .await
}
