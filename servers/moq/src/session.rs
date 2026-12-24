//! QUIC connection task. Stream binding and per-direction media state live in
//! the child modules and can run against the MOQT engine without network I/O.
mod binding;
mod egress;
mod ingest;
#[cfg(test)]
mod tests;

use std::{
    net::SocketAddr,
    ops::ControlFlow::{self, Break, Continue},
    time::{Duration, Instant},
};

use observability::ObservabilityHub;
use quinn_proto::{Connection, ConnectionEvent, ConnectionHandle, EndpointEvent};
use server_utils::{auth::AdmissionService, playback::Playback};
use stream_center::{
    control::StreamControl, errors::StreamCenterResult, gop::MediaFrame,
    stream_center::StreamCenterHandle,
};
use tokio::{sync::mpsc, time};
use yams_diagnostics::{FailureCount, log_failure, log_task_exit};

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
            bindings: SessionBindings::new(peer_addr, center, auth, playback),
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
            let expiry = self.bindings.expires_at();
            if expiry.is_some_and(|deadline| time::Instant::now() >= deadline) {
                break "grant_expired";
            }
            if let Some(deadline) = self.drain_until {
                let now = time::Instant::now();
                if !self.driver.has_pending_subgroups() && self.admissions.is_idle() {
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

            let (mut ingest, egress) = self.bindings.receivers();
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
                maybe_frame = recv_egress_frame(egress), if self.drain_until.is_none() => {
                    match maybe_frame {
                        Ok(Some(frame)) => {
                            if let Some(moqt) = self.driver.moqt_mut()
                                && let Err(error) = self.bindings.dispatch_batch(moqt, frame)
                            {
                                log_failure!(WARN, "moq.dispatch", &error, error.reason(), "MoQ delivery failed", session = self.bindings.session_id.as_str());
                                break "upstream_failed";
                            }
                        }
                        Ok(None) => {
                            // CONNECTION_CLOSE is not ordered after stream data.
                            // Only signal clean EOF after the peer ACKs the tail.
                            if let Some(moqt) = self.driver.moqt_mut() {
                                self.bindings.mark_egress_ended(moqt);
                            }
                            self.drain_until = Some(time::Instant::now() + SUBSCRIPTION_DRAIN_TIMEOUT);
                        }
                        Err(error) => {
                            log_failure!(WARN, "moq.receive", &error, error.reason(), "MoQ subscription failed", session = self.bindings.session_id.as_str());
                            break "upstream_failed";
                        }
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
                    self.bindings.expire_pending_ingest(now);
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

            // Register observability node as soon as TLS ALPN negotiation completes
            if self.bindings.obs.is_none()
                && let Some(ul_kind) = self.driver.underlay_kind()
            {
                let ver = self
                    .driver
                    .negotiated_version()
                    .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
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
                if let Some(error) = &poll.failure {
                    log_failure!(
                        DEBUG,
                        "moq.session",
                        error,
                        close.reason(),
                        "MoQ framing failed",
                        session = session,
                        close = close.label()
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
        let mut active_subs = 0usize;
        let mut active_pubs = 0usize;

        if let Some(egress) = self.bindings.egress() {
            tracks.extend(egress.snapshots());
            active_subs = tracks.len();
        }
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

async fn recv_egress_frame(egress: Option<&mut Egress>) -> StreamCenterResult<Option<MediaFrame>> {
    match egress {
        Some(eg) => eg.subscription.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_ingest_control(ingest: Option<&mut Ingest>) -> Option<StreamControl> {
    match ingest {
        Some(ing) => ing.publication.recv_control().await,
        None => std::future::pending().await,
    }
}
