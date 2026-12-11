use std::time::Duration;

use observability::ObservabilityHub;
use server_utils::auth::{SharedAuthMiddleware, noop_auth_middleware};
use stream_center::events::StreamCenterEvent;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{config::RtmpSessionConfig, obs::RtmpSessionObs};

use super::{config::RtmpServerConfig, errors::RtmpServerResult, session::RtmpSession};

#[derive(Debug)]
pub struct RtmpServer {
    config: RtmpServerConfig,
    stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    obs_hub: ObservabilityHub,
    auth: SharedAuthMiddleware,
    listener: Option<tokio::net::TcpListener>,
    shutdown: CancellationToken,
}

impl RtmpServer {
    pub fn new(
        config: RtmpServerConfig,
        stream_center_event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    ) -> Self {
        Self {
            config,
            stream_center_event_sender,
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

    pub async fn bind(&mut self) -> RtmpServerResult<std::net::SocketAddr> {
        if let Some(ref listener) = self.listener {
            return Ok(listener.local_addr()?);
        }
        let listener =
            tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?;
        let addr = listener.local_addr()?;
        self.listener = Some(listener);
        Ok(addr)
    }

    pub async fn run(mut self) -> RtmpServerResult<()> {
        tracing::info!("rtmp server is running: {:?}", self.config);
        let listener = match self.listener.take() {
            Some(l) => l,
            None => tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?,
        };
        let shutdown = self.shutdown.clone();
        loop {
            let (tcp_stream, addr) = tokio::select! {
                _ = shutdown.cancelled() => {
                    tracing::info!("rtmp server shutting down gracefully");
                    return Ok(());
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok(pair) => pair,
                        Err(err) => {
                            tracing::warn!("rtmp server accept error: {}; retrying briefly", err);
                            tokio::select! {
                                _ = shutdown.cancelled() => return Ok(()),
                                _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                            }
                        }
                    }
                }
            };
            let peer_addr = tcp_stream.peer_addr().ok().or(Some(addr));
            tracing::info!(
                "got new rtmp connection, addr: {}, peer addr: {:?}",
                addr,
                peer_addr
            );
            let session_obs =
                RtmpSessionObs::register(&self.obs_hub, peer_addr, self.config.chunk_size);

            let mut session = RtmpSession::new(
                tcp_stream,
                self.stream_center_event_sender.clone(),
                RtmpSessionConfig {
                    chunk_size: self.config.chunk_size,
                    write_timeout_ms: self.config.write_timeout_ms,
                    read_timeout_ms: self.config.read_timeout_ms,
                },
            )
            .with_observability(peer_addr, session_obs)
            .with_auth(self.auth.clone());
            tokio::spawn(async move {
                let close_reason = match session.run().await {
                    Ok(()) => {
                        tracing::info!(
                            "rtmp session successfully closed, addr: {}, peer addr: {:?}",
                            addr,
                            peer_addr
                        );
                        "graceful"
                    }
                    Err(err) => {
                        tracing::error!("{:?}", err);
                        "error"
                    }
                };
                session.log_stats().await;
                let _ = session.clean_up_with_reason(close_reason).await;
            });
        }
    }
}
