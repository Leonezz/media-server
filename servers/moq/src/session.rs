//! QUIC connection task. Stream binding and per-direction media state live in
//! the child modules and can run against the MOQT engine without network I/O.
mod binding;
mod egress;
mod ingest;
mod timeline;
pub(crate) use timeline::Timelines;
#[cfg(test)]
mod tests;

use std::{
    net::SocketAddr,
    ops::ControlFlow::{self, Break, Continue},
    time::{Duration, Instant},
};

use moq_formats::transport::error_codes::PublishDoneCode;
use moq_proto::errors::MoqProtoError;
use moq_quinn_proto::{Connection, ConnectionEvent, ConnectionHandle, EndpointEvent};
use observability::ObservabilityHub;
use server_utils::{auth::AdmissionService, playback::Playback};
use stream_center::{control::StreamControl, stream_center::StreamCenterHandle};
use tokio::{sync::mpsc, time};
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
    handle: ConnectionHandle,
    sockets: BoundMoqSockets,
    send_failures: FailureCount,
    driver: QuicMoqConnectionDriver,
    rx: mpsc::Receiver<SessionInput>,
    control: mpsc::Receiver<ConnectionEvent>,
    ep_tx: mpsc::Sender<EndpointFeedback>,
    obs_hub: ObservabilityHub,
    bindings: SessionBindings,
    admissions: binding::Admissions,
    drain_until: Option<time::Instant>,
}

impl MoqSessionTask {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        now: Instant,
        handle: ConnectionHandle,
        peer_addr: SocketAddr,
        conn: Connection,
        wt_path_prefix: String,
        moqt_cfg: MoqtEngineConfig,
        sockets: BoundMoqSockets,
        rx: mpsc::Receiver<SessionInput>,
        control: mpsc::Receiver<ConnectionEvent>,
        ep_tx: mpsc::Sender<EndpointFeedback>,
        center: StreamCenterHandle,
        auth: AdmissionService,
        playback: Playback,
        timelines: Timelines,
        obs_hub: ObservabilityHub,
    ) -> Self {
        Self {
            handle,
            sockets,
            send_failures: FailureCount::default(),
            driver: QuicMoqConnectionDriver::new(now, conn, wt_path_prefix, moqt_cfg)
                .with_browser_origins(auth.browser_origins().clone()),
            rx,
            control,
            ep_tx,
            obs_hub,
            bindings: SessionBindings::new(peer_addr, center, auth, playback, timelines),
            admissions: binding::Admissions::default(),
            drain_until: None,
        }
    }

    pub async fn run(mut self) {
        let mut tx_buf = Vec::with_capacity(65536);
        let mut stats_tick = time::interval(Duration::from_millis(250));
        stats_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        let mut handoff_until = None;

        // Initial drive for server handshake flight
        let mut next_deadline = match self.step_and_flush(&mut tx_buf).await {
            Break(reason) => return self.cleanup(reason.label()).await,
            Continue(dl) => dl,
        };

        let close_reason = loop {
            if self.admissions.is_idle() {
                self.bindings.retire_finished_publication();
            }
            let expiry = self.bindings.expires_at();
            if expiry.is_some_and(|deadline| time::Instant::now() >= deadline) {
                break "grant_expired";
            }
            if self.bindings.is_egress_draining() && self.drain_until.is_none() {
                self.drain_until = Some(time::Instant::now() + SUBSCRIPTION_DRAIN_TIMEOUT);
            }
            if let Some(deadline) = self.drain_until {
                let now = time::Instant::now();
                next_deadline = Some(
                    next_deadline.map_or(deadline.into_std(), |dl| dl.min(deadline.into_std())),
                );
                // Active child streams have their own lifetimes and can keep
                // the connection's delivery queue nonempty indefinitely.
                if self.admissions.is_idle()
                    && (!self.driver.has_pending_delivery()
                        || self.bindings.derived_readers().next().is_some())
                {
                    // A catalog ACK can precede the track requests it enabled.
                    // Give the peer one bounded opportunity to claim the
                    // remaining tracks. Repeated requests cannot restart it.
                    let until = *handoff_until.get_or_insert_with(|| {
                        now.checked_add(self.driver.subscription_handoff_window())
                            .unwrap_or(deadline)
                            .min(deadline)
                    });
                    if now >= until
                        || !self
                            .bindings
                            .egress()
                            .is_some_and(Egress::has_unclaimed_media)
                    {
                        if self.bindings.keep_discovering().await {
                            self.drain_until = None;
                            handoff_until = None;
                            continue;
                        }
                        break "upstream_ended";
                    }
                    next_deadline =
                        Some(next_deadline.map_or(until.into_std(), |dl| dl.min(until.into_std())));
                }
                if now >= deadline {
                    tracing::warn!(operation = "moq.drain", code = "moq.drain_timeout", session = %self.bindings.session_id,
                        timeout_ms = SUBSCRIPTION_DRAIN_TIMEOUT.as_millis() as u64, "MoQ final delivery was not acknowledged");
                    break "upstream_failed";
                }
            }
            let sleep_fut = async {
                match next_deadline {
                    Some(dl) => time::sleep_until(time::Instant::from_std(dl)).await,
                    None => std::future::pending::<()>().await,
                }
            };

            let (mut ingest, egress, discovery) = self.bindings.drivers();
            tokio::select! {
                _ = async { time::sleep_until(expiry.unwrap()).await }, if expiry.is_some() => {
                    break "grant_expired";
                }
                event = self.control.recv() => {
                    let Some(event) = event else {
                        break "server_shutdown";
                    };
                    self.driver.handle_connection_event(Instant::now(), event);
                }
                change = discovery.next() => {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        self.bindings.on_discovery(moqt, change);
                    }
                }
                result = self.admissions.next() => {
                    if let Some(moqt)=self.driver.moqt_mut(){
                        self.admissions.complete(&mut self.bindings, moqt, Instant::now(), result);
                    }
                }
                maybe_in = self.rx.recv() => {
                    match maybe_in {
                        Some(SessionInput::ConnectionEvent(ev)) => {
                            self.driver.handle_connection_event(Instant::now(), *ev);
                            for _ in 0..32 {
                                let Ok(SessionInput::ConnectionEvent(next_ev)) = self.rx.try_recv()
                                else {
                                    break;
                                };
                                self.driver.handle_connection_event(Instant::now(), *next_ev);
                            }
                        }
                        None => {
                            break "server_shutdown";
                        }
                    }
                }
                () = egress_ready(egress), if self.drain_until.is_none() => {
                    if let Some(moqt) = self.driver.moqt_mut() {
                        self.bindings.dispatch_pending(moqt);
                    }
                }
                maybe_ctrl = recv_ingest_control(ingest.as_deref_mut()) => {
                    match maybe_ctrl {
                        Some(StreamControl::RequestKeyFrame) => {
                            if let (Some(ingest), Some(moqt)) = (ingest, self.driver.moqt_mut()) {
                                ingest.request_keyframe(moqt);
                            }
                        }
                        Some(_) => {}
                        None => {
                            break "publication_ended";
                        }
                    }
                }
                () = sleep_fut => {
                    let now = Instant::now();
                    self.driver.handle_timeout(now);
                    if let Some(moqt) = self.driver.moqt_mut() { self.bindings.expire_pending_ingest(moqt, now); }
                }
                _ = stats_tick.tick() => {
                    self.sample_telemetry(Instant::now(), false);
                }
            }

            let dl = match self.step_and_flush(&mut tx_buf).await {
                Break(reason) => return self.cleanup(reason.label()).await,
                Continue(dl) => dl,
            };
            next_deadline = dl
                .into_iter()
                .chain(self.drain_until.map(time::Instant::into_std))
                .chain(self.bindings.next_ingest_expiry())
                .min();
        };

        if close_reason == "grant_expired"
            && let Some(moqt) = self.driver.moqt_mut()
        {
            self.bindings
                .finish_egress(moqt, PublishDoneCode::ExpiredAuthToken);
            let _ = self.step_and_flush(&mut tx_buf).await;
        }

        // Local lifecycle exits (grant expiry, publication end, server shutdown)
        // must emit CONNECTION_CLOSE before dropping the endpoint's session.
        let now = Instant::now();
        self.driver.close(now, 0, close_reason);
        self.flush_udp_transmits(now, &mut tx_buf).await;
        self.cleanup(close_reason).await;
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
                    session = %self.bindings.session_id,
                    "WebTransport CONNECT response queued"
                );
            }

            // HTTP/3 alone has no MOQT version. Wait for WT-Protocol selection.
            if self.bindings.obs.is_none()
                && let Some(ul_kind) = self.driver.underlay_kind()
                && let Some(version) = self.driver.negotiated_version()
            {
                let ver = version.to_string();
                self.bindings.obs = Some(MoqSessionObs::register(
                    &self.obs_hub,
                    self.bindings.session_id.clone(),
                    ul_kind,
                    self.driver.alpn().to_owned(),
                    ver,
                    self.bindings.peer_addr,
                ));
            }

            // Drained can accompany ConnectionLost in the same poll. Observe
            // the cause before handing ownership of the handle back.
            if let Some(close) = poll.close_reason {
                let session = self.bindings.session_id.as_str();
                report_close(session, close, poll.failure.as_ref());
            }

            for ep_ev in poll.endpoint_events {
                let is_drained = ep_ev.is_drained();
                let sent = self
                    .ep_tx
                    .send(EndpointFeedback {
                        handle: self.handle,
                        generation: tokio::task::id(),
                        event: ep_ev,
                    })
                    .await;
                if is_drained || sent.is_err() {
                    return Break(poll.close_reason.unwrap_or(if is_drained {
                        ConnectionClose::Local(0)
                    } else {
                        ConnectionClose::ServerShutdown
                    }));
                }
            }

            let had_moqt_events = !poll.moqt_events.is_empty();
            if had_moqt_events && let Some(moqt) = self.driver.moqt_mut() {
                for event in poll.moqt_events {
                    self.admissions
                        .dispatch(&mut self.bindings, moqt, now, event);
                }
            }
            if had_moqt_events {
                self.sample_telemetry(now, false);
            }

            let budget_exhausted = self.flush_udp_transmits(Instant::now(), tx_buf).await;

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

    async fn flush_udp_transmits(&mut self, now: Instant, tx_buf: &mut Vec<u8>) -> bool {
        for _ in 0..64 {
            let Some(transmit) = self.driver.poll_transmit(now, 1, tx_buf) else {
                return false;
            };
            self.sockets
                .send(&transmit, tx_buf, &mut self.send_failures)
                .await;
        }
        true
    }

    fn sample_telemetry(&mut self, now: Instant, force: bool) {
        if !self
            .bindings
            .obs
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
        let mut active_pubs = 0usize;

        for reader in self
            .bindings
            .egress()
            .into_iter()
            .chain(self.bindings.derived_readers())
        {
            tracks.extend(reader.snapshots());
        }
        let active_subs = tracks.len();
        if let Some(ingest) = self.bindings.ingest() {
            namespaces.push(ingest.namespace.to_string());
            tracks.extend(ingest.snapshots());
            active_pubs = tracks.len() - active_subs;
        }
        let Some(obs) = &mut self.bindings.obs else {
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

    async fn cleanup(mut self, reason: &str) {
        self.sample_telemetry(Instant::now(), true);
        let obs = self.bindings.obs.take();
        self.admissions.tasks.abort_all();
        while let Some(result) = self.admissions.tasks.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                log_task_exit!("moq.admission", &error);
            }
        }
        self.bindings.close().await;
        if let Some(obs) = obs {
            obs.close(reason);
        }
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

async fn egress_ready(egress: Option<&mut Egress>) {
    match egress {
        Some(eg) => eg.timeline.ready().await,
        None => std::future::pending().await,
    }
}

async fn recv_ingest_control(ingest: Option<&mut Ingest>) -> Option<StreamControl> {
    match ingest {
        Some(ing) => ing.publication.recv_control().await,
        None => std::future::pending().await,
    }
}
