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
use tokio::{net::TcpStream, sync::mpsc, time};
use tokio_util::{bytes::Bytes, codec::Framed, task::AbortOnDropHandle};
use webrtc_formats::{rfc4571::Rfc4571Framed, sdp_extension::rfc8445::Candidate};
use webrtc_proto::transport::{TransportId, WriteError};

use super::{IceTransportPolicy, WebRtcClientConfig};
use crate::{engine::WebRtcClientEngine, errors::WebRtcClientResult};

const QUEUE_CAP: usize = 256;
const UDP_HEAD_START: Duration = Duration::from_millis(300);

struct Connection {
    peer: SocketAddr,
    outbound: mpsc::Sender<Bytes>,
    worker: AbortOnDropHandle<Result<(), WriteError>>,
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
        let mut seen: HashSet<_> = self
            .connections
            .values()
            .filter(|c| !c.outbound.is_closed())
            .map(|c| c.peer)
            .collect();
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
                    self.attach(id, peer, stream);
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

    fn attach(&mut self, id: u64, peer: SocketAddr, stream: TcpStream) {
        let (outbound, rx) = mpsc::channel(QUEUE_CAP);
        let worker = AbortOnDropHandle::new(tokio::spawn(forward(stream, id, self.tx.clone(), rx)));
        self.connections.insert(
            id,
            Connection {
                peer,
                outbound,
                worker,
            },
        );
    }

    pub(super) fn sender(&self, id: u64) -> Option<&mpsc::Sender<Bytes>> {
        self.connections
            .get(&id)
            .map(|c| &c.outbound)
            .filter(|tx| !tx.is_closed())
    }

    pub(super) fn stop_reading(&mut self) {
        // A full incoming queue must not block the last outbound frames.
        self.rx.close();
    }

    pub(super) async fn finish(&mut self, selected: Option<TransportId>) -> Result<(), WriteError> {
        if let Some(TransportId::Tcp(id)) = selected {
            let conn = self.connections.remove(&id).ok_or(WriteError::Closed)?;
            drop(conn.outbound);
            conn.worker.await.map_err(|_| WriteError::Closed)??;
        }
        Ok(())
    }
}

async fn forward(
    stream: TcpStream,
    id: u64,
    tx: mpsc::Sender<Incoming>,
    mut outbound: mpsc::Receiver<Bytes>,
) -> Result<(), WriteError> {
    let mut framed = Framed::new(stream, Rfc4571Framed::default());
    loop {
        tokio::select! {
            incoming = framed.next(), if !tx.is_closed() => {
                let Some(Ok(frame)) = incoming else { break };
                if frame.is_empty() { tokio::task::yield_now().await; continue; }
                let _ = tx.send(Incoming::Frame(id, frame.freeze())).await;
            }
            outgoing = outbound.recv() => {
                let Some(bytes) = outgoing else { return Ok(()) };
                if framed.send(bytes).await.is_err() {
                    break;
                }
            }
        }
    }
    drop(outbound);
    let _ = tx.send(Incoming::Closed(id)).await;
    Err(WriteError::Closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publication_drain_waits_for_the_selected_tcp_writer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(peer), listener.accept());
        let mut tcp = Tcp::new();
        tcp.attach(1, peer, client.unwrap());
        let tail = Bytes::from_static(b"last frame");
        tcp.sender(1).unwrap().try_send(tail.clone()).unwrap();
        let mut framed = Framed::new(server.unwrap().0, Rfc4571Framed::default());
        time::timeout(Duration::from_secs(2), async {
            tcp.stop_reading();
            tcp.finish(Some(TransportId::Tcp(1))).await.unwrap();
            assert_eq!(framed.next().await.unwrap().unwrap(), tail);
            assert!(framed.next().await.is_none());
        })
        .await
        .unwrap();
    }
}
