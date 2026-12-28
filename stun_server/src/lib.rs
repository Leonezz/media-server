pub mod config;
pub mod errors;

use config::AppConfig;
use errors::AppError;
use server_utils::tls::{CertificateSource, ServerTlsConfig, ServerTlsError};
use tokio_util::sync::CancellationToken;
use utils::net::protocol::Protocol;
use yams_diagnostics::{ResultExt, frame};

pub async fn app_run(config: AppConfig, shutdown: CancellationToken) -> Result<(), AppError> {
    let cert_source = CertificateSource::try_from((config.tls_cert, config.tls_key))
        .map_err(ServerTlsError::CertificatePair)
        .diagnose(AppError::Tls)?;
    let mut server = stun_server_core::server::STUNServer::new(
        config.protocol,
        std::net::SocketAddr::new(config.local_addr, config.local_port),
        std::sync::Arc::new(server_utils::auth::OpenBinding),
    );
    let tls_enabled = matches!(cert_source, CertificateSource::Pem(_));
    if tls_enabled {
        let acceptor = ServerTlsConfig::new(cert_source)
            .with_alpn(vec![b"stun.nat-discovery".to_vec()])
            .with_san_names(vec!["localhost".to_owned()])
            .prepare()
            .await?;
        match config.protocol {
            Protocol::Tcp => server = server.with_tls(acceptor),
            Protocol::Udp => server = server.with_dtls_resolver(acceptor.resolver().clone()),
        }
    }
    let server = server.bind().await.ctx(AppError::Bind, |_| {
        frame!(
            "stun.bind",
            transport = <&'static str>::from(config.protocol),
            tls = tls_enabled,
            ipv6 = config.local_addr.is_ipv6(),
            port = config.local_port
        )
    })?;
    let address = server.local_addr().at(AppError::LocalAddress)?;
    tracing::info!(%address, tls = tls_enabled, "STUN listener ready");
    server.serve(shutdown).await.at(AppError::Serve)
}
