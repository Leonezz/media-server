//! Thin single-loop Tokio STUN Client built directly on Sans-I/O [`StunTransactionPool`]
//! with zero-cost [`WireTap`] raw packet & RTT telemetry.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::{SinkExt, StreamExt};
use tokio::net::{TcpSocket, UdpSocket};
use tokio_util::{bytes::Bytes, codec::Framed};

use client_utils::tap::{NoopTap, TapDir, TapEvent, TapHandshakeEvent, WireTap};
use stun_formats::message::{Message, MessageFramed};
use stun_proto::tx_pool::{CompletedStunTx, StunTransactionPool, StunTxConfig, StunTxTimeoutEvent};
use utils::net::protocol::Protocol;

use crate::errors::{StunClientError, StunClientResult};

#[derive(Debug, Clone)]
pub struct StunClient<T: WireTap = NoopTap> {
    protocol: Protocol,
    local_addr: SocketAddr,
    tx_config: StunTxConfig,
    tap: Arc<Mutex<T>>,
}

impl StunClient<NoopTap> {
    pub fn new(protocol: Protocol, local_addr: SocketAddr) -> Self {
        Self {
            protocol,
            local_addr,
            tx_config: StunTxConfig::default(),
            tap: Arc::new(Mutex::new(NoopTap)),
        }
    }
}

impl<T: WireTap> StunClient<T> {
    pub fn with_tx_config(mut self, tx_config: StunTxConfig) -> Self {
        self.tx_config = tx_config;
        self
    }

    pub fn with_tap<U: WireTap>(self, tap: U) -> StunClient<U> {
        StunClient {
            protocol: self.protocol,
            local_addr: self.local_addr,
            tx_config: self.tx_config,
            tap: Arc::new(Mutex::new(tap)),
        }
    }

    pub fn with_shared_tap<U: WireTap>(self, tap: Arc<Mutex<U>>) -> StunClient<U> {
        StunClient {
            protocol: self.protocol,
            local_addr: self.local_addr,
            tx_config: self.tx_config,
            tap,
        }
    }

    /// Execute a single STUN request-response transaction against `server_addr`.
    pub async fn request(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> StunClientResult<CompletedStunTx<()>> {
        match self.protocol {
            Protocol::Udp => self.request_udp(server_addr, request).await,
            Protocol::Tcp => self.request_tcp(server_addr, request).await,
        }
    }

    fn emit_handshake_tap(&self, now: Instant, event: TapHandshakeEvent) {
        if T::ENABLED
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(now, TapEvent::Handshake(event));
        }
    }

    async fn request_udp(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> StunClientResult<CompletedStunTx<()>> {
        let socket = UdpSocket::bind(self.local_addr).await?;
        let tx_id = *request.transaction_id();
        let raw = Bytes::from(request.encode()?);

        let mut pool = StunTransactionPool::new(self.tx_config);
        let t0 = Instant::now();
        let initial = pool.start_request(t0, tx_id, server_addr, raw, false, ());
        socket.send_to(&initial.bytes, initial.dst).await?;
        self.emit_handshake_tap(
            t0,
            TapHandshakeEvent::StunTransaction {
                tx_id: *tx_id.as_bytes(),
                direction: TapDir::Tx,
                peer_addr: initial.dst,
                is_retransmit: false,
                rtt: None,
                raw: initial.bytes,
            },
        );

        let mut recv_buf = vec![0u8; 4096];
        loop {
            let next_deadline = pool
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));

            tokio::select! {
                recv = socket.recv_from(&mut recv_buf) => {
                    let (n, src_addr) = recv?;
                    let now = Instant::now();
                    let pkt_slice = &recv_buf[..n];
                    if let Ok(msg) = Message::decode(pkt_slice)
                        && let Some(done) = pool.on_response(now, src_addr, msg)
                    {
                        if T::ENABLED {
                            self.emit_handshake_tap(
                                now,
                                TapHandshakeEvent::StunTransaction {
                                    tx_id: *done.tx_id.as_bytes(),
                                    direction: TapDir::Rx,
                                    peer_addr: src_addr,
                                    is_retransmit: false,
                                    rtt: done.rtt,
                                    raw: Bytes::copy_from_slice(pkt_slice),
                                },
                            );
                        }
                        return Ok(done);
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    let now = Instant::now();
                    for ev in pool.handle_timeout(now) {
                        match ev {
                            StunTxTimeoutEvent::Retransmit(transmit) => {
                                socket.send_to(&transmit.bytes, transmit.dst).await?;
                                self.emit_handshake_tap(
                                    now,
                                    TapHandshakeEvent::StunTransaction {
                                        tx_id: *transmit.tx_id.as_bytes(),
                                        direction: TapDir::Tx,
                                        peer_addr: transmit.dst,
                                        is_retransmit: true,
                                        rtt: None,
                                        raw: transmit.bytes,
                                    },
                                );
                            }
                            StunTxTimeoutEvent::TimedOut { .. } => {
                                return Err(StunClientError::Timeout);
                            }
                        }
                    }
                }
            }
        }
    }

    async fn request_tcp(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> StunClientResult<CompletedStunTx<()>> {
        let tcp_socket = if self.local_addr.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        tcp_socket.set_reuseaddr(true)?;
        if self.local_addr.port() != 0 || !self.local_addr.ip().is_unspecified() {
            tcp_socket.bind(self.local_addr)?;
        }
        let connect_t0 = Instant::now();
        let stream = tcp_socket.connect(server_addr).await?;
        let _ = stream.set_nodelay(true);
        if T::ENABLED {
            let local_addr = stream.local_addr()?;
            let connect_dur = connect_t0.elapsed();
            self.emit_handshake_tap(
                Instant::now(),
                TapHandshakeEvent::TcpConnected {
                    local_addr,
                    peer_addr: server_addr,
                    duration: connect_dur,
                },
            );
        }
        let mut framed = Framed::new(stream, MessageFramed);

        let tx_id = *request.transaction_id();
        let raw = Bytes::from(request.encode()?);
        let mut pool = StunTransactionPool::new(self.tx_config);
        let t_send = Instant::now();
        let initial = pool.start_request(t_send, tx_id, server_addr, raw, true, ());
        framed.send(request).await?;
        self.emit_handshake_tap(
            t_send,
            TapHandshakeEvent::StunTransaction {
                tx_id: *tx_id.as_bytes(),
                direction: TapDir::Tx,
                peer_addr: server_addr,
                is_retransmit: false,
                rtt: None,
                raw: initial.bytes,
            },
        );

        let deadline = pool
            .next_timeout()
            .unwrap_or_else(|| Instant::now() + self.tx_config.reliable_timeout);

        loop {
            tokio::select! {
                frame = framed.next() => {
                    match frame {
                        Some(Ok(msg)) => {
                            let now = Instant::now();
                            let raw_rx = if T::ENABLED {
                                msg.encode().ok().map(Bytes::from)
                            } else {
                                None
                            };
                            if let Some(done) = pool.on_response(now, server_addr, msg) {
                                if let Some(raw_bytes) = raw_rx {
                                    self.emit_handshake_tap(
                                        now,
                                        TapHandshakeEvent::StunTransaction {
                                            tx_id: *done.tx_id.as_bytes(),
                                            direction: TapDir::Rx,
                                            peer_addr: server_addr,
                                            is_retransmit: false,
                                            rtt: done.rtt,
                                            raw: raw_bytes,
                                        },
                                    );
                                }
                                return Ok(done);
                            }
                        }
                        Some(Err(err)) => return Err(err.into()),
                        None => return Err(StunClientError::Timeout),
                    }
                }
                _ = tokio::time::sleep_until(deadline.into()) => {
                    return Err(StunClientError::Timeout);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::tap::MemoryTap;
    use stun_formats::{
        attributes::rfc8489::XorMappedAddress, builder::MessageBuilder, header::TransactionId,
    };

    #[tokio::test]
    async fn test_stun_client_udp_retransmit_and_wire_tap() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            // Drop first packet to trigger 1 RTO retransmission!
            let (_n1, _peer1) = server_sock.recv_from(&mut buf).await.unwrap();
            let (n2, peer2) = server_sock.recv_from(&mut buf).await.unwrap();
            let req = Message::decode(&buf[..n2]).unwrap();
            let resp = MessageBuilder::new()
                .binding()
                .success()
                .transaction_id(*req.transaction_id())
                .attr(&XorMappedAddress(peer2))
                .unwrap()
                .with_fingerprint()
                .build()
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&resp, peer2).await.unwrap();
        });

        let tap = MemoryTap::new();
        let client = StunClient::new(Protocol::Udp, "127.0.0.1:0".parse().unwrap())
            .with_tx_config(StunTxConfig {
                initial_rto: Duration::from_millis(40),
                max_transmissions: 3,
                rm_multiplier: 2,
                reliable_timeout: Duration::from_secs(1),
            })
            .with_tap(tap.clone());

        let req = MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .with_fingerprint()
            .build()
            .unwrap();
        let done = client.request(server_addr, req).await.unwrap();
        // Karn's algorithm: 2 transmissions -> rtt is None
        assert_eq!(done.transmissions, 2);
        assert!(done.rtt.is_none());

        server_task.await.unwrap();

        let events = tap.snapshot();
        // Expect 1 initial Tx + 1 retransmit Tx + 1 Rx = 3 STUN tap events
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[1].1,
            TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                direction: TapDir::Tx,
                is_retransmit: true,
                ..
            })
        ));
        assert!(matches!(
            &events[2].1,
            TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                direction: TapDir::Rx,
                ..
            })
        ));
    }
}
