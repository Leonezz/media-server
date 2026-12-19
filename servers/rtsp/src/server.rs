use observability::ObservabilityHub;
use server_utils::{auth::AdmissionService, tcp::serve_tcp};
use stream_center::stream_center::StreamCenterHandle;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::log_failure;

use crate::{
    errors::{RtspServerError, RtspServerResult},
    obs::RtspSessionObs,
    session::RtspSession,
};

fn is_peer_disconnect(error: &RtspServerError) -> bool {
    matches!(
        error,
        RtspServerError::IoError(io_err)
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            )
    )
}

fn classify_session_exit(result: &RtspServerResult<()>) -> &'static str {
    match result {
        Ok(()) => "graceful",
        Err(error) if is_peer_disconnect(error) => "closed_or_eof",
        Err(_) => "error",
    }
}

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
                            log_failure!(WARN, "rtsp.cleanup", &error, error.reason(), "RTSP role closure was not confirmed",
                                session_id = session.session_id());
                        }
                        "server_shutdown"
                    }
                    result = session.run() => {
                        let reason = classify_session_exit(&result);
                        match result {
                            Ok(()) => {
                                tracing::info!(%addr, "rtsp session gracefully closed");
                            }
                            Err(error) if is_peer_disconnect(&error) => {
                                tracing::debug!(session_id = session.session_id(), "RTSP peer closed");
                            }
                            Err(error) => {
                                log_failure!(ERROR, "rtsp.session", &error, error.reason(), "RTSP session failed",
                                    session_id = session.session_id());
                            }
                        }
                        reason
                    }
                };
                session.finish_observability(reason);
            }
        })
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn classify_session_exit_distinguishes_peer_disconnects_from_errors() {
        assert_eq!(classify_session_exit(&Ok(())), "graceful");

        for kind in [
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
        ] {
            let err = RtspServerError::IoError(io::Error::new(kind, "peer gone"));
            assert!(is_peer_disconnect(&err), "{kind:?}");
            assert_eq!(
                classify_session_exit(&Err(err)),
                "closed_or_eof",
                "{kind:?}"
            );
        }

        for err in [
            RtspServerError::IoError(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
            RtspServerError::IoError(io::Error::new(io::ErrorKind::TimedOut, "timeout")),
            RtspServerError::InvalidRequest("bad request".into()),
            RtspServerError::OutputLimit,
        ] {
            assert!(!is_peer_disconnect(&err), "{err}");
            assert_eq!(classify_session_exit(&Err(err)), "error");
        }
    }
}
