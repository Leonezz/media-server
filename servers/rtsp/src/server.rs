use observability::ObservabilityHub;
use server_utils::{auth::AdmissionService, tcp::serve_tcp};
use stream_center::stream_center::StreamCenterHandle;
use tokio_util::sync::CancellationToken;

use crate::{errors::RtspServerResult, obs::RtspSessionObs, session::RtspSession};

#[derive(Debug)]
pub struct RtspServer {
    center: StreamCenterHandle,
    listener: tokio::net::TcpListener,
    obs_hub: ObservabilityHub,
    auth: AdmissionService,
}

impl RtspServer {
    pub fn new(
        listener: tokio::net::TcpListener,
        center: StreamCenterHandle,
        auth: AdmissionService,
    ) -> Self {
        Self {
            center,
            listener,
            obs_hub: ObservabilityHub::noop(),
            auth,
        }
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> RtspServerResult<()> {
        let listener = self.listener;
        self.auth.check_listener(listener.local_addr()?.ip())?;
        serve_tcp(listener, shutdown, |tcp_stream, addr, shutdown| {
            let _ = tcp_stream.set_nodelay(true);
            tracing::info!("got new rtsp connection, peer addr: {}", addr);

            let session_obs = RtspSessionObs::register(&self.obs_hub, addr);

            let mut session = RtspSession::new(
                self.center.clone(),
                tcp_stream,
                addr.to_owned(),
                self.auth.clone(),
            )
            .with_observability(session_obs);
            async move {
                let reason = tokio::select! {
                    _ = shutdown.cancelled() => {
                        if let Err(error) = session.cleanup_stream_role().await {
                            tracing::warn!(%error, %addr, "rtsp role closure was not confirmed");
                        }
                        "server_shutdown"
                    }
                    result = session.run() => match result {
                        Ok(()) => {
                            tracing::info!("rtsp session gracefully closed, peer addr: {}", addr);
                            "graceful"
                        }
                        Err(_) => {
                            tracing::error!("rtsp session exit with error");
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
