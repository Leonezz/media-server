//! Active ICE-TCP dialing, RFC 4571 framing and connection ownership.
use std::{
    collections::{HashMap, HashSet},
    io,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use client_utils::tap::WireTap;
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use tokio::{
    net::{TcpSocket, TcpStream},
    sync::mpsc,
    time,
};
use tokio_util::{bytes::Bytes, codec::FramedRead, task::AbortOnDropHandle};
use webrtc_formats::sdp_extension::rfc8445::Candidate;
use webrtc_proto::transport::TransportId;
use webrtc_transport::{TCP_QUEUE_CAP, TcpWrite, TcpWriter, WriteError};
use wire_codec::rfc4571::Rfc4571Framed;
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, reason};

use super::{IceTransportPolicy, WebRtcClientConfig, interfaces::Interfaces};
use crate::{
    engine::WebRtcClientEngine,
    errors::{WebRtcClientError, WebRtcClientResult},
};

const UDP_HEAD_START: Duration = Duration::from_millis(300);

struct Connection {
    peer: SocketAddr,
    outbound: mpsc::Sender<TcpWrite>,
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
    dials: BoxStream<'static, (SocketAddr, WebRtcClientResult<TcpStream>)>,
    dial_failures: FailureCount,
    retired: FailureCount,
    closing: Option<u64>,
    fallback: bool,
    write_timeout: Duration,
    bytes_received: Arc<AtomicU64>,
    bytes_sent: Arc<AtomicU64>,
}

impl Tcp {
    pub(super) fn new(write_timeout: Duration) -> Self {
        let (tx, rx) = mpsc::channel(TCP_QUEUE_CAP);
        Self {
            connections: HashMap::new(),
            next_id: 1,
            tx,
            rx,
            dials: stream::empty().boxed(),
            dial_failures: FailureCount::default(),
            retired: FailureCount::default(),
            closing: None,
            fallback: false,
            write_timeout,
            bytes_received: Arc::new(AtomicU64::new(0)),
            bytes_sent: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(super) fn bytes_received(&self) -> u64 {
        self.bytes_received.load(Ordering::Relaxed)
    }

    pub(super) fn bytes_sent(&self) -> u64 {
        self.bytes_sent.load(Ordering::Relaxed)
    }

    /// Replacing the stream cancels in-flight attempts from the previous ICE
    /// generation. A pending connect never stalls UDP, control or protocol timers.
    pub(super) fn configure<T: WireTap>(
        &mut self,
        cfg: &WebRtcClientConfig,
        interfaces: &Interfaces,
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
        let candidates = engine.remote_tcp_passive_addrs();
        let mut seen: HashSet<_> = self
            .connections
            .values()
            .filter(|c| !c.outbound.is_closed())
            .map(|c| c.peer)
            .collect();
        let candidates: Vec<_> = candidates
            .into_iter()
            .filter(|peer| seen.insert(*peer))
            .filter_map(|peer| Some((peer, interfaces.tcp_bind(peer.ip())?)))
            .collect();
        let delay = self.fallback.then(|| time::Instant::now() + UDP_HEAD_START);
        let timeout = if self.fallback {
            cfg.http.connect_timeout.min(Duration::from_secs(2))
        } else {
            cfg.http.connect_timeout
        };
        self.dials = stream::iter(candidates)
            .then(move |(peer, bind)| async move {
                if let Some(at) = delay {
                    time::sleep_until(at).await;
                }
                let stream = time::timeout(timeout, async {
                    let socket = if bind.is_ipv4() {
                        TcpSocket::new_v4()?
                    } else {
                        TcpSocket::new_v6()?
                    };
                    socket.bind(bind)?;
                    socket.connect(peer).await
                })
                .await
                .ctx(WebRtcClientError::Dial, |_| {
                    frame!("webrtc.tcp.connect", ipv6 = peer.is_ipv6())
                        .with_reason(reason!("webrtc.connect_timeout"))
                })
                .and_then(|result| {
                    result.ctx(WebRtcClientError::Dial, |e| {
                        frame!("webrtc.tcp.connect", ipv6 = peer.is_ipv6())
                            .with_reason(e.diagnostic())
                    })
                });
                (peer, stream)
            })
            .boxed();
    }

    pub(super) async fn receive<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        if let Some(id) = self.closing {
            return self
                .complete_close(
                    id,
                    engine.ice().selected_pair().map(|pair| pair.transport_id),
                )
                .await;
        }
        if self.fallback && engine.ice().selected_pair().is_some() {
            self.dials = stream::empty().boxed();
            self.fallback = false;
        }
        tokio::select! {
            Some((peer, stream)) = self.dials.next() => {
                let connected = stream.and_then(|stream| {
                    let local = stream.local_addr().ctx(WebRtcClientError::Dial, |e|
                        frame!("webrtc.tcp.local_address").with_reason(e.diagnostic()))?;
                    Ok((stream, local))
                });
                match connected {
                    Ok((stream, local)) => {
                        let id = self.next_id;
                        self.next_id += 1;
                        if let Err(error) = stream.set_nodelay(true) {
                            log_failure!(DEBUG, "webrtc.tcp.nodelay", &error, error.diagnostic_or("webrtc.tcp"),
                                "Using default Nagle setting", connection_id = id);
                        }
                        engine.register_tcp_active_connection(time::Instant::now().into_std(), id, local, peer)?;
                        self.attach(id, peer, stream);
                    }
                    Err(error) => if let Some(count) = self.dial_failures.record_at(tokio::time::Instant::now().into_std()) {
                        log_failure!(DEBUG, "webrtc.tcp.dial", &error, reason!("webrtc.dial"),
                            "Skipping unavailable ICE-TCP candidate", count = count);
                    }
                }
            }
            Some(event) = self.rx.recv() => match event {
                Incoming::Frame(id, data) => {
                    if let Some(conn) = self.connections.get(&id) {
                        engine.handle_packet(time::Instant::now().into_std(), TransportId::Tcp(id), conn.peer, &data)?;
                    }
                }
                Incoming::Closed(id) => return self.complete_close(id, engine.ice().selected_pair().map(|pair| pair.transport_id)).await,
            }
        }
        Ok(())
    }

    async fn complete_close(
        &mut self,
        id: u64,
        selected: Option<TransportId>,
    ) -> WebRtcClientResult<()> {
        let Some(conn) = self.connections.get_mut(&id) else {
            return Ok(());
        };
        // An outer select! may cancel this wait. Keep the handle and the
        // consumed notice together until we have the writer's actual result.
        self.closing = Some(id);
        let result = join_worker(id, &mut conn.worker).await;
        self.closing = None;
        self.connections.remove(&id);
        if selected == Some(TransportId::Tcp(id)) {
            result.ctx(WebRtcClientError::Write, |e| {
                frame!("webrtc.tcp.selected", connection_id = id).with_reason(e.diagnostic())
            })?;
        } else if let Err(error) = result
            && let Some(count) = self
                .retired
                .record_at(tokio::time::Instant::now().into_std())
        {
            log_failure!(
                DEBUG,
                "webrtc.tcp.retired",
                &error,
                error.diagnostic_or("webrtc.tcp"),
                "Unselected ICE-TCP path ended",
                connection_id = id,
                count = count
            );
        }
        Ok(())
    }

    fn attach(&mut self, id: u64, peer: SocketAddr, stream: TcpStream) {
        let (outbound, rx) = mpsc::channel(TCP_QUEUE_CAP);
        let worker = AbortOnDropHandle::new(tokio::spawn(forward(
            stream,
            id,
            self.tx.clone(),
            rx,
            self.write_timeout,
            self.bytes_received.clone(),
            self.bytes_sent.clone(),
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

    pub(super) fn sender(&self, id: u64) -> Option<&mpsc::Sender<TcpWrite>> {
        self.connections
            .get(&id)
            .map(|c| &c.outbound)
            .filter(|tx| !tx.is_closed())
    }

    /// Even after its sender closes, the connection owns the ordered close
    /// notice and the worker's actual I/O failure until we join it.
    pub(super) fn owns(&self, id: u64) -> bool {
        self.connections.contains_key(&id)
    }

    pub(super) fn stop_reading(&mut self) {
        // A full incoming queue must not block the last outbound frames.
        self.rx.close();
    }

    pub(super) async fn finish(&mut self, selected: Option<TransportId>) -> Result<(), WriteError> {
        if let Some(TransportId::Tcp(id)) = selected {
            let mut conn = self.connections.remove(&id).ok_or(WriteError::Closed)?;
            drop(conn.outbound);
            join_worker(id, &mut conn.worker).await?;
        }
        Ok(())
    }
}

async fn join_worker(
    id: u64,
    worker: &mut AbortOnDropHandle<Result<(), WriteError>>,
) -> Result<(), WriteError> {
    worker.await.ctx(WriteError::Worker, |e| {
        frame!("webrtc.tcp.worker", connection_id = id).with_reason(if e.is_cancelled() {
            reason!("task.cancelled")
        } else {
            reason!("task.panicked")
        })
    })?
}

struct CountedRead<R> {
    inner: R,
    bytes_received: Arc<AtomicU64>,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CountedRead<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
        let read = buf.filled().len() - before;
        if read > 0 {
            self.bytes_received
                .fetch_add(read as u64, Ordering::Relaxed);
        }
        Poll::Ready(Ok(()))
    }
}

impl CountedRead<tokio::net::tcp::OwnedReadHalf> {
    fn try_read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.try_read(buf)?;
        if n > 0 {
            self.bytes_received.fetch_add(n as u64, Ordering::Relaxed);
        }
        Ok(n)
    }
}

async fn forward(
    stream: TcpStream,
    id: u64,
    tx: mpsc::Sender<Incoming>,
    mut outbound: mpsc::Receiver<TcpWrite>,
    write_timeout: Duration,
    bytes_received: Arc<AtomicU64>,
    bytes_sent: Arc<AtomicU64>,
) -> Result<(), WriteError> {
    use tokio::io::AsyncWriteExt;
    let (rx_half, mut tx_half) = stream.into_split();
    let codec = Rfc4571Framed::new(webrtc_formats::ICE_TCP_MAX_FRAME_LEN);
    let mut framed = FramedRead::new(
        CountedRead {
            inner: rx_half,
            bytes_received,
        },
        codec,
    );
    let mut writer = TcpWriter::new(id, codec, write_timeout);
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
                        // The owner closes the receive half before draining writes.
                        if !tx.is_closed() && tx.send(Incoming::Frame(id, frame.freeze())).await.is_err() {
                            read_eof = true;
                        }
                    }
                    Some(Err(_)) | None if tx.is_closed() => read_eof = true,
                    Some(Err(cause)) => {
                        error = WriteError::Tcp(yams_diagnostics::ContextError::with_frame(
                            cause, frame!("webrtc.tcp.read", connection_id = id)));
                        break;
                    }
                    None => break,
                }
            }
            outgoing = outbound.recv() => {
                let Some(write) = outgoing else {
                    time::timeout(write_timeout, tx_half.shutdown()).await
                        .ctx(WriteError::Timeout, |_| frame!("webrtc.tcp.shutdown", connection_id = id))?
                        .ctx(WriteError::Tcp, |e| frame!("webrtc.tcp.shutdown", connection_id = id)
                            .with_reason(e.diagnostic()))?;
                    while let Ok(n) = framed.get_ref().try_read(&mut [0u8; 2048]) {
                        if n == 0 {
                            break;
                        }
                    }
                    return Ok(());
                };
                if let Err(e) = writer.write(&mut tx_half, write, |n| {
                    bytes_sent.fetch_add(n as u64, Ordering::Relaxed);
                }).await {
                    error = e;
                    break;
                }
            }
        }
    }
    // Frames precede EOF in the same queue. If the owner is already
    // draining, it closed this receiver and awaits our result directly.
    drop(tx.send(Incoming::Closed(id)).await);
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::{
        header::{PayloadType, RtpHeaderBuilder},
        packet::RtpTrivialPacket,
    };
    use webrtc_transport::WriteQueue;

    fn pending_rtp() -> (WriteQueue, TcpWrite) {
        let mut queue = WriteQueue::default();
        queue.select(Some(TransportId::Tcp(1)), 0);
        let (tx, mut rx) = mpsc::channel(1);
        let packet = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(PayloadType::try_from(96u8).unwrap())
                .sequence_number(7)
                .build(),
            Bytes::from_static(b"cd"),
        );
        queue
            .send_tcp(
                1,
                &tx,
                Bytes::from_static(b"cd"),
                true,
                Some(Box::new(packet)),
            )
            .unwrap();
        (queue, rx.try_recv().unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_receipt_waits_for_the_last_payload_byte_and_preserves_writer_time() {
        use futures::FutureExt;
        use tokio::io::AsyncReadExt;

        let (mut queue, write) = pending_rtp();
        let mut encoder = TcpWriter::new(1, Rfc4571Framed::new(2), Duration::from_secs(1));
        let (mut writer, mut peer) = tokio::io::duplex(1);
        let sending = encoder.write(&mut writer, write, |_| {});
        tokio::pin!(sending);
        for byte in [0, 2, b'c'] {
            assert!(futures::poll!(sending.as_mut()).is_pending());
            assert!(queue.flush_one().now_or_never().is_none());
            assert!(queue.take_sent_rtp().is_none());
            assert_eq!(peer.read_u8().await.unwrap(), byte);
            time::advance(Duration::from_millis(700)).await;
        }
        let at = time::Instant::now().into_std();
        sending.await.unwrap();
        assert_eq!(peer.read_u8().await.unwrap(), b'd');
        time::advance(Duration::from_secs(1)).await;
        let mut prefix = Vec::new();
        queue.record_completed_tcp(|packet, written| {
            prefix.push((packet.header.sequence_number, written))
        });
        assert_eq!(prefix, [(7, at)]);
        assert!(queue.is_empty() && queue.take_sent_rtp().is_none());
    }

    #[tokio::test]
    async fn tcp_write_zero_after_the_length_prefix_never_commits_rtp() {
        let (mut queue, write) = pending_rtp();
        let mut encoder = TcpWriter::new(1, Rfc4571Framed::new(2), Duration::from_secs(1));
        let mut wire = [0u8; 2];
        let mut socket = io::Cursor::new(wire.as_mut_slice());
        let error = encoder.write(&mut socket, write, |_| {}).await.unwrap_err();
        assert_eq!(wire, [0, 2]);
        assert_eq!(
            yams_diagnostics::find_source::<io::Error>(&error)
                .unwrap()
                .kind(),
            io::ErrorKind::WriteZero
        );
        assert!(matches!(queue.flush_one().await, Err(WriteError::Closed)));
        assert!(queue.take_sent_rtp().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_writer_renews_on_partial_writes_but_stops_when_the_peer_stalls() {
        use tokio::io::AsyncReadExt;
        let (mut writer, mut peer) = tokio::io::duplex(1);
        let mut encoder = TcpWriter::new(1, Rfc4571Framed::new(2), Duration::from_secs(1));
        let (mut queue, write) = pending_rtp();
        let sent = AtomicU64::new(0);
        let (result, ()) = tokio::join!(
            encoder.write(&mut writer, write, |n| {
                sent.fetch_add(n as u64, Ordering::Relaxed);
            }),
            async {
                for expected in &[0, 2] {
                    time::sleep(Duration::from_millis(700)).await;
                    assert_eq!(peer.read_u8().await.unwrap(), *expected);
                }
            }
        );
        let error = result.unwrap_err();
        assert!(matches!(error, WriteError::Timeout(_)));
        assert!(yams_diagnostics::find_source::<time::error::Elapsed>(&error).is_some());
        assert!(
            yams_diagnostics::DiagnosticReport::capture(&error)
                .to_string()
                .contains("total=4 written=3")
        );
        assert!(matches!(queue.flush_one().await, Err(WriteError::Closed)));
        assert!(queue.take_sent_rtp().is_none());
        assert_eq!(peer.read_u8().await.unwrap(), b'c');
        assert_eq!(sent.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn cancelled_join_keeps_the_selected_writer_failure() {
        use futures::FutureExt;
        use tokio::sync::oneshot;
        let mut tcp = Tcp::new(Duration::from_secs(1));
        let (outbound, _rx) = mpsc::channel(1);
        let (release, ready) = oneshot::channel();
        tcp.connections.insert(
            7,
            Connection {
                peer: "127.0.0.1:1234".parse().unwrap(),
                outbound,
                worker: AbortOnDropHandle::new(tokio::spawn(async move {
                    ready.await.unwrap();
                    Err(WriteError::Tcp(yams_diagnostics::ContextError::new(
                        std::io::Error::from(std::io::ErrorKind::ConnectionReset),
                    )))
                })),
            },
        );
        let selected = Some(TransportId::Tcp(7));
        assert!(tcp.complete_close(7, selected).now_or_never().is_none());
        assert_eq!(tcp.closing, Some(7));
        release.send(()).unwrap();
        let error = tcp.complete_close(7, selected).await.unwrap_err();
        assert_eq!(
            yams_diagnostics::find_source::<std::io::Error>(&error)
                .unwrap()
                .kind(),
            std::io::ErrorKind::ConnectionReset
        );
        assert!(tcp.connections.is_empty() && tcp.closing.is_none());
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
        let mut framed = FramedRead::new(
            srv_rx,
            Rfc4571Framed::new(webrtc_formats::ICE_TCP_MAX_FRAME_LEN),
        );
        let mut srv_writer = FramedWrite::new(
            srv_tx,
            Rfc4571Framed::new(webrtc_formats::ICE_TCP_MAX_FRAME_LEN),
        );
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
            let mut queue = WriteQueue::default();
            queue.select(Some(TransportId::Tcp(1)), 0);
            queue
                .send_tcp(1, tcp.sender(1).unwrap(), tail.clone(), false, None)
                .unwrap();
            queue
                .finish(Some((TransportId::Tcp(1), peer)), |_, _| unreachable!())
                .await
                .unwrap();
            tcp.finish(Some(TransportId::Tcp(1))).await.unwrap();
            assert_eq!(framed.next().await.unwrap().unwrap(), tail);
            assert!(framed.next().await.is_none());
            assert_eq!(
                tcp.bytes_received(),
                (2 + b"rtcp-rr-during-drain".len()) as u64
            );
            assert_eq!(tcp.bytes_sent(), (2 + tail.len()) as u64);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn tcp_bytes_received_counts_empty_frames_and_partial_trailing_eof() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let (client, (mut server, _)) =
            tokio::try_join!(TcpStream::connect(peer), listener.accept()).unwrap();
        let mut tcp = Tcp::new(Duration::from_secs(5));
        tcp.attach(1, peer, client);

        // 2-byte empty RFC 4571 frame + 7-byte valid frame + 3-byte truncated frame before EOF.
        let wire = b"\x00\x00\x00\x05hello\x00\x10X";
        server.write_all(wire).await.unwrap();
        server.shutdown().await.unwrap();
        drop(server);

        let Incoming::Frame(1, payload) = time::timeout(Duration::from_secs(2), tcp.rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected decoded non-empty RFC 4571 frame");
        };
        assert_eq!(&payload[..], b"hello");
        let Incoming::Closed(1) = time::timeout(Duration::from_secs(2), tcp.rx.recv())
            .await
            .unwrap()
            .unwrap()
        else {
            panic!("expected connection close event");
        };
        assert_eq!(tcp.bytes_received(), wire.len() as u64);
    }
}
