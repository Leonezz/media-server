use observability::ObservabilityHub;
use server_utils::auth::{SharedAuthMiddleware, noop_auth_middleware};
use tokio::sync::mpsc::UnboundedSender;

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
    enable_dialog_file_dump: bool,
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
            enable_dialog_file_dump: true,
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

    pub fn with_dialog_file_dump(mut self, enabled: bool) -> Self {
        self.enable_dialog_file_dump = enabled;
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
        loop {
            let (tcp_stream, addr) = listener.accept().await?;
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
            if self.enable_dialog_file_dump {
                session = session.with_middleware(Box::new(
                    middleware::file_dumpper::DialogFileDumpper::new(
                        format!(
                            "./debug/rtsp-{}.log",
                            chrono::Local::now().format("%Y%m%d-%H%M%S")
                        )
                        .as_str(),
                    ),
                ));
            }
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
