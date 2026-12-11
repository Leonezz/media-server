use std::time::Duration;

use observability::ObservabilityHub;
use server_utils::auth::{SharedAuthMiddleware, noop_auth_middleware};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::{
    config::RtspServerConfig, errors::RtspServerResult, middleware, obs::RtspSessionObs,
    session::RtspSession,
};

#[derive(Debug)]
pub struct RtspServer {
    stream_center_event_sender: UnboundedSender<stream_center::events::StreamCenterEvent>,
    config: RtspServerConfig,
    obs_hub: ObservabilityHub,
    auth: SharedAuthMiddleware,
    listener: Option<tokio::net::TcpListener>,
    shutdown: CancellationToken,
}

impl RtspServer {
    pub fn new(
        stream_center_event_sender: UnboundedSender<stream_center::events::StreamCenterEvent>,
        config: RtspServerConfig,
    ) -> Self {
        Self {
            stream_center_event_sender,
            config,
            obs_hub: ObservabilityHub::noop(),
            auth: noop_auth_middleware(),
            listener: None,
            shutdown: CancellationToken::new(),
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_listener(mut self, listener: tokio::net::TcpListener) -> Self {
        self.listener = Some(listener);
        self
    }

    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    pub async fn bind(&mut self) -> RtspServerResult<std::net::SocketAddr> {
        if let Some(ref listener) = self.listener {
            return Ok(listener.local_addr()?);
        }
        let listener =
            tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?;
        let addr = listener.local_addr()?;
        self.listener = Some(listener);
        Ok(addr)
    }

    pub async fn run(mut self) -> RtspServerResult<()> {
        tracing::info!("rtsp server is starting with config: {:?}", self.config);
        let listener = match self.listener.take() {
            Some(l) => l,
            None => tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?,
        };
        let shutdown = self.shutdown.clone();
        loop {
            let (tcp_stream, addr) = tokio::select! {
                _ = shutdown.cancelled() => {
                    tracing::info!("rtsp server shutting down gracefully");
                    return Ok(());
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok(pair) => pair,
                        Err(err) => {
                            tracing::warn!("rtsp server accept error: {}; retrying briefly", err);
                            tokio::select! {
                                _ = shutdown.cancelled() => return Ok(()),
                                _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                            }
                        }
                    }
                }
            };
            let _ = tcp_stream.set_nodelay(true);
            tracing::info!("got new rtsp connection, peer addr: {}", addr);

            let session_obs = RtspSessionObs::register(&self.obs_hub, addr);

            let mut session = RtspSession::new(
                self.stream_center_event_sender.clone(),
                tcp_stream,
                addr.to_owned(),
            )
            .with_observability(session_obs)
            .with_auth(self.auth.clone())
            .with_middleware(Box::new(
                middleware::response_header_appender::ResponseHeaderAppender {},
            ));
            tokio::task::spawn(async move {
                let reason = match session.run().await {
                    Ok(()) => {
                        tracing::info!("rtsp session gracefully closed, peer addr: {}", addr);
                        "graceful"
                    }
                    Err(err) => {
                        tracing::error!("rtsp session exit with error: {}", err);
                        "closed_or_eof"
                    }
                };
                session.finish_observability(reason);
            });
        }
    }
}
