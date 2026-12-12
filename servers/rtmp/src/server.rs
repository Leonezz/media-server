use observability::ObservabilityHub;
use server_utils::{
    auth::{SharedAuthMiddleware, noop_auth_middleware},
    tcp::serve_tcp,
};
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

    pub async fn run(&mut self) -> RtmpServerResult<()> {
        let listener =
            tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?;
        self.serve_with_listener(listener).await
    }

    pub async fn serve_with_listener(
        &self,
        listener: tokio::net::TcpListener,
    ) -> RtmpServerResult<()> {
        self.serve_until(listener, CancellationToken::new()).await
    }

    pub async fn serve_until(
        &self,
        listener: tokio::net::TcpListener,
        shutdown: CancellationToken,
    ) -> RtmpServerResult<()> {
        serve_tcp(listener, shutdown, |tcp_stream, addr, shutdown| {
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
            async move {
                let close_reason = tokio::select! {
                    _ = shutdown.cancelled() => "server_shutdown",
                    result = session.run() => match result {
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
                    }
                };
                session.log_stats().await;
                let _ = session.clean_up_with_reason(close_reason).await;
            }
        })
        .await?;
        Ok(())
    }
}
