//! QUIC connection task. Stream binding and per-direction media state live in
//! the child modules and can run against the MOQT engine without network I/O.
mod binding;
mod egress;
mod ingest;
mod media;
mod objects;
use media::MediaSession;
pub(crate) use objects::Router as ObjectRouter;
mod timeline;
pub(crate) use timeline::Timelines;
#[cfg(test)]
mod tests;

use std::{
    net::SocketAddr,
    ops::ControlFlow::{self, Break, Continue},
    pin::{Pin, pin},
    time::{Duration, Instant},
};

use moq_formats::transport::error_codes::PublishDoneCode;
use moq_proto::errors::MoqProtoError;
use moq_quinn_proto::{Connection, ConnectionEvent, ConnectionHandle, EndpointEvent};
use observability::ObservabilityHub;
use server_utils::{auth::AdmissionService, playback::Playback};
use stream_center::{control::StreamControl, stream_center::StreamCenterHandle};
use tokio::{
    sync::{OwnedSemaphorePermit, mpsc},
    time,
};
use yams_diagnostics::{Diagnostic, FailureCount, log_failure, log_task_exit};

use self::{binding::SessionBindings, egress::Egress, ingest::Ingest};
use crate::{
    engine::{
        connection_driver::{ConnectionClose, QuicMoqConnectionDriver},
        moqt_engine::MoqtEngineConfig,
    },
    obs::MoqSessionObs,
    server::BoundMoqSockets,
};

// Bound the final QUIC acknowledgement wait even if unrelated control
// traffic keeps the connection alive after the publication has ended.
const SUBSCRIPTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_NAMESPACE_REQUESTS: usize = 32;
const MAX_DERIVED_SUBSCRIPTIONS: usize = 32;
const UNSUPPORTED_AUDIO: &str = "unsupported audio codec";

pub enum SessionInput {
    ConnectionEvent(Box<ConnectionEvent>),
}

pub struct EndpointFeedback {
    pub handle: ConnectionHandle,
    pub generation: tokio::task::Id,
    pub event: EndpointEvent,
}

pub struct MoqSessionTask {
    driver: QuicMoqConnectionDriver,
    io: SessionIo,
    obs_hub: ObservabilityHub,
    application: Application,
    _permit: OwnedSemaphorePermit,
}

// Transport ownership may outlive the media grant while CONNECT is closing.
struct SessionIo {
    handle: ConnectionHandle,
    sockets: BoundMoqSockets,
    send_failures: FailureCount,
    rx: mpsc::Receiver<SessionInput>,
    control: mpsc::Receiver<ConnectionEvent>,
    ep_tx: mpsc::Sender<EndpointFeedback>,
}

enum Application {
    Media(Box<MediaSession>),
    Objects(Box<objects::Session>),
}

// Keep both select boundaries stack-pinned. Erasing the borrowed futures
// keeps the nested protocol and media types out of Tokio's task Send check.
type Progress<'a> = Pin<&'a mut (dyn Future<Output = ControlFlow<&'static str>> + Send + 'a)>;

// Only grant expiry takes precedence. Keep the data, control, application
// and protocol timer branches inside the normal unbiased selection.
async fn before_grant_expiry(
    expiry: Option<time::Instant>,
    progress: impl Future<Output = ControlFlow<&'static str>>,
) -> ControlFlow<&'static str> {
    let Some(deadline) = expiry else {
        return progress.await;
    };
    tokio::select! {
        biased;
        () = time::sleep_until(deadline) => Break("grant_expired"),
        result = progress => result,
    }
}

impl Application {
    fn session_id(&self) -> &str {
        match self {
            Self::Media(media) => &media.bindings.session_id,
            Self::Objects(relay) => &relay.session_id,
        }
    }

    fn peer_addr(&self) -> SocketAddr {
        match self {
            Self::Media(media) => media.bindings.peer_addr,
            Self::Objects(relay) => relay.peer_addr,
        }
    }

    fn observation(&mut self) -> &mut Option<MoqSessionObs> {
        match self {
            Self::Media(media) => &mut media.bindings.obs,
            Self::Objects(relay) => &mut relay.obs,
        }
    }

    async fn progress(
        &mut self,
        moqt: Option<&mut moq_proto::moqt_engine::MoqtSessionEngine>,
    ) -> ControlFlow<&'static str> {
        match self {
            Self::Media(media) => media.progress(moqt).await,
            Self::Objects(relay) => relay.progress(moqt).await,
        }
    }
}

impl MoqSessionTask {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        permit: OwnedSemaphorePermit,
        now: Instant,
        handle: ConnectionHandle,
        peer_addr: SocketAddr,
        conn: Connection,
        wt_path_prefix: String,
        mut moqt_cfg: MoqtEngineConfig,
        sockets: BoundMoqSockets,
        rx: mpsc::Receiver<SessionInput>,
        control: mpsc::Receiver<ConnectionEvent>,
        ep_tx: mpsc::Sender<EndpointFeedback>,
        center: StreamCenterHandle,
        auth: AdmissionService,
        playback: Playback,
        timelines: Timelines,
        obs_hub: ObservabilityHub,
        relay: Option<objects::Session>,
    ) -> Self {
        let origins = auth.browser_origins().clone();
        let application = match relay {
            Some(session) => {
                moqt_cfg.object_mode = moq_proto::moqt_engine::ObjectMode::Opaque;
                Application::Objects(Box::new(session))
            }
            None => Application::Media(Box::new(MediaSession::new(SessionBindings::new(
                peer_addr, center, auth, playback, timelines,
            )))),
        };
        Self {
            io: SessionIo {
                handle,
                sockets,
                send_failures: FailureCount::default(),
                rx,
                control,
                ep_tx,
            },
            driver: QuicMoqConnectionDriver::new(now, conn, wt_path_prefix, moqt_cfg)
                .with_browser_origins(origins),
            obs_hub,
            application,
            _permit: permit,
        }
    }

    // This driver is large enough for Tokio to box it at spawn time.
    // Erase it once here, before pinning, so downstream executables do
    // not have to prove Send through the nested media futures again.
    pub(crate) fn into_task(self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let driver: Box<dyn Future<Output = ()> + Send> = Box::new(self.run());
        Box::into_pin(driver)
    }

    async fn run(mut self) {
        let mut tx_buf = Vec::with_capacity(65536);
        let mut stats_tick = time::interval(Duration::from_millis(250));
        stats_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        // Initial drive for server handshake flight
        let mut next_deadline = match self.step_and_flush(&mut tx_buf).await {
            Break(reason) => return self.cleanup(reason.label(), &mut tx_buf).await,
            Continue(dl) => dl,
        };

        let close_reason = loop {
            let expiry = match &mut self.application {
                Application::Media(media) => {
                    match media.prepare(&self.driver, &mut next_deadline).await {
                        Break(reason) => break reason,
                        Continue(expiry) => expiry,
                    }
                }
                Application::Objects(_) => None,
            };
            if let Break(reason) = before_grant_expiry(
                expiry,
                pin!(self.wait_for_input(next_deadline, &mut stats_tick)) as Progress<'_>,
            )
            .await
            {
                break reason;
            }

            next_deadline = match self.step_and_flush(&mut tx_buf).await {
                Break(reason) => return self.cleanup(reason.label(), &mut tx_buf).await,
                Continue(dl) => dl,
            };
        };

        if close_reason == "grant_expired"
            && let Application::Media(media) = &mut self.application
            && let Some(moqt) = self.driver.moqt_mut()
        {
            media
                .bindings
                .finish_egress(moqt, PublishDoneCode::ExpiredAuthToken);
            let _ = self.step_and_flush(&mut tx_buf).await;
        }

        // Send the first flight even when shutdown closed the session channels.
        let now = Instant::now();
        self.driver.close(now, 0, close_reason);
        self.io.flush(&mut self.driver, now, &mut tx_buf).await;
        self.cleanup(close_reason, &mut tx_buf).await;
    }

    async fn wait_for_input(
        &mut self,
        next_deadline: Option<Instant>,
        stats_tick: &mut time::Interval,
    ) -> ControlFlow<&'static str> {
        let sleep_fut = async {
            match next_deadline {
                Some(dl) => time::sleep_until(time::Instant::from_std(dl)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let active = self.driver.close_deadline().is_none();
        tokio::select! {
            result = pin!(self.application.progress(self.driver.moqt_mut())) as Progress<'_>, if active => return result,
            event = self.io.control.recv() => {
                let Some(event) = event else {
                    return Break("server_shutdown");
                };
                self.driver.handle_connection_event(Instant::now(), event);
            }
            input = self.io.rx.recv() => {
                let Some(SessionInput::ConnectionEvent(event)) = input else {
                    return Break("server_shutdown");
                };
                self.driver.handle_connection_event(Instant::now(), *event);
                for _ in 0..32 {
                    let Ok(SessionInput::ConnectionEvent(event)) = self.io.rx.try_recv() else {
                        break;
                    };
                    self.driver.handle_connection_event(Instant::now(), *event);
                }
            }
            () = sleep_fut => {
                let now = Instant::now();
                self.driver.handle_timeout(now);
                if let Application::Media(media) = &mut self.application
                    && let Some(moqt) = self.driver.moqt_mut()
                {
                    media.bindings.expire_pending_ingest(moqt, now);
                }
            }
            _ = stats_tick.tick() => self.sample_telemetry(Instant::now(), false),
        }
        Continue(())
    }

    /// Drive Sans-I/O engines, process high-level MOQT events, and transmit outgoing UDP datagrams.
    async fn step_and_flush(
        &mut self,
        tx_buf: &mut Vec<u8>,
    ) -> ControlFlow<ConnectionClose, Option<Instant>> {
        for _ in 0..16 {
            let now = Instant::now();
            let poll = self.driver.drive(now);
            if let Some(status) = poll.server_connect_status {
                tracing::debug!(
                    operation = "moq.webtransport_connect",
                    status,
                    session = %self.application.session_id(),
                    "WebTransport CONNECT response queued"
                );
            }

            // HTTP/3 alone has no MOQT version. Wait for WT-Protocol selection.
            if self.application.observation().is_none()
                && let Some(ul_kind) = self.driver.underlay_kind()
                && let Some(version) = self.driver.negotiated_version()
            {
                let ver = version.to_string();
                *self.application.observation() = Some(MoqSessionObs::register(
                    &self.obs_hub,
                    self.application.session_id().to_owned(),
                    ul_kind,
                    self.driver.alpn().to_owned(),
                    ver,
                    self.application.peer_addr(),
                ));
            }

            // Drained can accompany ConnectionLost in the same poll. Observe
            // the cause before handing ownership of the handle back.
            if let Some(close) = poll.close_reason {
                let session = self.application.session_id();
                report_close(session, close, poll.failure.as_ref());
            }

            if let Break(reason) = self.io.feedback(poll.endpoint_events).await {
                return Break(poll.close_reason.unwrap_or(reason));
            }

            let had_moqt_events = !poll.moqt_events.is_empty();
            if had_moqt_events && let Some(moqt) = self.driver.moqt_mut() {
                for event in poll.moqt_events {
                    match &mut self.application {
                        Application::Media(media) => {
                            media
                                .admissions
                                .dispatch(&mut media.bindings, moqt, now, event)
                        }
                        Application::Objects(relay) => relay.dispatch(moqt, now, event),
                    }
                }
            }
            if had_moqt_events {
                self.sample_telemetry(now, false);
            }

            let budget_exhausted = self
                .io
                .flush(&mut self.driver, Instant::now(), tx_buf)
                .await;

            if let Some(reason) = poll.close_reason {
                return Break(reason);
            }

            if budget_exhausted {
                return Continue(Some(Instant::now()));
            }
            if !had_moqt_events {
                return Continue(self.driver.next_timeout());
            }
        }
        Continue(Some(Instant::now()))
    }

    fn sample_telemetry(&mut self, now: Instant, force: bool) {
        if !self
            .application
            .observation()
            .as_ref()
            .is_some_and(|obs| obs.should_sample(now, force))
        {
            return;
        }
        let rtt = self.driver.rtt();
        let stats = self.driver.connection().stats();
        let (req_rx, req_tx, groups_reset) = self.driver.moqt().map_or((0, 0, 0), |m| {
            (m.requests_rx(), m.requests_tx(), m.groups_reset_dropped())
        });

        let mut tracks = Vec::new();
        let mut namespaces = Vec::new();
        let (active_subs, active_pubs) = match &self.application {
            Application::Media(media) => {
                for reader in media
                    .bindings
                    .egress()
                    .into_iter()
                    .chain(media.bindings.derived_readers())
                {
                    tracks.extend(reader.snapshots());
                }
                let subs = tracks.len();
                if let Some(ingest) = media.bindings.ingest() {
                    namespaces.push(ingest.namespace.to_string());
                    tracks.extend(ingest.snapshots());
                }
                (subs, tracks.len() - subs)
            }
            // Binary names can be private. Only report counts on this listener.
            Application::Objects(relay) => relay.counts(),
        };
        let Some(obs) = self.application.observation() else {
            return;
        };
        obs.sample_quic_and_tracks(
            now,
            rtt,
            &stats,
            req_rx,
            req_tx,
            active_subs,
            active_pubs,
            &namespaces,
            groups_reset,
            &tracks,
        );
    }

    async fn cleanup(mut self, reason: &str, tx_buf: &mut Vec<u8>) {
        self.sample_telemetry(Instant::now(), true);
        let obs = self.application.observation().take();
        // A stalled CONNECT must not retain a publication or an authorization
        // task. The session still owns both operations and joins them here.
        let release = async {
            match self.application {
                Application::Media(media) => media.close().await,
                Application::Objects(relay) => drop(relay),
            }
            if let Some(obs) = obs {
                obs.close(reason);
            }
        };
        tokio::join!(release, self.io.drain_close(&mut self.driver, tx_buf));
    }
}

impl SessionIo {
    async fn feedback(&self, events: Vec<EndpointEvent>) -> ControlFlow<ConnectionClose> {
        for event in events {
            let drained = event.is_drained();
            let sent = self
                .ep_tx
                .send(EndpointFeedback {
                    handle: self.handle,
                    generation: tokio::task::id(),
                    event,
                })
                .await;
            if drained {
                return Break(ConnectionClose::Local(0));
            }
            if sent.is_err() {
                return Break(ConnectionClose::ServerShutdown);
            }
        }
        Continue(())
    }

    async fn flush(
        &mut self,
        driver: &mut QuicMoqConnectionDriver,
        now: Instant,
        tx_buf: &mut Vec<u8>,
    ) -> bool {
        for _ in 0..64 {
            let Some(transmit) = driver.poll_transmit(now, 1, tx_buf) else {
                return false;
            };
            self.sockets
                .send(&transmit, tx_buf, &mut self.send_failures)
                .await;
        }
        true
    }

    async fn drain_close(&mut self, driver: &mut QuicMoqConnectionDriver, tx_buf: &mut Vec<u8>) {
        let Some(deadline) = driver.close_deadline() else {
            return;
        };
        let _ = time::timeout_at(deadline.into(), async {
            loop {
                let poll = driver.drive(Instant::now());
                if self.feedback(poll.endpoint_events).await.is_break() {
                    return;
                }
                if self.flush(driver, Instant::now(), tx_buf).await {
                    tokio::task::yield_now().await;
                    continue;
                }
                if driver.close_deadline().is_none() {
                    return;
                }
                // Poll after the last transmit so pacing and recovery timers
                // include this flight, including a retried final FIN.
                let next = driver.next_timeout().unwrap_or(deadline);
                tokio::select! {
                    event = self.control.recv() => {
                        let Some(event) = event else { return };
                        driver.handle_connection_event(Instant::now(), event);
                    }
                    input = self.rx.recv() => {
                        let Some(SessionInput::ConnectionEvent(event)) = input else { return };
                        driver.handle_connection_event(Instant::now(), *event);
                    }
                    () = time::sleep_until(next.into()) => driver.handle_timeout(Instant::now()),
                }
            }
        })
        .await;
    }
}

fn report_close(session: &str, close: ConnectionClose, failure: Option<&MoqProtoError>) {
    if let Some(error) = failure {
        log_failure!(
            DEBUG,
            "moq.session",
            error,
            error.diagnostic_or(close.label()),
            "MoQ negotiation or framing failed",
            session = session,
            close = close.label(),
            status = close.status()
        );
    } else if matches!(
        close,
        ConnectionClose::SendBudget | ConnectionClose::ConnectionIdLimit
    ) {
        log_failure!(
            WARN,
            "moq.session",
            &close,
            close.reason(),
            "MoQ connection limit reached",
            session = session
        );
    } else if !matches!(
        close,
        ConnectionClose::Local(0) | ConnectionClose::PeerApplication(0)
    ) {
        log_failure!(
            DEBUG,
            "moq.session",
            &close,
            close.reason(),
            "MoQ connection closed",
            session = session
        );
    }
}
