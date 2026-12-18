//! QUIC connection task. Stream binding and per-direction media state live in
//! the child modules and can run against the MOQT engine without network I/O.
mod binding;
mod egress;
mod ingest;
#[cfg(test)]
mod tests;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use observability::ObservabilityHub;
use quinn_proto::{Connection, ConnectionEvent, ConnectionHandle, EndpointEvent, Transmit};
use server_utils::auth::AdmissionService;
use stream_center::{
    control::StreamControl, errors::StreamCenterResult, gop::MediaFrame,
    stream_center::StreamCenterHandle,
};
use tokio::{net::UdpSocket, sync::mpsc, time};

use self::{binding::SessionBindings, egress::Egress, ingest::Ingest};
use crate::{
    engine::{connection_driver::QuicMoqConnectionDriver, moqt_engine::MoqtEngineConfig},
    obs::MoqSessionObs,
};

// Bound the final QUIC acknowledgement wait even if unrelated control
// traffic keeps the connection alive after the publication has ended.
const SUBSCRIPTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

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
    udp_v4: Option<Arc<UdpSocket>>,
    udp_v6: Option<Arc<UdpSocket>>,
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
    pub fn new(
        now: Instant,
        handle: ConnectionHandle,
        peer_addr: SocketAddr,
        conn: Connection,
        wt_path_prefix: String,
        moqt_cfg: MoqtEngineConfig,
        udp_v4: Option<Arc<UdpSocket>>,
        udp_v6: Option<Arc<UdpSocket>>,
        rx: mpsc::Receiver<SessionInput>,
        control: mpsc::Receiver<ConnectionEvent>,
        ep_tx: mpsc::Sender<EndpointFeedback>,
        center: StreamCenterHandle,
        auth: AdmissionService,
        obs_hub: ObservabilityHub,
    ) -> Self {
        Self {
            handle,
            udp_v4,
            udp_v6,
            driver: QuicMoqConnectionDriver::new(now, conn, wt_path_prefix, moqt_cfg)
                .with_browser_origins(auth.browser_origins().clone()),
            rx,
            control,
            ep_tx,
            obs_hub,
            bindings: SessionBindings::new(peer_addr, center, auth),
            admissions: binding::Admissions::default(),
            drain_until: None,
        }
    }

    pub async fn run(mut self) {
        let mut tx_buf = Vec::with_capacity(65536);
        let mut stats_tick = time::interval(Duration::from_millis(250));
        stats_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        let mut close_reason = "closed";
        let mut handoff_until = None;

        // Initial drive for server handshake flight
        let (terminated, mut next_deadline) = self.step_and_flush(&mut tx_buf).await;
        if terminated {
            self.cleanup(close_reason).await;
            return;
        }

        loop {
            let expiry = self.bindings.expires_at();
            if expiry.is_some_and(|deadline| time::Instant::now() >= deadline) {
                close_reason = "grant_expired";
                break;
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
                        close_reason = "upstream_ended";
                        break;
                    }
                    next_deadline =
                        Some(next_deadline.map_or(until.into_std(), |dl| dl.min(until.into_std())));
                }
                if now >= deadline {
                    close_reason = "upstream_failed";
                    break;
                }
            }
            let sleep_fut = async {
                match next_deadline {
                    Some(dl) => time::sleep_until(time::Instant::from_std(dl)).await,
                    None => std::future::pending::<()>().await,
                }
            };

            let (ingest, egress) = self.bindings.receivers();
            tokio::select! {
                _ = async { time::sleep_until(expiry.unwrap()).await }, if expiry.is_some() => {
                    close_reason = "grant_expired";
                    break;
                }
                event = self.control.recv() => {
                    let Some(event) = event else {
                        close_reason = "server_shutdown";
                        break;
                    };
                    self.driver.handle_connection_event(Instant::now(), event);
                }
                result = self.admissions.next() => {
                    if let Some(moqt)=self.driver.moqt_mut(){
                        self.admissions.complete(&mut self.bindings,moqt,result);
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
                            close_reason = "server_shutdown";
                            break;
                        }
                    }
                }
                maybe_frame = recv_egress_frame(egress), if self.drain_until.is_none() => {
                    match maybe_frame {
                        Ok(Some(frame)) => {
                            if let Some(moqt) = self.driver.moqt_mut()
                                && let Err(error) = self.bindings.dispatch_batch(moqt, frame)
                            {
                                tracing::warn!(%error, "MoQ subscription failed");
                                close_reason = "upstream_failed";
                                break;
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
                            tracing::warn!(%error, "MoQ subscription failed");
                            close_reason = "upstream_failed";
                            break;
                        }
                    }
                }
                maybe_ctrl = recv_ingest_control(ingest) => {
                    match maybe_ctrl {
                        Some(StreamControl::RequestKeyFrame) => tracing::debug!(session = %self.bindings.session_id, "MoQ publisher received a keyframe request"),
                        Some(_) => {}
                        None => {
                            close_reason = "publication_ended";
                            break;
                        }
                    }
                }
                () = sleep_fut => {
                    self.driver.handle_timeout(Instant::now());
                }
                _ = stats_tick.tick() => {
                    self.sample_telemetry(Instant::now(), false);
                }
            }

            let (done, dl) = self.step_and_flush(&mut tx_buf).await;
            next_deadline = dl
                .into_iter()
                .chain(self.drain_until.map(time::Instant::into_std))
                .min();
            if done {
                break;
            }
        }

        // Local lifecycle exits (grant expiry, publication end, server shutdown)
        // must emit CONNECTION_CLOSE before dropping the endpoint's session.
        let now = Instant::now();
        self.driver.close(now, 0, close_reason);
        self.flush_udp_transmits(now, &mut tx_buf).await;
        self.cleanup(close_reason).await;
    }

    /// Drive Sans-I/O engines, process high-level MOQT events, and transmit outgoing UDP datagrams.
    /// Returns `(terminated, next_timeout)`.
    async fn step_and_flush(&mut self, tx_buf: &mut Vec<u8>) -> (bool, Option<Instant>) {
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
                    return (true, None);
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

            if poll.close_reason.is_some() {
                return (true, None);
            }

            if budget_exhausted {
                return (false, Some(Instant::now()));
            }
            if !had_moqt_events {
                return (false, self.driver.next_timeout());
            }
        }
        (false, Some(Instant::now()))
    }

    async fn flush_udp_transmits(&mut self, now: Instant, tx_buf: &mut Vec<u8>) -> bool {
        for _ in 0..64 {
            let Some(transmit) = self.driver.poll_transmit(now, 1, tx_buf) else {
                return false;
            };
            self.send_udp_transmit(&transmit, tx_buf).await;
        }
        true
    }

    async fn send_udp_transmit(&self, transmit: &Transmit, buf: &[u8]) {
        let payload = &buf[..transmit.size];
        match transmit.destination.ip() {
            IpAddr::V4(_) => {
                if let Some(sock) = &self.udp_v4 {
                    let _ = sock.send_to(payload, transmit.destination).await;
                }
            }
            IpAddr::V6(_) => {
                if let Some(sock) = &self.udp_v6 {
                    let _ = sock.send_to(payload, transmit.destination).await;
                } else if let Some(sock) = &self.udp_v4 {
                    let _ = sock.send_to(payload, transmit.destination).await;
                }
            }
        }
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
        self.admissions.tasks.shutdown().await;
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
