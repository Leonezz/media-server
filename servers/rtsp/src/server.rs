use observability::ObservabilityHub;
use rtp_formats::codec::vvc::VvcSendMode;
use server_utils::{
    auth::AdmissionService, playback::Playback, tcp::serve_tcp, tls::ServerTlsAcceptor,
};
use stream_center::stream_center::StreamCenterHandle;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, FailureCount, log_failure};

use crate::{
    errors::{RtspServerError, RtspServerResult},
    multicast::{MulticastRegistry, RtspMulticastConfig},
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
    playback: Playback,
    vvc_send_mode: VvcSendMode,
    tls: Option<ServerTlsAcceptor>,
    multicast: Option<RtspMulticastConfig>,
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
            playback: Playback::default(),
            vvc_send_mode: VvcSendMode::IN_ORDER,
            tls: None,
            multicast: None,
        }
    }

    pub fn with_playback(mut self, playback: Playback) -> Self {
        self.playback = playback;
        self
    }

    /// Select the H.266 playback policy independently of incoming publishers.
    pub fn with_vvc_send_mode(mut self, mode: VvcSendMode) -> Self {
        self.vvc_send_mode = mode;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub fn with_tls(mut self, tls: ServerTlsAcceptor) -> Self {
        self.tls = Some(tls);
        self
    }

    pub fn with_multicast(mut self, config: RtspMulticastConfig) -> Self {
        self.multicast = Some(config);
        self
    }

    pub async fn run_until(self, shutdown: CancellationToken) -> RtspServerResult<()> {
        let listener = self.listener;
        self.auth.check_listener(listener.local_addr()?.ip())?;
        if self.multicast.is_some() && self.auth.is_local_development() {
            return Err(RtspServerError::MulticastPolicyDenied(
                "local-development mode forbids RTSP multicast output",
            ));
        }
        if self.tls.is_some() && self.multicast.is_some() {
            return Err(RtspServerError::MulticastPolicyDenied(
                "RTSPS does not support multicast transport",
            ));
        }
        let multicast_registry = self.multicast.map(|cfg| {
            MulticastRegistry::new(cfg, self.center.clone(), shutdown.clone())
                .with_observability(self.obs_hub.clone())
        });
        let tls = self.tls;
        let tls_failures = std::sync::Arc::new(std::sync::Mutex::new(FailureCount::default()));
        serve_tcp(listener, shutdown, |tcp_stream, addr, shutdown| {
            tracing::debug!("got new rtsp connection, peer addr: {}", addr);
            let center = self.center.clone();
            let auth = self.auth.clone();
            let playback = self.playback.clone();
            let vvc_send_mode = self.vvc_send_mode;
            let obs_hub = self.obs_hub.clone();
            let tls = tls.clone();
            let tls_failures = tls_failures.clone();
            let multicast_registry = multicast_registry.clone();
            async move {
                match tls {
                    Some(acceptor) => match acceptor.accept(tcp_stream, &shutdown).await {
                        Ok(tls_stream) => {
                            let session_obs = RtspSessionObs::register(&obs_hub, addr);
                            let session = RtspSession::new(center, tls_stream, addr, auth)
                                .with_playback(playback)
                                .with_vvc_send_mode(vvc_send_mode)
                                .with_tls_control()
                                .with_observability(session_obs);
                            serve_session(session, shutdown).await;
                        }
                        Err(server_utils::tls::ServerTlsError::Cancelled) => {}
                        Err(error) => {
                            let count = tls_failures
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .record();
                            if let Some(count) = count {
                                log_failure!(
                                    DEBUG,
                                    "rtsps.handshake",
                                    &error,
                                    error.diagnostic_or("tls.handshake"),
                                    "RTSPS handshake failed",
                                    count = count
                                );
                            }
                        }
                    },
                    None => {
                        let session_obs = RtspSessionObs::register(&obs_hub, addr);
                        let mut session = RtspSession::new(center, tcp_stream, addr, auth)
                            .with_playback(playback)
                            .with_vvc_send_mode(vvc_send_mode)
                            .with_observability(session_obs);
                        if let Some(ref registry) = multicast_registry {
                            session = session.with_multicast(registry.clone());
                        }
                        serve_session(session, shutdown).await;
                    }
                }
            }
        })
        .await?;
        if let Some(registry) = multicast_registry {
            registry.drain().await;
        }
        Ok(())
    }
}

pub(crate) async fn serve_session<IO>(mut session: RtspSession<IO>, shutdown: CancellationToken)
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
{
    // Only live I/O races shutdown. Once an error has been observed, report it
    // before waiting for the center, even if the TCP drain deadline intervenes.
    let outcome = tokio::select! {
        biased;
        result = session.drive() => Some(result),
        () = shutdown.cancelled() => None,
    };
    let reason = match outcome {
        Some(Ok(())) => {
            let result = session.cleanup_stream_role().await;
            record_session_result(session.session_id(), result)
        }
        Some(Err(error)) => {
            let reason = record_session_result(session.session_id(), Err(error));
            session.cleanup_after_exit().await;
            reason
        }
        None => {
            session.cleanup_after_exit().await;
            "server_shutdown"
        }
    };
    session.finish_observability(reason);
}

fn record_session_result(session_id: &str, result: RtspServerResult<()>) -> &'static str {
    let reason = classify_session_exit(&result);
    match result {
        Ok(()) => tracing::info!(session_id, "RTSP session gracefully closed"),
        Err(error) if is_peer_disconnect(&error) => {
            tracing::debug!(session_id, "RTSP peer closed");
        }
        Err(error @ RtspServerError::PipelineLimit { .. }) => {
            log_failure!(
                WARN,
                "rtsp.session",
                &error,
                error.reason(),
                "RTSP control pipeline exceeded its lookahead budget",
                session_id = session_id
            );
        }
        Err(error) => {
            log_failure!(
                ERROR,
                "rtsp.session",
                &error,
                error.reason(),
                "RTSP session failed",
                session_id = session_id
            );
        }
    }
    reason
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
