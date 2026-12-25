use observability::ObservabilityHub;
use server_utils::{auth::AdmissionService, playback::Playback, tcp::serve_tcp};
use stream_center::stream_center::StreamCenterHandle;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::log_failure;

use crate::{config::RtmpSessionConfig, obs::RtmpSessionObs};

use super::{
    errors::{RtmpServerError, RtmpServerResult},
    session::RtmpSession,
};

#[derive(Debug)]
pub struct RtmpServer {
    listener: tokio::net::TcpListener,
    config: RtmpSessionConfig,
    center: StreamCenterHandle,
    obs_hub: ObservabilityHub,
    auth: AdmissionService,
    playback: Playback,
}

impl RtmpServer {
    pub fn new(
        listener: tokio::net::TcpListener,
        config: RtmpSessionConfig,
        center: StreamCenterHandle,
        auth: AdmissionService,
    ) -> Self {
        Self {
            listener,
            config,
            center,
            obs_hub: ObservabilityHub::noop(),
            auth,
            playback: Playback::default(),
        }
    }

    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.playback = playback;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> RtmpServerResult<()> {
        let listener = self.listener;
        self.auth.check_listener(listener.local_addr()?.ip())?;
        serve_tcp(listener, shutdown, |tcp_stream, addr, shutdown| {
            let peer_addr = tcp_stream.peer_addr().ok().or(Some(addr));
            tracing::info!(
                "got new rtmp connection, addr: {}, peer addr: {:?}",
                addr,
                peer_addr
            );
            let session_obs =
                RtmpSessionObs::register(&self.obs_hub, peer_addr, self.config.chunk_size.get());

            let mut session = RtmpSession::new(
                tcp_stream,
                self.center.clone(),
                self.config.clone(),
                self.auth.clone(),
            )
            .with_playback(self.playback.clone())
            .with_observability(peer_addr, session_obs);
            async move {
                let close_reason = tokio::select! {
                    _ = shutdown.cancelled() => "server_shutdown",
                    result = session.run() => record_session_result(session.session_id(), result),
                };
                session.log_stats().await;
                if let Err(error) = session.clean_up_with_reason(close_reason).await {
                    log_failure!(
                        WARN,
                        "rtmp.cleanup",
                        &error,
                        error.reason(),
                        "RTMP role closure was not confirmed",
                        session_id = session.session_id(),
                        close_reason = close_reason
                    );
                }
            }
        })
        .await?;
        Ok(())
    }
}

pub(crate) fn record_session_result(
    session_id: &str,
    result: RtmpServerResult<()>,
) -> &'static str {
    let Err(err) = result else {
        tracing::info!(
            operation = "rtmp.session",
            session_id,
            "RTMP session closed"
        );
        return "graceful";
    };
    match &err {
        RtmpServerError::AuthDenied(server_utils::auth::AuthError::Unavailable { .. }) => {
            log_failure!(
                WARN,
                "rtmp.session",
                &err,
                err.reason(),
                "RTMP authorization unavailable",
                session_id = session_id
            );
        }
        RtmpServerError::AuthDenied(_)
        | RtmpServerError::InvalidStreamParam(_)
        | RtmpServerError::UnsupportedPlaybackAudio(_) => {
            log_failure!(
                DEBUG,
                "rtmp.session",
                &err,
                err.reason(),
                "RTMP request rejected",
                session_id = session_id
            );
        }
        RtmpServerError::Timeout(crate::engine::RtmpTimeoutKind::ReadIdle) => {
            log_failure!(
                DEBUG,
                "rtmp.session",
                &err,
                err.reason(),
                "RTMP reader idle during command",
                session_id = session_id
            );
        }
        _ => log_failure!(
            ERROR,
            "rtmp.session",
            &err,
            err.reason(),
            "RTMP session failed",
            session_id = session_id
        ),
    }
    "error"
}
