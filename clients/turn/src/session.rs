//! Thin single-loop Tokio TURN UDP client session driving [`TurnClientEngine`]
//! with zero-cost [`WireTap`] telemetry.

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use tokio::{net::UdpSocket, sync::mpsc};
use tokio_util::bytes::Bytes;

use client_utils::tap::{
    NoopTap, TapDir, TapEvent, TapHandshakeEvent, TapSequencer, TapTransportKind, WireTap,
};

use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame};

use crate::{
    engine::{TurnClientConfig, TurnClientEngine, TurnClientEvent, TurnClientPoll},
    errors::{TurnClientError, TurnClientResult},
    obs::TurnClientObs,
};

#[derive(Debug)]
pub enum TurnSessionCommand {
    SendToPeer {
        peer_addr: SocketAddr,
        payload: Bytes,
    },
    Deallocate,
}

#[derive(Debug, Clone)]
pub struct RelayedPeerDatagram {
    pub peer_addr: SocketAddr,
    pub payload: Bytes,
}

/// Handle to a running [`TurnClientSession`].
#[derive(Debug, Clone)]
pub struct TurnClientHandle {
    relayed_addr: SocketAddr,
    mapped_addr: Option<SocketAddr>,
    cmd_tx: mpsc::Sender<TurnSessionCommand>,
}

impl TurnClientHandle {
    pub fn relayed_addr(&self) -> SocketAddr {
        self.relayed_addr
    }

    pub fn mapped_addr(&self) -> Option<SocketAddr> {
        self.mapped_addr
    }

    pub async fn send_to_peer(
        &self,
        peer_addr: SocketAddr,
        payload: impl Into<Bytes>,
    ) -> TurnClientResult<()> {
        self.cmd_tx
            .send(TurnSessionCommand::SendToPeer {
                peer_addr,
                payload: payload.into(),
            })
            .await
            .map_err(|_| TurnClientError::Closed)
    }

    /// Enqueue deallocation. Await the session driver to observe local write
    /// completion. A UDP write does not confirm a server-side release.
    pub async fn deallocate(&self) -> TurnClientResult<()> {
        self.cmd_tx
            .send(TurnSessionCommand::Deallocate)
            .await
            .map_err(|_| TurnClientError::Closed)
    }
}

/// Thin single-loop Tokio TURN UDP client session (zero internal spawned tasks; caller drives `run().await`).
pub struct TurnClientSession<T: WireTap = NoopTap> {
    socket: UdpSocket,
    engine: TurnClientEngine,
    cmd_rx: mpsc::Receiver<TurnSessionCommand>,
    inbound_tx: mpsc::Sender<RelayedPeerDatagram>,
    tap: T,
    obs: TurnClientObs,
    seq: TapSequencer,
    dropped: FailureCount,
}

impl TurnClientSession<NoopTap> {
    pub async fn allocate(
        local_bind: SocketAddr,
        config: TurnClientConfig,
    ) -> TurnClientResult<(TurnClientHandle, mpsc::Receiver<RelayedPeerDatagram>, Self)> {
        Self::allocate_with_tap(local_bind, config, NoopTap).await
    }
}

impl<T: WireTap> TurnClientSession<T> {
    /// Bind `local_bind`, complete TURN `ALLOCATE` (including `401` challenge-response),
    /// and return `(TurnClientHandle, inbound_peer_rx, TurnClientSession)` ready for `session.run().await`.
    pub async fn allocate_with_tap(
        local_bind: SocketAddr,
        config: TurnClientConfig,
        tap: T,
    ) -> TurnClientResult<(TurnClientHandle, mpsc::Receiver<RelayedPeerDatagram>, Self)> {
        Self::allocate_with_tap_and_obs(local_bind, config, tap, TurnClientObs::noop()).await
    }

    /// Like [`Self::allocate_with_tap`], reporting lifecycle, RTT, and byte counters to `obs`.
    pub async fn allocate_with_tap_and_obs(
        local_bind: SocketAddr,
        config: TurnClientConfig,
        mut tap: T,
        mut obs: TurnClientObs,
    ) -> TurnClientResult<(TurnClientHandle, mpsc::Receiver<RelayedPeerDatagram>, Self)> {
        if !config.tx_config.is_representable(config.reliable_transport) {
            return Err(TurnClientError::InvalidTimeout);
        }
        let socket = UdpSocket::bind(local_bind)
            .await
            .ctx(TurnClientError::Io, |e| {
                frame!(
                    "turn.bind",
                    port = local_bind.port(),
                    ipv6 = local_bind.is_ipv6()
                )
                .with_reason(e.diagnostic())
            })?;
        let server_addr = config.server_addr;
        let mut engine = TurnClientEngine::new(config);
        let seq = TapSequencer::new();

        let initial_pkt = engine
            .start_allocate(Instant::now())
            .ctx(TurnClientError::Encoding, |e| {
                frame!("turn.allocate").with_reason(e.diagnostic())
            })?;
        socket
            .send_to(&initial_pkt, server_addr)
            .await
            .ctx(TurnClientError::Io, |e| {
                frame!("turn.allocate_send", bytes = initial_pkt.len()).with_reason(e.diagnostic())
            })?;
        obs.on_tx_bytes(initial_pkt.len());
        if T::ENABLED {
            tap.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                    stage: "allocate_tx",
                    server_addr,
                    relayed_addr: None,
                    detail: format!("len={}", initial_pkt.len()),
                }),
            );
        }

        let mut recv_buf = vec![0u8; 4096];
        let (relayed_addr, mapped_addr) = loop {
            let next_deadline = engine
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(5));
            let poll = tokio::select! {
                recv = socket.recv_from(&mut recv_buf) => {
                    let (n, src) = recv.ctx(TurnClientError::Io, |e|
                        frame!("turn.allocate_receive").with_reason(e.diagnostic()))?;
                    obs.on_rx_bytes(n);
                    engine.handle_packet(Instant::now(), src, &recv_buf[..n])
                }
                _ = tokio::time::sleep_until(next_deadline.into()) =>
                    engine.handle_timeout(Instant::now()),
            };
            for tx in &poll.transmits {
                socket
                    .send_to(tx, server_addr)
                    .await
                    .ctx(TurnClientError::Io, |e| {
                        frame!("turn.allocate_retry", bytes = tx.len()).with_reason(e.diagnostic())
                    })?;
                obs.on_tx_bytes(tx.len());
            }
            let mut allocated = None;
            for ev in poll.events {
                obs.on_event(Instant::now(), &engine, &ev);
                match ev {
                    TurnClientEvent::Allocated {
                        relayed_addr,
                        mapped_addr,
                        lifetime,
                        ..
                    } => {
                        if T::ENABLED {
                            tap.on_event(
                                Instant::now(),
                                TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                                    stage: "allocated",
                                    server_addr,
                                    relayed_addr: Some(relayed_addr),
                                    detail: format!("lifetime={}s", lifetime.as_secs()),
                                }),
                            );
                        }
                        allocated = Some((relayed_addr, mapped_addr));
                    }
                    TurnClientEvent::Failed { error } => {
                        obs.close("turn.client_failed");
                        return Err(error);
                    }
                    _ => {}
                }
            }
            if let Some(res) = allocated {
                break res;
            }
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (inbound_tx, inbound_rx) = mpsc::channel(128);
        let handle = TurnClientHandle {
            relayed_addr,
            mapped_addr,
            cmd_tx,
        };
        let session = Self {
            socket,
            engine,
            cmd_rx,
            inbound_tx,
            tap,
            obs,
            seq,
            dropped: FailureCount::default(),
        };
        Ok((handle, inbound_rx, session))
    }

    /// Run the single-loop TURN relay & maintenance driver until deallocation or error.
    pub async fn run(mut self) -> TurnClientResult<()> {
        let result = self.run_inner().await;
        self.obs.close(if result.is_ok() {
            "turn.client_closed"
        } else {
            "turn.client_failed"
        });
        result
    }

    async fn run_inner(&mut self) -> TurnClientResult<()> {
        let server_addr = self.engine.server_addr();
        let mut recv_buf = vec![0u8; 65_536];

        loop {
            let next_deadline = self
                .engine
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(30));

            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(TurnSessionCommand::SendToPeer { peer_addr, payload }) => {
                            let now = Instant::now();
                            let ch = self.engine.confirmed_channel_for_peer(peer_addr);
                            let pkts = self.engine.send_to_peer(now, peer_addr, &payload)
                                .ctx(TurnClientError::Encoding, |e|
                                    frame!("turn.relay", bytes = payload.len(), channel_bound = ch.is_some()).with_reason(e.diagnostic()))?;
                            for pkt in &pkts {
                                self.socket.send_to(pkt, server_addr).await.ctx(TurnClientError::Io, |e|
                                    frame!("turn.relay_send", bytes = pkt.len()).with_reason(e.diagnostic()))?;
                                self.obs.on_tx_bytes(pkt.len());
                            }
                            if T::ENABLED {
                                let id = self.seq.next_unit_id();
                                self.tap.on_event(
                                    now,
                                    TapEvent::TransportUnit {
                                        id,
                                        direction: TapDir::Tx,
                                        kind: TapTransportKind::TurnData {
                                            peer_addr,
                                            channel_number: ch,
                                        },
                                        payload,
                                    },
                                );
                            }
                        }
                        Some(TurnSessionCommand::Deallocate) | None => {
                            let now = Instant::now();
                            if let Some(pkt) = self.engine.start_deallocate(now)
                                .ctx(TurnClientError::Encoding, |e| frame!("turn.deallocate").with_reason(e.diagnostic()))? {
                                self.socket.send_to(&pkt, server_addr).await.ctx(TurnClientError::Io, |e|
                                    frame!("turn.deallocate_send", bytes = pkt.len()).with_reason(e.diagnostic()))?;
                                self.obs.on_tx_bytes(pkt.len());
                            }
                            if T::ENABLED {
                                self.tap.on_event(
                                    now,
                                    TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                                        stage: "deallocate",
                                        server_addr,
                                        relayed_addr: self.engine.relayed_addr(),
                                        detail: String::new(),
                                    }),
                                );
                            }
                            return Ok(());
                        }
                    }
                }
                recv = self.socket.recv_from(&mut recv_buf) => {
                    let (n, src) = recv.ctx(TurnClientError::Io, |e|
                        frame!("turn.receive").with_reason(e.diagnostic()))?;
                    self.obs.on_rx_bytes(n);
                    let now = Instant::now();
                    let poll = self.engine.handle_packet(now, src, &recv_buf[..n]);
                    if self.dispatch_poll(now, server_addr, poll).await? {
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    let now = Instant::now();
                    let poll = self.engine.handle_timeout(now);
                    if self.dispatch_poll(now, server_addr, poll).await? {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn dispatch_poll(
        &mut self,
        now: Instant,
        server_addr: SocketAddr,
        poll: TurnClientPoll,
    ) -> TurnClientResult<bool> {
        for tx in &poll.transmits {
            self.socket
                .send_to(tx, server_addr)
                .await
                .ctx(TurnClientError::Io, |e| {
                    frame!("turn.control_send", bytes = tx.len()).with_reason(e.diagnostic())
                })?;
            self.obs.on_tx_bytes(tx.len());
        }
        for ev in poll.events {
            self.obs.on_event(now, &self.engine, &ev);
            match ev {
                TurnClientEvent::PeerData { peer_addr, data } => {
                    let payload = Bytes::from(data);
                    if T::ENABLED {
                        let id = self.seq.next_unit_id();
                        let ch = self.engine.confirmed_channel_for_peer(peer_addr);
                        self.tap.on_event(
                            now,
                            TapEvent::TransportUnit {
                                id,
                                direction: TapDir::Rx,
                                kind: TapTransportKind::TurnData {
                                    peer_addr,
                                    channel_number: ch,
                                },
                                payload: payload.clone(),
                            },
                        );
                    }
                    // UDP delivery is lossy. A stalled consumer must not block
                    // refreshes, channel renewal, or explicit deallocation.
                    match self
                        .inbound_tx
                        .try_send(RelayedPeerDatagram { peer_addr, payload })
                    {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(packet)) => {
                            if let Some(count) = self.dropped.record() {
                                tracing::warn!(
                                    operation = "turn.deliver",
                                    code = "queue.full",
                                    count,
                                    capacity = self.inbound_tx.max_capacity(),
                                    bytes = packet.payload.len(),
                                    "TURN consumer is behind, dropping relayed datagram"
                                );
                            }
                        }
                        // A send-only user can drop the receive half independently.
                        Err(mpsc::error::TrySendError::Closed(_)) => {}
                    }
                }
                TurnClientEvent::ChannelBound {
                    channel_number,
                    peer_addr,
                } => {
                    if T::ENABLED {
                        self.tap.on_event(
                            now,
                            TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                                stage: "channel_bound",
                                server_addr,
                                relayed_addr: self.engine.relayed_addr(),
                                detail: format!("ch=0x{channel_number:04x} peer={peer_addr}"),
                            }),
                        );
                    }
                }
                TurnClientEvent::Closed => return Ok(true),
                TurnClientEvent::Failed { error } => return Err(error),
                _ => {}
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::tap::MemoryTap;
    use stun_formats::{
        attributes::rfc8489::{Nonce, Realm, XorMappedAddress},
        builder::Signing,
        message::Message as StunMessage,
    };
    use turn_formats::{
        attributes::rfc8656::{Data, Lifetime, XorPeerAddress, XorRelayedAddress},
        methods,
    };

    #[tokio::test]
    async fn test_turn_client_session_allocate_relay_and_wire_tap() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let relay_addr: SocketAddr = "127.0.0.1:55111".parse().unwrap();
        let peer_addr: SocketAddr = "127.0.0.1:59999".parse().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let key = utils::crypto::hash::md5_hash(b"bob:yams.turn:pass");

            // 1. Unauthed ALLOCATE -> 401
            let (n1, client_addr) = server_sock.recv_from(&mut buf).await.unwrap();
            let req1 = StunMessage::decode(&buf[..n1]).unwrap();
            let err401 = StunMessage::error_response(&req1)
                .attr(&stun_formats::attributes::rfc8489::ErrorCode::new(
                    stun_formats::error_codes::ERROR_CODE_UNAUTHENTICATED,
                ))
                .unwrap()
                .attr(&Realm("yams.turn".into()))
                .unwrap()
                .attr(&Nonce("n1".into()))
                .unwrap()
                .finish(Signing::fingerprint())
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&err401, client_addr).await.unwrap();

            // 2. Authed ALLOCATE -> 200 OK
            let (n2, _) = server_sock.recv_from(&mut buf).await.unwrap();
            let req2 = StunMessage::decode(&buf[..n2]).unwrap();
            let ok200 = StunMessage::success_response(&req2)
                .attr(&XorRelayedAddress::new(relay_addr))
                .unwrap()
                .attr(&XorMappedAddress(client_addr))
                .unwrap()
                .attr(&Lifetime::new(600))
                .unwrap()
                .finish(Signing::fingerprint().with_integrity_key(&key))
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&ok200, client_addr).await.unwrap();

            // 3. Receive CHANNEL-BIND + SEND Indication -> reply CHANNEL-BIND OK + DATA Indication
            let (n3, _) = server_sock.recv_from(&mut buf).await.unwrap();
            let ch_req = StunMessage::decode(&buf[..n3]).unwrap();
            assert_eq!(ch_req.message_method(), methods::CHANNEL_BIND);
            let (_n4, _) = server_sock.recv_from(&mut buf).await.unwrap();

            let ch_ok = StunMessage::success_response(&ch_req)
                .finish(Signing::fingerprint().with_integrity_key(&key))
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&ch_ok, client_addr).await.unwrap();

            let data_ind = StunMessage::indication(
                methods::DATA,
                stun_formats::header::TransactionId::new_random(),
            )
            .attr(&XorPeerAddress::new(peer_addr))
            .unwrap()
            .attr(&Data::new(b"pong-from-peer".to_vec()))
            .unwrap()
            .finish(Signing::default())
            .unwrap()
            .encode()
            .unwrap();
            server_sock.send_to(&data_ind, client_addr).await.unwrap();
        });

        let tap = MemoryTap::new();
        let hub = observability::ObservabilityHub::with_defaults();
        let obs = TurnClientObs::register(&hub, server_addr);
        let cfg = TurnClientConfig::new(server_addr, "bob", "pass");
        let (handle, mut rx, mut session) = TurnClientSession::allocate_with_tap_and_obs(
            "127.0.0.1:0".parse().unwrap(),
            cfg,
            tap.clone(),
            obs,
        )
        .await
        .unwrap();
        assert_eq!(handle.relayed_addr(), relay_addr);

        let capacity = session.inbound_tx.max_capacity();
        let flood = TurnClientPoll {
            events: (0..=capacity)
                .map(|_| TurnClientEvent::PeerData {
                    peer_addr,
                    data: vec![],
                })
                .collect(),
            ..Default::default()
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            session.dispatch_poll(Instant::now(), server_addr, flood),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(rx.len(), capacity);
        assert_eq!(session.dropped.total(), 1);
        for _ in 0..capacity {
            rx.try_recv().unwrap();
        }
        let runner = tokio::spawn(session.run());
        handle
            .send_to_peer(peer_addr, Bytes::from_static(b"ping-to-peer"))
            .await
            .unwrap();

        let inbound = rx.recv().await.unwrap();
        assert_eq!(inbound.peer_addr, peer_addr);
        assert_eq!(&inbound.payload[..], b"pong-from-peer");

        handle.deallocate().await.unwrap();
        runner.await.unwrap().unwrap();
        server_task.await.unwrap();

        let nodes = hub.list_nodes(Some("turn_client"), true);
        assert_eq!(nodes.len(), 1);
        let snap = &nodes[0].snapshot;
        assert_eq!(
            snap.get("relayed_addr").and_then(|v| v.as_str()),
            Some("127.0.0.1:55111")
        );
        assert!(
            snap.get("tx_total_bytes")
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n > 0)
        );
        assert!(
            snap.get("rx_total_bytes")
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n > 0)
        );

        let events = tap.snapshot();
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::TurnLifecycle {
                stage: "allocated",
                ..
            })
        )));
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind: TapTransportKind::TurnData { .. },
                ..
            }
        )));
    }

    #[tokio::test]
    async fn unrepresentable_tx_config_fails_before_binding_socket() {
        let occupied = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        for tx_config in [
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::ZERO,
                ..Default::default()
            },
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::from_millis(500),
                max_transmissions: 1,
                rm_multiplier: 0,
                ..Default::default()
            },
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::from_secs(250_000_000),
                max_transmissions: 7,
                rm_multiplier: 16,
                ..Default::default()
            },
            stun_proto::tx_pool::StunTxConfig {
                initial_rto: Duration::MAX,
                ..Default::default()
            },
        ] {
            let mut cfg = TurnClientConfig::new("127.0.0.1:3478".parse().unwrap(), "u", "p");
            cfg.tx_config = tx_config;
            let Err(err) = TurnClientSession::allocate(occupied.local_addr().unwrap(), cfg).await
            else {
                panic!("expected InvalidTimeout");
            };
            assert!(matches!(err, TurnClientError::InvalidTimeout), "{err:?}");
        }
    }
}
