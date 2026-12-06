//! Thin single-loop Tokio STUN Client built directly on Sans-I/O [`StunTransactionPool`].

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use futures::{SinkExt, StreamExt};
use stun_formats::message::{Message, MessageFramed};
use tokio::net::{TcpSocket, UdpSocket};
use tokio_util::codec::Framed;
use utils::net::protocol::Protocol;

use crate::{
    errors::{STUNSessionError, STUNSessionResult},
    tx_pool::{CompletedStunTx, StunTransactionPool, StunTxConfig, StunTxTimeoutEvent},
};

#[derive(Debug, Clone)]
pub struct StunClient {
    protocol: Protocol,
    local_addr: SocketAddr,
    tx_config: StunTxConfig,
}

impl StunClient {
    pub fn new(protocol: Protocol, local_addr: SocketAddr) -> Self {
        Self {
            protocol,
            local_addr,
            tx_config: StunTxConfig::default(),
        }
    }

    pub fn with_tx_config(mut self, tx_config: StunTxConfig) -> Self {
        self.tx_config = tx_config;
        self
    }

    /// Execute a single STUN request-response transaction against `server_addr`.
    pub async fn request(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> STUNSessionResult<CompletedStunTx<()>> {
        match self.protocol {
            Protocol::Udp => self.request_udp(server_addr, request).await,
            Protocol::Tcp => self.request_tcp(server_addr, request).await,
        }
    }

    async fn request_udp(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> STUNSessionResult<CompletedStunTx<()>> {
        let socket = UdpSocket::bind(self.local_addr).await?;
        let tx_id = *request.transaction_id();
        let raw = request.encode()?;

        let mut pool = StunTransactionPool::new(self.tx_config);
        let initial = pool.start_request(Instant::now(), tx_id, server_addr, raw, false, ());
        socket.send_to(&initial.bytes, initial.dst).await?;

        let mut recv_buf = vec![0u8; 4096];
        loop {
            let next_deadline = pool
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));

            tokio::select! {
                recv = socket.recv_from(&mut recv_buf) => {
                    let (n, src_addr) = recv?;
                    if let Ok(msg) = Message::decode(&recv_buf[..n])
                        && let Some(done) = pool.on_response(Instant::now(), src_addr, msg)
                    {
                        return Ok(done);
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    for ev in pool.handle_timeout(Instant::now()) {
                        match ev {
                            StunTxTimeoutEvent::Retransmit(transmit) => {
                                socket.send_to(&transmit.bytes, transmit.dst).await?;
                            }
                            StunTxTimeoutEvent::TimedOut { .. } => {
                                return Err(STUNSessionError::Timeout);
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
    ) -> STUNSessionResult<CompletedStunTx<()>> {
        let tcp_socket = if self.local_addr.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        tcp_socket.set_reuseaddr(true)?;
        if self.local_addr.port() != 0 || !self.local_addr.ip().is_unspecified() {
            tcp_socket.bind(self.local_addr)?;
        }
        let stream = tcp_socket.connect(server_addr).await?;
        let _ = stream.set_nodelay(true);
        let mut framed = Framed::new(stream, MessageFramed);

        let tx_id = *request.transaction_id();
        let raw = request.encode()?;
        let mut pool = StunTransactionPool::new(self.tx_config);
        let _ = pool.start_request(Instant::now(), tx_id, server_addr, raw, true, ());
        framed.send(request).await?;

        let deadline = pool
            .next_timeout()
            .unwrap_or_else(|| Instant::now() + self.tx_config.reliable_timeout);

        loop {
            tokio::select! {
                frame = framed.next() => {
                    match frame {
                        Some(Ok(msg)) => {
                            if let Some(done) = pool.on_response(Instant::now(), server_addr, msg) {
                                return Ok(done);
                            }
                        }
                        Some(Err(err)) => return Err(err.into()),
                        None => return Err(STUNSessionError::Timeout),
                    }
                }
                _ = tokio::time::sleep_until(deadline.into()) => {
                    return Err(STUNSessionError::Timeout);
                }
            }
        }
    }
}
