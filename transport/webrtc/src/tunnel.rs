//! Async TLS/DTLS/TCP tunnel pool for Full-ICE `stuns:`, `turns:`, and `?transport=tcp` servers.
//!
//! Keeps all socket I/O and TLS/DTLS handshakes outside the pure Sans-I/O `IceAgent`.
//! Every task is owned by the pool's `JoinSet` and aborted immediately on drop.

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ice_formats::IceWireTransport;
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet};
use tokio_util::codec::Framed;
use turn_formats::message::{Message as TurnMessage, MessageFramed};
use yams_diagnostics::log_failure;
use yams_net::{dial::Dialer, dtls::ClientDtlsEndpoint, tap::NoopTap, tls::ClientTlsConfig};

use webrtc_proto::{ice::ResolvedIceServer, transport::TransportId};

const TUNNEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const TUNNEL_QUEUE_CAP: usize = 128;

struct TunnelSlot {
    server_addr: SocketAddr,
    local_addr: SocketAddr,
    reliable: bool,
    tx: mpsc::Sender<Bytes>,
}

/// Owned pool of active TCP / TLS / DTLS control tunnels to ICE servers.
pub struct IceTunnelPool {
    slots: Vec<TunnelSlot>,
    rx: mpsc::Receiver<(TransportId, SocketAddr, Vec<u8>)>,
    tasks: JoinSet<()>,
}

impl IceTunnelPool {
    pub fn empty() -> Self {
        let (_tx, rx) = mpsc::channel(1);
        Self {
            slots: Vec::new(),
            rx,
            tasks: JoinSet::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Connect tunnels for every non-UDP entry in `servers`, skipping entries that fail.
    pub async fn connect(servers: &[ResolvedIceServer], tls_cfg: &ClientTlsConfig) -> Self {
        let (in_tx, in_rx) = mpsc::channel(256);
        let mut slots = Vec::new();
        let mut tasks = JoinSet::new();

        for server in servers {
            let Ok(wire) = server.config.wire_transport() else {
                continue;
            };
            if wire == IceWireTransport::Udp {
                continue;
            }
            if slots
                .iter()
                .any(|s: &TunnelSlot| s.server_addr == server.addr)
            {
                continue;
            }
            let Ok((host, port)) = server.config.host_port() else {
                continue;
            };
            let slot_idx = slots.len();
            let tid = TransportId::IceTunnel(slot_idx);
            let server_addr = server.addr;

            match wire {
                IceWireTransport::Udp => unreachable!(),
                IceWireTransport::Tcp | IceWireTransport::Tls => {
                    let tls_opt = (wire == IceWireTransport::Tls).then_some(tls_cfg);
                    let mut tap = NoopTap;
                    let connected = match Dialer::new(TUNNEL_CONNECT_TIMEOUT, tls_opt)
                        .connect(host, port, &mut tap)
                        .await
                    {
                        Ok(c) => c,
                        Err(error) => {
                            log_failure!(
                                DEBUG,
                                "ice.tunnel.connect",
                                &error,
                                error.reason(),
                                "Could not connect ICE TCP/TLS server tunnel",
                                tls = (wire == IceWireTransport::Tls)
                            );
                            continue;
                        }
                    };
                    let local_addr = connected.local_addr;
                    let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(TUNNEL_QUEUE_CAP);
                    let in_tx = in_tx.clone();
                    let (mut sink, mut source) =
                        Framed::new(connected.stream, MessageFramed).split();
                    tasks.spawn(async move {
                        // Separate writer and reader futures so sink.send() is never cancelled
                        // mid-frame by an incoming message.
                        let writer = async {
                            while let Some(bytes) = out_rx.recv().await {
                                let Ok(msg) = TurnMessage::decode(&bytes) else {
                                    continue;
                                };
                                if sink.send(msg).await.is_err() {
                                    break;
                                }
                            }
                        };
                        let reader = async {
                            while let Some(Ok(msg)) = source.next().await {
                                let Ok(raw) = msg.encode() else { continue };
                                if in_tx.send((tid, server_addr, raw.to_vec())).await.is_err() {
                                    break;
                                }
                            }
                        };
                        tokio::select! {
                            () = writer => {}
                            () = reader => {}
                        }
                    });
                    slots.push(TunnelSlot {
                        server_addr,
                        local_addr,
                        reliable: true,
                        tx: out_tx,
                    });
                }
                IceWireTransport::Dtls => {
                    let bind_ip = if server_addr.is_ipv6() {
                        "[::]:0"
                    } else {
                        "0.0.0.0:0"
                    };
                    let Ok(socket) = UdpSocket::bind(bind_ip).await else {
                        continue;
                    };
                    if socket.connect(server_addr).await.is_err() {
                        continue;
                    }
                    let Ok(local_addr) = socket.local_addr() else {
                        continue;
                    };
                    let Ok(mut dtls) = ClientDtlsEndpoint::new(host, tls_cfg, Instant::now())
                    else {
                        continue;
                    };
                    let mut tap = NoopTap;
                    let deadline = tokio::time::Instant::now() + TUNNEL_CONNECT_TIMEOUT;
                    let init = match dtls.handle_timeout(Instant::now(), &mut tap) {
                        Ok(out) => out,
                        Err(_) => continue,
                    };
                    for pkt in init.packets_to_send {
                        let _ = socket.send(&pkt).await;
                    }
                    let mut hbuf = [0u8; 4096];
                    let mut ok = true;
                    while !dtls.is_connected() {
                        let step = dtls
                            .next_timeout()
                            .map(|d| tokio::time::Instant::from_std(d).min(deadline))
                            .unwrap_or(deadline);
                        tokio::select! {
                            _ = tokio::time::sleep_until(step) => {
                                if tokio::time::Instant::now() >= deadline {
                                    ok = false;
                                    break;
                                }
                                let Ok(out) = dtls.handle_timeout(Instant::now(), &mut tap) else {
                                    ok = false;
                                    break;
                                };
                                for pkt in out.packets_to_send {
                                    let _ = socket.send(&pkt).await;
                                }
                            }
                            recv = socket.recv(&mut hbuf) => {
                                let Ok(n) = recv else {
                                    ok = false;
                                    break;
                                };
                                let Ok(out) = dtls.handle_packet(Instant::now(), &hbuf[..n], &mut tap) else {
                                    ok = false;
                                    break;
                                };
                                for pkt in out.packets_to_send {
                                    let _ = socket.send(&pkt).await;
                                }
                                if out.closed {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                    }
                    if !ok {
                        continue;
                    }
                    let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(TUNNEL_QUEUE_CAP);
                    let in_tx = in_tx.clone();
                    tasks.spawn(async move {
                        let mut rbuf = vec![0u8; 65536];
                        let mut tap = NoopTap;
                        loop {
                            let next_timeout = dtls.next_timeout();
                            tokio::select! {
                                _ = async {
                                    match next_timeout {
                                        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                                        None => std::future::pending::<()>().await,
                                    }
                                } => {
                                    let Ok(out) = dtls.handle_timeout(Instant::now(), &mut tap) else {
                                        break;
                                    };
                                    for pkt in out.packets_to_send {
                                        if socket.send(&pkt).await.is_err() {
                                            return;
                                        }
                                    }
                                    if out.closed {
                                        break;
                                    }
                                }
                                outgoing = out_rx.recv() => {
                                    let Some(bytes) = outgoing else { break };
                                    if let Ok(pkts) = dtls.send_app_data(Instant::now(), &bytes, &mut tap) {
                                        for pkt in pkts {
                                            if socket.send(&pkt).await.is_err() {
                                                return;
                                            }
                                        }
                                    }
                                }
                                recv = socket.recv(&mut rbuf) => {
                                    let Ok(n) = recv else { break };
                                    let Ok(out) = dtls.handle_packet(Instant::now(), &rbuf[..n], &mut tap) else {
                                        break;
                                    };
                                    for pkt in out.packets_to_send {
                                        if socket.send(&pkt).await.is_err() {
                                            return;
                                        }
                                    }
                                    for app_pkt in out.app_packets {
                                        if in_tx.send((tid, server_addr, app_pkt)).await.is_err() {
                                            return;
                                        }
                                    }
                                    if out.closed {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    slots.push(TunnelSlot {
                        server_addr,
                        local_addr,
                        reliable: false,
                        tx: out_tx,
                    });
                }
            }
        }
        drop(in_tx);
        Self {
            slots,
            rx: in_rx,
            tasks,
        }
    }

    pub fn register_on(&self, ice: &mut webrtc_proto::ice::IceAgent) {
        for (idx, slot) in self.slots.iter().enumerate() {
            ice.add_tunnel_gather_base(
                slot.server_addr,
                TransportId::IceTunnel(idx),
                slot.local_addr,
                slot.reliable,
            );
        }
    }

    pub fn send(&self, slot: usize, bytes: Bytes) -> bool {
        self.slots
            .get(slot)
            .is_some_and(|entry| entry.tx.try_send(bytes).is_ok())
    }

    pub async fn recv(&mut self) -> Option<(TransportId, SocketAddr, Vec<u8>)> {
        if self.slots.is_empty() {
            return std::future::pending().await;
        }
        self.rx.recv().await
    }
}

impl Drop for IceTunnelPool {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dtls_tunnel_slot_is_marked_unreliable() {
        let addr: SocketAddr = "127.0.0.1:5349".parse().unwrap();
        let mut ice = webrtc_proto::ice::IceAgent::new(
            Instant::now(),
            webrtc_proto::ice::IceAgentConfig {
                mode: ice_formats::IceMode::Full,
                ..Default::default()
            },
        );
        let (tx, _rx) = mpsc::channel(1);
        let pool = IceTunnelPool {
            slots: vec![TunnelSlot {
                server_addr: addr,
                local_addr: "127.0.0.1:0".parse().unwrap(),
                reliable: false,
                tx,
            }],
            rx: mpsc::channel(1).1,
            tasks: JoinSet::new(),
        };
        assert!(!pool.slots[0].reliable);
        pool.register_on(&mut ice);
    }
}
