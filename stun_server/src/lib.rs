pub mod config;
pub mod errors;

use config::AppConfig;
use errors::AppError;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{ResultExt, frame};

pub async fn app_run(config: AppConfig, shutdown: CancellationToken) -> Result<(), AppError> {
    let server = stun_server_core::server::STUNServer::new(
        config.protocol,
        std::net::SocketAddr::new(config.local_addr, config.local_port),
        std::sync::Arc::new(server_utils::auth::OpenBinding),
    )
    .bind()
    .await
    .ctx(AppError::Bind, |_| {
        frame!(
            "stun.bind",
            transport = <&'static str>::from(config.protocol),
            ipv6 = config.local_addr.is_ipv6(),
            port = config.local_port
        )
    })?;
    let address = server.local_addr().at(AppError::LocalAddress)?;
    tracing::info!(%address, "STUN listener ready");
    server.serve(shutdown).await.at(AppError::Serve)
}
