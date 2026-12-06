//! Thin single-loop Tokio driver for standalone RFC 8489 STUN Server (UDP & TCP)
//! backed by Sans-I/O [`StunServerEngine`] and [`StunServerObs`].

use std::{net::SocketAddr, sync::Arc};

use futures::{SinkExt, StreamExt};
use observability::ObservabilityHub;
use stun_formats::message::{Message, MessageFramed};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_util::codec::Framed;
use utils::net::protocol::Protocol;

use crate::{
    engine::{StunAuthPolicy, StunDatagramAction, StunDiscardReason, StunServerEngine},
    errors::STUNSessionResult,
    obs::StunServerObs,
};

pub struct STUNServer {
    protocol: Protocol,
    address: SocketAddr,
    engine: StunServerEngine,
    obs_hub: ObservabilityHub,
}

impl STUNServer {
    pub fn new(protocol: Protocol, address: SocketAddr) -> Self {
        Self {
            protocol,
            address,
            engine: StunServerEngine::default(),
            obs_hub: ObservabilityHub::noop(),
        }
    }

    pub fn with_auth_policy(mut self, auth_policy: StunAuthPolicy) -> Self {
        self.engine.auth_policy = auth_policy;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(self) -> STUNSessionResult<()> {
        match self.protocol {
            Protocol::Udp => self.run_udp().await,
            Protocol::Tcp => self.run_tcp().await,
        }
    }

    async fn run_udp(self) -> STUNSessionResult<()> {
        let socket = UdpSocket::bind(self.address).await?;
        let local_addr = socket.local_addr()?;
        tracing::info!("STUN server listening on udp://{}", local_addr);

        let (obs, guard) = StunServerObs::register(&self.obs_hub, local_addr, "udp");
        let mut buf = vec![0u8; 4096];

        let res = loop {
            match socket.recv_from(&mut buf).await {
                Ok((n, src_addr)) => {
                    obs.on_rx_bytes(n);
                    match self.engine.handle_binding_datagram(&buf[..n], src_addr) {
                        StunDatagramAction::Reply { bytes, error } => {
                            let tx_len = bytes.len();
                            if let Err(err) = socket.send_to(&bytes, src_addr).await {
                                tracing::warn!(
                                    src = %src_addr,
                                    "STUN UDP send_to failed: {}",
                                    err
                                );
                            } else {
                                obs.on_reply(tx_len, error);
                            }
                        }
                        StunDatagramAction::Discard(reason) => {
                            obs.on_discard(reason);
                        }
                    }
                }
                Err(err) => break Err(err.into()),
            }
        };

        guard.close("stopped");
        res
    }

    async fn run_tcp(self) -> STUNSessionResult<()> {
        let listener = TcpListener::bind(self.address).await?;
        let local_addr = listener.local_addr()?;
        tracing::info!("STUN server listening on tcp://{}", local_addr);

        let (obs, guard) = StunServerObs::register(&self.obs_hub, local_addr, "tcp");
        let engine = Arc::new(self.engine);

        let res = loop {
            match listener.accept().await {
                Ok((stream, peer_addr)) => {
                    let _ = stream.set_nodelay(true);
                    let engine = Arc::clone(&engine);
                    let obs = obs.clone();
                    tokio::spawn(async move {
                        if let Err(err) = handle_tcp_client(stream, peer_addr, &engine, &obs).await
                        {
                            tracing::debug!(peer = %peer_addr, "STUN TCP client closed: {}", err);
                        }
                    });
                }
                Err(err) => break Err(err.into()),
            }
        };

        guard.close("stopped");
        res
    }
}

async fn handle_tcp_client(
    stream: TcpStream,
    peer_addr: SocketAddr,
    engine: &StunServerEngine,
    obs: &StunServerObs,
) -> STUNSessionResult<()> {
    let mut framed = Framed::new(stream, MessageFramed);
    while let Some(frame) = framed.next().await {
        let msg = match frame {
            Ok(m) => m,
            Err(_) => {
                obs.on_discard(StunDiscardReason::Malformed);
                break;
            }
        };
        let raw = msg.encode()?;
        obs.on_rx_bytes(raw.len());
        match engine.handle_binding_datagram(&raw, peer_addr) {
            StunDatagramAction::Reply { bytes, error } => {
                let tx_len = bytes.len();
                let resp_msg = Message::decode(&bytes)?;
                framed.send(resp_msg).await?;
                obs.on_reply(tx_len, error);
            }
            StunDatagramAction::Discard(reason) => {
                obs.on_discard(reason);
            }
        }
    }
    Ok(())
}
