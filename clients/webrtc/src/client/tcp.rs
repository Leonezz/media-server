//! Active ICE-TCP dialing, RFC 4571 framing and connection ownership.
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    time::Duration,
};

use client_utils::tap::WireTap;
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use tokio::{net::TcpStream, sync::mpsc, time};
use tokio_util::{
    bytes::{Bytes, BytesMut},
    codec::{Encoder, FramedRead},
    task::AbortOnDropHandle,
};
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
    write_timeout: Duration,
}

impl Tcp {
    pub(super) fn new(write_timeout: Duration) -> Self {
        let (tx, rx) = mpsc::channel(QUEUE_CAP);
        Self {
            connections: HashMap::new(),
            next_id: 1,
            tx,
            rx,
            dials: stream::empty().boxed(),
            fallback: false,
            write_timeout,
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
                    engine.register_tcp_active_connection(time::Instant::now().into_std(), id, local, peer)?;
                    self.attach(id, peer, stream);
                }
            }
            Some(event) = self.rx.recv() => match event {
                Incoming::Frame(id, data) => {
                    if let Some(conn) = self.connections.get(&id) {
                        engine.handle_packet(time::Instant::now().into_std(), TransportId::Tcp(id), conn.peer, &data)?;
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
        let worker = AbortOnDropHandle::new(tokio::spawn(forward(
            stream,
            id,
            self.tx.clone(),
            rx,
            self.write_timeout,
        )));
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
    write_timeout: Duration,
) -> Result<(), WriteError> {
    use tokio::io::AsyncWriteExt;
    let mut codec = Rfc4571Framed::default();
    let mut framed = FramedRead::new(stream, codec);
    let mut buffer = BytesMut::new();
    let mut error = WriteError::Closed;
    let mut read_eof = false;
    loop {
        tokio::select! {
            incoming = framed.next(), if !read_eof => {
                match incoming {
                    Some(Ok(frame)) => {
                        if frame.is_empty() {
                            tokio::task::yield_now().await;
                            continue;
                        }
                        if !tx.is_closed() {
                            let _ = tx.send(Incoming::Frame(id, frame.freeze())).await;
                        }
                    }
                    Some(Err(_)) | None => {
                        if tx.is_closed() {
                            read_eof = true;
                        } else {
                            break;
                        }
                    }
                }
            }
            outgoing = outbound.recv() => {
                let Some(bytes) = outgoing else {
                    let _ = time::timeout(write_timeout, framed.get_mut().shutdown()).await;
                    while let Ok(n) = framed.get_ref().try_read(&mut [0u8; 2048]) {
                        if n == 0 {
                            break;
                        }
                    }
                    return Ok(());
                };
                if codec.encode(bytes, &mut buffer).is_err() { break; }
                if let Err(e) = write_packet(framed.get_mut(), &mut buffer, write_timeout).await {
                    error = e;
                    break;
                }
            }
        }
    }
    drop(outbound);
    let _ = tx.send(Incoming::Closed(id)).await;
    Err(error)
}

async fn write_packet(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    bytes: &mut BytesMut,
    idle: Duration,
) -> Result<(), WriteError> {
    use tokio::io::AsyncWriteExt;
    while !bytes.is_empty() {
        let n = time::timeout(idle, writer.write_buf(bytes))
            .await
            .map_err(|_| WriteError::Timeout)?
            .map_err(|_| WriteError::Closed)?;
        if n == 0 {
            return Err(WriteError::Closed);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn tcp_writer_renews_on_partial_writes_but_stops_when_the_peer_stalls() {
        use tokio::io::AsyncReadExt;
        let (mut writer, mut peer) = tokio::io::duplex(1);
        let mut bytes = BytesMut::from(&b"abcd"[..]);
        let (result, ()) = tokio::join!(
            write_packet(&mut writer, &mut bytes, Duration::from_secs(1)),
            async {
                for expected in b"ab" {
                    time::sleep(Duration::from_millis(700)).await;
                    assert_eq!(peer.read_u8().await.unwrap(), *expected);
                }
            }
        );
        assert_eq!(result, Err(WriteError::Timeout));
        assert_eq!(&bytes[..], b"d");
        assert_eq!(peer.read_u8().await.unwrap(), b'c');
    }

    #[tokio::test]
    async fn publication_drain_waits_for_the_selected_tcp_writer() {
        use tokio_util::codec::FramedWrite;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let (client, (server, _)) =
            tokio::try_join!(TcpStream::connect(peer), listener.accept()).unwrap();
        let mut tcp = Tcp::new(Duration::from_secs(5));
        tcp.attach(1, peer, client);
        let tail = Bytes::from_static(b"last frame");
        let (srv_rx, srv_tx) = server.into_split();
        let mut framed = FramedRead::new(srv_rx, Rfc4571Framed::default());
        let mut srv_writer = FramedWrite::new(srv_tx, Rfc4571Framed::default());
        time::timeout(Duration::from_secs(2), async {
            tcp.stop_reading();
            // Deliver RTCP bytes while the client is draining with `rx` closed so
            // `forward` must discard unread inbound data rather than resetting TCP.
            use futures::SinkExt;
            srv_writer
                .send(Bytes::from_static(b"rtcp-rr-during-drain"))
                .await
                .unwrap();
            time::sleep(Duration::from_millis(10)).await;
            tcp.sender(1).unwrap().try_send(tail.clone()).unwrap();
            tcp.finish(Some(TransportId::Tcp(1))).await.unwrap();
            assert_eq!(framed.next().await.unwrap().unwrap(), tail);
            assert!(framed.next().await.is_none());
        })
        .await
        .unwrap();
    }
}
