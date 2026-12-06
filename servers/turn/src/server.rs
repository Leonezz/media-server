//! Thin single-loop Tokio TURN Server (UDP 5-tuple demux & TCP Framed) without `connection`.

use std::{
    collections::HashMap,
    io::Cursor,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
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
use utils::traits::{reader::ReadFrom, writer::WriteTo};

use crate::{
    errors::{TurnSessionError, TurnSessionResult},
    session::Session,
};

pub struct TurnServer {
    protocol: iana_formats::protocol_numbers::Protocol,
    address: SocketAddr,
    ipv4_address: SocketAddrV4,
    ipv6_address: SocketAddrV6,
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
            ipv4_address,
            ipv6_address,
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

        loop {
            tokio::select! {
                recv = socket.recv_from(&mut recv_buf) => {
                    let (n, remote_addr) = recv?;
                    let mut cursor = Cursor::new(&recv_buf[..n]);
                    let Ok(msg) = Message::read_from(&mut cursor) else {
                        continue;
                    };

                    if let Some(tx) = sessions.get(&remote_addr)
                        && tx.try_send(msg.clone()).is_ok()
                    {
                        continue;
                    }

                    let (in_tx, in_rx) = mpsc::channel(256);
                    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);
                    let _ = in_tx.try_send(msg);
                    sessions.insert(remote_addr, in_tx);

                    let sock_out = Arc::clone(&socket);
                    tokio::spawn(async move {
                        while let Some(out_msg) = out_rx.recv().await {
                            let mut bytes = Vec::with_capacity(256);
                            if out_msg.write_to(&mut bytes).is_ok() {
                                let _ = sock_out.send_to(&bytes, remote_addr).await;
                            }
                        }
                    });

                    let session = Session::new(
                        self.protocol,
                        local_addr,
                        remote_addr,
                        self.ipv4_address,
                        self.ipv6_address,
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

        loop {
            let (stream, remote_addr) = listener.accept().await?;
            let _ = stream.set_nodelay(true);
            let auth = Arc::clone(&self.auth);
            let obs_hub = self.obs_hub.clone();
            let protocol = self.protocol;
            let ipv4 = self.ipv4_address;
            let ipv6 = self.ipv6_address;
            tokio::spawn(async move {
                handle_tcp_session(
                    stream,
                    protocol,
                    local_addr,
                    remote_addr,
                    ipv4,
                    ipv6,
                    auth,
                    obs_hub,
                )
                .await;
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_tcp_session(
    stream: TcpStream,
    protocol: iana_formats::protocol_numbers::Protocol,
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    ipv4: SocketAddrV4,
    ipv6: SocketAddrV6,
    auth: SharedAuthMiddleware,
    obs_hub: ObservabilityHub,
) {
    let (in_tx, in_rx) = mpsc::channel(256);
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);

    let session = Session::new(protocol, local_addr, remote_addr, ipv4, ipv6, out_tx, in_rx)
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
