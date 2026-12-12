//! Thin single-loop Tokio TURN Server (UDP 5-tuple demux & TCP Framed) without `connection`.

use std::{
    collections::HashMap,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{SinkExt, StreamExt};
use iana_formats::protocol_numbers::ProtocolNumberStatic;
use observability::ObservabilityHub;
use server_utils::auth::{SharedAuthMiddleware, noop_auth_middleware};
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::codec::Framed;
use turn_formats::message::{Message, MessageFramed};

use crate::{
    errors::{TurnSessionError, TurnSessionResult},
    five_tuple::FiveTuple,
    pending::{RelayAddresses, Reservations},
    session::Session,
};

pub struct TurnServer {
    protocol: iana_formats::protocol_numbers::Protocol,
    address: SocketAddr,
    relays: RelayAddresses,
    reservations: Reservations,
    auth: SharedAuthMiddleware,
    obs_hub: ObservabilityHub,
}

impl TurnServer {
    pub fn new(
        protocol: iana_formats::protocol_numbers::Protocol,
        address: SocketAddr,
        ipv4_address: SocketAddrV4,
        ipv6_address: SocketAddrV6,
    ) -> TurnSessionResult<Self> {
        if ![
            iana_formats::protocol_numbers::UDP::PROTOCOL,
            iana_formats::protocol_numbers::TCP::PROTOCOL,
        ]
        .contains(&protocol)
        {
            return Err(TurnSessionError::UnsupportedProtocol(protocol));
        }
        Ok(Self {
            protocol,
            address,
            relays: RelayAddresses {
                ipv4: ipv4_address,
                ipv6: ipv6_address,
            },
            reservations: Reservations::default(),
            auth: noop_auth_middleware(),
            obs_hub: ObservabilityHub::noop(),
        })
    }

    pub fn with_auth(mut self, auth: SharedAuthMiddleware) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_observability(mut self, obs_hub: ObservabilityHub) -> Self {
        self.obs_hub = obs_hub;
        self
    }

    pub async fn run(self) -> TurnSessionResult<()> {
        if self.protocol == iana_formats::protocol_numbers::UDP::PROTOCOL {
            self.run_udp().await
        } else {
            self.run_tcp().await
        }
    }

    async fn run_udp(self) -> TurnSessionResult<()> {
        let socket = UdpSocket::bind(self.address).await?;
        self.serve_udp_with_socket(socket).await
    }

    pub async fn serve_udp_with_socket(self, socket: UdpSocket) -> TurnSessionResult<()> {
        let socket = Arc::new(socket);
        let local_addr = socket.local_addr()?;
        tracing::info!("TURN server listening on udp://{}", local_addr);

        let mut sessions: HashMap<SocketAddr, mpsc::Sender<Message>> = HashMap::new();
        let (closed_tx, mut closed_rx) = mpsc::unbounded_channel::<SocketAddr>();
        let mut recv_buf = vec![0u8; 65536];
        let mut cleanup = tokio::time::interval(Duration::from_secs(1));

        loop {
            tokio::select! {
                _ = cleanup.tick() => self.reservations.expire(Instant::now()),
                recv = socket.recv_from(&mut recv_buf) => {
                    let (n, remote_addr) = recv?;
                    let Ok(msg) = Message::decode(&recv_buf[..n]) else {
                        continue;
                    };

                    match try_dispatch_existing(&mut sessions, remote_addr, &msg) {
                        UdpDispatchDecision::Delivered => continue,
                        UdpDispatchDecision::DroppedFull => {
                            tracing::warn!(
                                remote = %remote_addr,
                                "TURN UDP session ingress queue full; dropping datagram"
                            );
                            continue;
                        }
                        UdpDispatchDecision::RemovedClosed => {
                            tracing::debug!(
                                remote = %remote_addr,
                                "TURN UDP session channel closed; removing stale entry"
                            );
                            continue;
                        }
                        UdpDispatchDecision::NeedsNewSession => {}
                    }

                    let (in_tx, in_rx) = mpsc::channel(256);
                    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);
                    let _ = in_tx.try_send(msg);
                    sessions.insert(remote_addr, in_tx);

                    let sock_out = Arc::clone(&socket);
                    tokio::spawn(async move {
                        while let Some(out_msg) = out_rx.recv().await {
                            if let Ok(bytes) = out_msg.encode() {
                                let _ = sock_out.send_to(&bytes, remote_addr).await;
                            }
                        }
                    });

                    let session = Session::new(
                        FiveTuple::new(self.protocol, local_addr, remote_addr),
                        self.relays,
                        self.reservations.clone(),
                        out_tx,
                        in_rx,
                    )
                    .with_auth(Arc::clone(&self.auth))
                    .with_observability(self.obs_hub.clone());

                    let closed_tx = closed_tx.clone();
                    tokio::spawn(async move {
                        if let Err(err) = session.run().await {
                            tracing::debug!(remote = %remote_addr, "TURN UDP session ended: {}", err);
                        }
                        let _ = closed_tx.send(remote_addr);
                    });
                }
                Some(dead_peer) = closed_rx.recv() => {
                    sessions.remove(&dead_peer);
                }
            }
        }
    }

    async fn run_tcp(self) -> TurnSessionResult<()> {
        let listener = TcpListener::bind(self.address).await?;
        let local_addr = listener.local_addr()?;
        tracing::info!("TURN server listening on tcp://{}", local_addr);

        let mut cleanup = tokio::time::interval(Duration::from_secs(1));
        loop {
            let (stream, remote_addr) = tokio::select! {
                _ = cleanup.tick() => {
                    self.reservations.expire(Instant::now());
                    continue;
                }
                connection = listener.accept() => connection?,
            };
            let _ = stream.set_nodelay(true);
            tokio::spawn(handle_tcp_session(
                stream,
                FiveTuple::new(self.protocol, local_addr, remote_addr),
                self.relays,
                self.reservations.clone(),
                Arc::clone(&self.auth),
                self.obs_hub.clone(),
            ));
        }
    }
}

async fn handle_tcp_session(
    stream: TcpStream,
    tuple: FiveTuple,
    addresses: RelayAddresses,
    reservations: Reservations,
    auth: SharedAuthMiddleware,
    obs_hub: ObservabilityHub,
) {
    let (in_tx, in_rx) = mpsc::channel(256);
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);

    let session = Session::new(tuple, addresses, reservations, out_tx, in_rx)
        .with_auth(auth)
        .with_observability(obs_hub);

    tokio::spawn(async move {
        let _ = session.run().await;
    });

    let mut framed = Framed::new(stream, MessageFramed);
    loop {
        tokio::select! {
            frame = framed.next() => {
                match frame {
                    Some(Ok(msg)) => {
                        if in_tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            out = out_rx.recv() => {
                let Some(msg) = out else {
                    break;
                };
                if framed.send(msg).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UdpDispatchDecision {
    Delivered,
    DroppedFull,
    RemovedClosed,
    NeedsNewSession,
}

fn try_dispatch_existing(
    sessions: &mut HashMap<SocketAddr, mpsc::Sender<Message>>,
    remote_addr: SocketAddr,
    msg: &Message,
) -> UdpDispatchDecision {
    let Some(tx) = sessions.get(&remote_addr) else {
        return UdpDispatchDecision::NeedsNewSession;
    };
    match tx.try_send(msg.clone()) {
        Ok(()) => UdpDispatchDecision::Delivered,
        Err(mpsc::error::TrySendError::Full(_)) => UdpDispatchDecision::DroppedFull,
        Err(mpsc::error::TrySendError::Closed(_)) => {
            sessions.remove(&remote_addr);
            UdpDispatchDecision::RemovedClosed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn udp_dispatch_full_retains_live_session_and_closed_removes_stale_entry() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40000));
        let msg = Message::ChannelData(turn_formats::channel_data::ChannelData {
            channel_number: 0x4000,
            length: 0,
            application_data: Vec::new(),
        });

        // Unknown peer needs a new session
        let mut sessions = HashMap::new();
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::NeedsNewSession
        );

        // Full channel must keep the existing session entry intact
        let (tx, mut rx) = mpsc::channel(1);
        sessions.insert(addr, tx);
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::Delivered
        );
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::DroppedFull
        );
        assert!(sessions.contains_key(&addr));
        assert!(rx.try_recv().is_ok());

        // Closed channel removes stale entry and reports teardown without rebuilding immediately
        drop(rx);
        assert_eq!(
            try_dispatch_existing(&mut sessions, addr, &msg),
            UdpDispatchDecision::RemovedClosed
        );
        assert!(!sessions.contains_key(&addr));
    }
}
