use std::{
    io::{self, Write},
    net::SocketAddr,
    process::ExitCode,
    time::Duration,
};

use clap::Parser;
use tokio::{net::TcpListener, time::timeout};
use yams_diagnostics::{Diagnostic, log_failure};

mod cluster;
mod logger;
mod service;
mod shutdown;

/// Resolve RTMP publish and HTTP-FLV playback URLs in a trusted test network.
#[derive(Parser)]
#[command(name = "yam_scheduler", version)]
struct Args {
    /// HTTP listen address. The PoC has no authentication. Keep it off public networks.
    #[arg(long, default_value = "127.0.0.1:9000")]
    listen: SocketAddr,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    cluster::run("yam_scheduler", |stop| async move {
        let listener = TcpListener::bind(args.listen).await?;
        let address = listener.local_addr()?;
        tracing::info!(operation = "scheduler.listen", %address, "Scheduler ready");
        if let Err(error) = writeln!(io::stdout().lock(), "YAMS scheduler ready ({address})") {
            log_failure!(
                WARN,
                "scheduler.write_ready",
                &error,
                error.diagnostic_or("scheduler.ready_output"),
                "Could not write the readiness message",
                stream = "stdout"
            );
        }
        let service = yam_scheduler::router().into_make_service_with_connect_info::<SocketAddr>();
        let server = axum::serve(listener, service)
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future();
        tokio::pin!(server);
        tokio::select! {
            result = &mut server => result,
            _ = stop.cancelled() => timeout(Duration::from_secs(5), server)
                .await.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?,
        }
    })
    .await
}
