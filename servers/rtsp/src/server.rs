use observability::ObservabilityHub;
use server_utils::{
    auth::{SharedAuthMiddleware, noop_auth_middleware},
    tcp::serve_tcp,
};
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

    pub async fn run(&self) -> RtspServerResult<()> {
        tracing::info!("rtsp server is starting with config: {:?}", self.config);
        let listener =
            tokio::net::TcpListener::bind((self.config.address, self.config.port)).await?;
        self.serve_with_listener(listener).await
    }

    pub async fn serve_with_listener(
        &self,
        listener: tokio::net::TcpListener,
    ) -> RtspServerResult<()> {
        self.serve_until(listener, CancellationToken::new()).await
    }

    pub async fn serve_until(
        &self,
        listener: tokio::net::TcpListener,
        shutdown: CancellationToken,
    ) -> RtspServerResult<()> {
        serve_tcp(listener, shutdown, |tcp_stream, addr, shutdown| {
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
            async move {
                let reason = tokio::select! {
                    _ = shutdown.cancelled() => {
                        session.cleanup_stream_role().await;
                        "server_shutdown"
                    }
                    result = session.run() => match result {
                        Ok(()) => {
                            tracing::info!("rtsp session gracefully closed, peer addr: {}", addr);
                            "graceful"
                        }
                        Err(err) => {
                            tracing::error!("rtsp session exit with error: {}", err);
                            "closed_or_eof"
                        }
                    }
                };
                session.finish_observability(reason);
            }
        })
        .await?;
        Ok(())
    }
}
