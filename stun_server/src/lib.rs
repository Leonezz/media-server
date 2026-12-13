pub mod config;
pub mod errors;

use config::AppConfig;
use tokio_util::sync::CancellationToken;
pub async fn app_run<F>(
    config: AppConfig,
    stop: F,
) -> stun_server_core::errors::STUNSessionResult<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let server = stun_server_core::server::STUNServer::new(
        config.protocol,
        std::net::SocketAddr::new(config.local_addr, config.local_port),
        std::sync::Arc::new(server_utils::auth::OpenBinding),
    )
    .bind()
    .await?;
    tracing::info!(address=%server.local_addr()?,"STUN listener ready");
    let shutdown = CancellationToken::new();
    let run = server.serve(shutdown.clone());
    tokio::pin!(run);
    tokio::select! {
        result=&mut run=>result,
        _=stop=>{shutdown.cancel();run.await}
    }
}
