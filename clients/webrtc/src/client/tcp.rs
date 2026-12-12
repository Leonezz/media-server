//! Active ICE-TCP dialing, RFC 4571 framing and connection ownership.
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::{Duration, Instant},
};

use client_utils::tap::WireTap;
use futures::{
    SinkExt, StreamExt,
    stream::{self, BoxStream},
};
use tokio::{net::TcpStream, sync::mpsc, task::JoinHandle, time};
use tokio_util::{bytes::Bytes, codec::Framed};
use webrtc_formats::{rfc4571::Rfc4571Framed, sdp_extension::rfc8445::Candidate};
use webrtc_proto::transport::TransportId;

use super::{IceTransportPolicy, WebRtcClientConfig};
use crate::{engine::WebRtcClientEngine, errors::WebRtcClientResult};

const QUEUE_CAP: usize = 256;
const UDP_HEAD_START: Duration = Duration::from_millis(300);

struct Connection {
    peer: SocketAddr,
    outbound: mpsc::Sender<Bytes>,
    worker: JoinHandle<()>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // The writer may still be blocked on a full socket when the session ends.
        self.worker.abort();
    }
}

enum Incoming {
    Frame(u64, Bytes),
    Closed(u64),
}

pub(super) struct Tcp {
    connections: HashMap<u64, Connection>,
    next_id: u64,
    tx: mpsc::Sender<Incoming>,
    rx: mpsc::Receiver<Incoming>,
    dials: BoxStream<'static, (SocketAddr, Option<TcpStream>)>,
    fallback: bool,
}

impl Tcp {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel(QUEUE_CAP);
        Self {
            connections: HashMap::new(),
            next_id: 1,
            tx,
            rx,
            dials: stream::empty().boxed(),
            fallback: false,
        }
    }

    /// Replacing the stream cancels in-flight attempts from the previous ICE
    /// generation. A pending connect never stalls UDP, control or protocol timers.
    pub(super) fn configure<T: WireTap>(
        &mut self,
        cfg: &WebRtcClientConfig,
        engine: &WebRtcClientEngine<T>,
    ) {
        match cfg.transport_policy {
            IceTransportPolicy::UdpOnly | IceTransportPolicy::RelayOnly => return,
            IceTransportPolicy::TcpOnly => self.fallback = false,
            IceTransportPolicy::UdpAndTcp => {
                self.fallback = engine
                    .negotiated()
                    .remote_candidates
                    .iter()
                    .any(Candidate::is_udp);
            }
        }
        let mut candidates = engine.remote_tcp_passive_addrs();
        let mut seen: HashSet<_> = self.connections.values().map(|c| c.peer).collect();
        candidates.retain(|addr| seen.insert(*addr));
        let delay = self.fallback.then(|| time::Instant::now() + UDP_HEAD_START);
        let timeout = if self.fallback {
            cfg.http.connect_timeout.min(Duration::from_secs(2))
        } else {
            cfg.http.connect_timeout
        };
        self.dials = stream::iter(candidates)
            .then(move |peer| async move {
                if let Some(at) = delay {
                    time::sleep_until(at).await;
                }
                let stream = time::timeout(timeout, TcpStream::connect(peer))
                    .await
                    .ok()
                    .and_then(Result::ok);
                (peer, stream)
            })
            .boxed();
    }

    pub(super) async fn receive<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        if self.fallback && engine.ice().selected_pair().is_some() {
            self.dials = stream::empty().boxed();
            self.fallback = false;
        }
        tokio::select! {
            Some((peer, stream)) = self.dials.next() => {
                if let Some(stream) = stream
                    && let Ok(local) = stream.local_addr()
                {
                    let id = self.next_id;
                    self.next_id += 1;
                    let _ = stream.set_nodelay(true);
                    engine.register_tcp_active_connection(Instant::now(), id, local, peer)?;
                    let (outbound, rx) = mpsc::channel(QUEUE_CAP);
                    let worker = tokio::spawn(forward(stream, id, self.tx.clone(), rx));
                    self.connections.insert(id, Connection { peer, outbound, worker });
                }
            }
            Some(event) = self.rx.recv() => match event {
                Incoming::Frame(id, data) => {
                    if let Some(conn) = self.connections.get(&id) {
                        engine.handle_packet(Instant::now(), TransportId::Tcp(id), conn.peer, &data)?;
                    }
                }
                Incoming::Closed(id) => {
                    self.connections.remove(&id);
                }
            }
        }
        Ok(())
    }

    pub(super) async fn send(&mut self, id: u64, bytes: Bytes, media: bool) {
        if let Some(conn) = self.connections.get(&id) {
            if media {
                let _ = conn.outbound.try_send(bytes);
            } else {
                let _ = conn.outbound.send(bytes).await;
            }
        }
    }
}

async fn forward(
    stream: TcpStream,
    id: u64,
    tx: mpsc::Sender<Incoming>,
    mut outbound: mpsc::Receiver<Bytes>,
) {
    let mut framed = Framed::new(stream, Rfc4571Framed::default());
    loop {
        tokio::select! {
            incoming = framed.next() => {
                let Some(Ok(frame)) = incoming else { break };
                if tx.send(Incoming::Frame(id, frame.freeze())).await.is_err() {
                    return;
                }
            }
            outgoing = outbound.recv() => {
                let Some(bytes) = outgoing else { break };
                if framed.send(bytes).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = tx.send(Incoming::Closed(id)).await;
}
