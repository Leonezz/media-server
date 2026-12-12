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
use server_utils::auth::SharedAuthMiddleware;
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

pub enum SessionInput {
    ConnectionEvent(Box<ConnectionEvent>),
    Shutdown,
}

pub struct EndpointFeedback {
    pub handle: ConnectionHandle,
    pub event: EndpointEvent,
}

pub struct MoqSessionTask {
    handle: ConnectionHandle,
    udp_v4: Option<Arc<UdpSocket>>,
    udp_v6: Option<Arc<UdpSocket>>,
    driver: QuicMoqConnectionDriver,
    rx: mpsc::Receiver<SessionInput>,
    ep_tx: mpsc::UnboundedSender<EndpointFeedback>,
    obs_hub: ObservabilityHub,
    bindings: SessionBindings,
}

impl MoqSessionTask {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        handle: ConnectionHandle,
        peer_addr: SocketAddr,
        conn: Connection,
        wt_path_prefix: String,
        moqt_cfg: MoqtEngineConfig,
        udp_v4: Option<Arc<UdpSocket>>,
        udp_v6: Option<Arc<UdpSocket>>,
        rx: mpsc::Receiver<SessionInput>,
        ep_tx: mpsc::UnboundedSender<EndpointFeedback>,
        center: StreamCenterHandle,
        auth: SharedAuthMiddleware,
        obs_hub: ObservabilityHub,
    ) -> Self {
        Self {
            handle,
            udp_v4,
            udp_v6,
            driver: QuicMoqConnectionDriver::new(conn, wt_path_prefix, moqt_cfg),
            rx,
            ep_tx,
            obs_hub,
            bindings: SessionBindings::new(peer_addr, center, auth),
        }
    }

    pub async fn run(mut self) {
        let mut tx_buf = Vec::with_capacity(65536);
        let mut stats_tick = time::interval(Duration::from_millis(250));
        stats_tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);

        let mut close_reason = "closed".to_owned();

        // Initial drive for server handshake flight
        let (terminated, mut next_deadline) =
            self.step_and_flush(&mut tx_buf, &mut close_reason).await;
        if terminated {
            self.cleanup(&close_reason).await;
            return;
        }

        loop {
            let sleep_fut = async {
                match next_deadline {
                    Some(dl) => time::sleep_until(time::Instant::from_std(dl)).await,
                    None => std::future::pending::<()>().await,
                }
            };

            let (ingest, egress) = self.bindings.receivers();
            tokio::select! {
                biased;

                maybe_in = self.rx.recv() => {
                    match maybe_in {
                        Some(SessionInput::ConnectionEvent(ev)) => {
                            self.driver.handle_connection_event(*ev);
                        }
                        Some(SessionInput::Shutdown) | None => {
                            close_reason = "server_shutdown".to_owned();
                            break;
                        }
                    }
                }
                maybe_frame = recv_egress_frame(egress) => {
                    let frame = match maybe_frame {
                        Ok(Some(frame)) => frame,
                        Ok(None) => {
                            close_reason = "upstream_ended".to_owned();
                            break;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "MoQ subscription failed");
                            close_reason = "upstream_failed".to_owned();
                            break;
                        }
                    };
                    if let Some(moqt) = self.driver.moqt_mut()
                        && let Err(error) = self.bindings.dispatch_batch(moqt, frame)
                    {
                        tracing::warn!(%error, "MoQ subscription failed");
                        close_reason = "upstream_failed".to_owned();
                        break;
                    }
                }
                maybe_ctrl = recv_ingest_control(ingest) => {
                    match maybe_ctrl {
                        Some(StreamControl::RequestKeyFrame) => tracing::debug!(session = %self.bindings.session_id, "MoQ publisher received a keyframe request"),
                        Some(_) => {}
                        None => {
                            close_reason = "publication_ended".to_owned();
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

            let (done, dl) = self.step_and_flush(&mut tx_buf, &mut close_reason).await;
            next_deadline = dl;
            if done {
                break;
            }
        }

        self.cleanup(&close_reason).await;
    }

    /// Drive Sans-I/O engines, process high-level MOQT events, and transmit outgoing UDP datagrams.
    /// Returns `(terminated, next_timeout)`.
    async fn step_and_flush(
        &mut self,
        tx_buf: &mut Vec<u8>,
        close_reason: &mut String,
    ) -> (bool, Option<Instant>) {
        let mut last_deadline;
        loop {
            let now = Instant::now();
            let poll = self.driver.drive(now);
            last_deadline = poll.next_timeout;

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
                let _ = self.ep_tx.send(EndpointFeedback {
                    handle: self.handle,
                    event: ep_ev,
                });
                if is_drained {
                    if let Some(r) = poll.close_reason {
                        *close_reason = r;
                    }
                    return (true, None);
                }
            }

            let had_moqt_events = !poll.moqt_events.is_empty();
            if let Some(moqt) = self.driver.moqt_mut() {
                for event in poll.moqt_events {
                    self.bindings.handle_event(moqt, now, event).await;
                }
            }
            if had_moqt_events {
                self.sample_telemetry(now, true);
            }

            self.flush_udp_transmits(Instant::now(), tx_buf).await;

            if poll.is_closed {
                if let Some(r) = poll.close_reason {
                    *close_reason = r;
                }
                return (true, None);
            }

            if !had_moqt_events {
                break;
            }
        }

        (false, last_deadline)
    }

    async fn flush_udp_transmits(&mut self, now: Instant, tx_buf: &mut Vec<u8>) {
        while let Some(transmit) = self.driver.poll_transmit(now, 1, tx_buf) {
            self.send_udp_transmit(&transmit, tx_buf).await;
        }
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
        if self.bindings.obs.is_none() {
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
            force,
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
