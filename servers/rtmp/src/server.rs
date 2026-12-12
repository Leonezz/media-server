use observability::ObservabilityHub;
use server_utils::{
    auth::{SharedAuthMiddleware, noop_auth_middleware},
    tcp::serve_tcp,
};
use stream_center::stream_center::StreamCenterHandle;
use tokio_util::sync::CancellationToken;

use crate::{config::RtmpSessionConfig, obs::RtmpSessionObs};

use super::{errors::RtmpServerResult, session::RtmpSession};

#[derive(Debug)]
pub struct RtmpServer {
    listener: tokio::net::TcpListener,
    config: RtmpSessionConfig,
    center: StreamCenterHandle,
    obs_hub: ObservabilityHub,
    auth: SharedAuthMiddleware,
}

impl RtmpServer {
    pub fn new(
        listener: tokio::net::TcpListener,
        config: RtmpSessionConfig,
        center: StreamCenterHandle,
    ) -> Self {
        Self {
            listener,
            config,
            center,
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

    pub async fn run_until(self, shutdown: CancellationToken) -> RtmpServerResult<()> {
        let listener = self.listener;
        serve_tcp(listener, shutdown, |tcp_stream, addr, shutdown| {
            let peer_addr = tcp_stream.peer_addr().ok().or(Some(addr));
            tracing::info!(
                "got new rtmp connection, addr: {}, peer addr: {:?}",
                addr,
                peer_addr
            );
            let session_obs =
                RtmpSessionObs::register(&self.obs_hub, peer_addr, self.config.chunk_size);

            let mut session =
                RtmpSession::new(tcp_stream, self.center.clone(), self.config.clone())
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
                            tracing::error!(%err, "rtmp session failed");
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
