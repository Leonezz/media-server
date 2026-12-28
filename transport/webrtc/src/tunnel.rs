//! Async TLS/DTLS/TCP tunnel pool for Full-ICE `stuns:`, `turns:`, and `?transport=tcp` servers.
//!
//! Keeps all socket I/O and TLS/DTLS handshakes outside the pure Sans-I/O `IceAgent`.
//! Every task is owned by the pool's `JoinSet` and aborted immediately on drop.

use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use ice_formats::IceWireTransport;
use rtp_formats::packet::RtpTrivialPacket;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UdpSocket,
    sync::mpsc,
    task::JoinSet,
    time,
};
use tokio_util::codec::{Encoder, FramedRead};
use turn_formats::message::{Message as TurnMessage, MessageFramed};
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{WriteError, outbound::WRITE_TIMEOUT};
use webrtc_proto::{ice::ResolvedIceServer, transport::TransportId};
use yams_net::{
    dial::{Dialer, write_step},
    dtls::ClientDtlsEndpoint,
    tap::NoopTap,
    tls::ClientTlsConfig,
};

const TUNNEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const TUNNEL_QUEUE_CAP: usize = 128;
const TUNNEL_EVENT_CAP: usize = 256;

struct TunnelSlot {
    server_addr: SocketAddr,
    local_addr: SocketAddr,
    reliable: bool,
    tx: mpsc::Sender<Bytes>,
    // Exactly one entry per accepted write, including controls. Limits cover
    // queued, in-flight and written-but-not-yet-observed packets together.
    pending: VecDeque<Option<Box<RtpTrivialPacket>>>,
    failed: bool,
}

enum Notice {
    Packet(usize, Vec<u8>),
    Written(usize, Instant),
    Closed(usize, WriteError),
}

/// An inbound TURN message or a completed socket write. Only original RTP
/// carries history. Other writes also wake a producer paused for capacity.
pub enum IceTunnelEvent {
    Packet(TransportId, SocketAddr, Vec<u8>),
    Written(Option<Box<RtpTrivialPacket>>, Instant),
}

/// Owned pool of active TCP / TLS / DTLS tunnels to ICE servers.
pub struct IceTunnelPool {
    slots: Vec<TunnelSlot>,
    selected: Option<usize>,
    rx: mpsc::Receiver<Notice>,
    tasks: JoinSet<()>,
}

impl IceTunnelPool {
    pub fn empty() -> Self {
        let (_tx, rx) = mpsc::channel(1);
        Self {
            slots: Vec::new(),
            selected: None,
            rx,
            tasks: JoinSet::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Connect tunnels for every non-UDP entry in `servers`, skipping entries that fail.
    pub async fn connect(servers: &[ResolvedIceServer], tls_cfg: &ClientTlsConfig) -> Self {
        Self::connect_with_write_timeout(servers, tls_cfg, WRITE_TIMEOUT).await
    }

    /// The write deadline renews only on a positive transport write.
    pub async fn connect_with_write_timeout(
        servers: &[ResolvedIceServer],
        tls_cfg: &ClientTlsConfig,
        write_timeout: Duration,
    ) -> Self {
        let (in_tx, in_rx) = mpsc::channel(TUNNEL_EVENT_CAP);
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
                    tasks.spawn(async move {
                        let result = drive_stream(
                            connected.stream,
                            slot_idx,
                            &mut out_rx,
                            &in_tx,
                            write_timeout,
                        )
                        .await;
                        report_closed(&in_tx, slot_idx, result).await;
                    });
                    slots.push(TunnelSlot {
                        server_addr,
                        local_addr,
                        reliable: true,
                        tx: out_tx,
                        pending: VecDeque::new(),
                        failed: false,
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
                    if send_datagrams(&socket, init.packets_to_send, write_timeout)
                        .await
                        .is_err()
                    {
                        continue;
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
                                if send_datagrams(&socket, out.packets_to_send, write_timeout).await.is_err() || out.closed {
                                    ok = false;
                                    break;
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
                                if send_datagrams(&socket, out.packets_to_send, write_timeout).await.is_err() || out.closed {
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
                        let result =
                            drive_dtls(socket, dtls, slot_idx, &mut out_rx, &in_tx, write_timeout)
                                .await;
                        report_closed(&in_tx, slot_idx, result).await;
                    });
                    slots.push(TunnelSlot {
                        server_addr,
                        local_addr,
                        reliable: false,
                        tx: out_tx,
                        pending: VecDeque::new(),
                        failed: false,
                    });
                }
            }
        }
        drop(in_tx);
        Self {
            slots,
            selected: None,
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

    /// Use the physical route, after resolving a logical TURN allocation.
    pub fn select(&mut self, route: Option<(TransportId, SocketAddr)>) -> Result<(), WriteError> {
        self.selected = match route {
            Some((TransportId::IceTunnel(slot), _)) => Some(slot),
            _ => None,
        };
        self.check_selected()
    }

    fn check_selected(&self) -> Result<(), WriteError> {
        if let Some(index) = self.selected
            && self.slots.get(index).is_none_or(|slot| slot.failed)
        {
            return Err(WriteError::TunnelClosed);
        }
        Ok(())
    }

    /// Pause before another RTP batch, leaving room for control traffic.
    pub fn can_queue_media(&self) -> bool {
        self.selected.is_none_or(|index| {
            self.slots
                .get(index)
                .is_some_and(|slot| !slot.failed && slot.pending.len() < TUNNEL_QUEUE_CAP / 2)
        })
    }

    /// Acceptance only reserves a FIFO entry. History stays here until the
    /// writer reports the complete frame or datagram group on the wire.
    pub fn send(
        &mut self,
        slot: usize,
        bytes: Bytes,
        history: Option<Box<RtpTrivialPacket>>,
    ) -> Result<(), WriteError> {
        let entry = self.slots.get_mut(slot).ok_or(WriteError::TunnelClosed)?;
        let required = self.selected == Some(slot) || history.is_some();
        let result = if entry.failed {
            Err(WriteError::TunnelClosed)
        } else if entry.pending.len() >= TUNNEL_QUEUE_CAP {
            Err(WriteError::TunnelFull)
        } else {
            entry.tx.try_send(bytes).map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => WriteError::TunnelFull,
                mpsc::error::TrySendError::Closed(_) => WriteError::TunnelClosed,
            })
        };
        match result {
            Ok(()) => entry.pending.push_back(history),
            Err(error) if required => return Err(error),
            // Losing a probe on a different ICE path must not kill the session.
            Err(_) => {}
        }
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<IceTunnelEvent, WriteError> {
        self.check_selected()?;
        while let Some(notice) = self.rx.recv().await {
            match notice {
                Notice::Packet(slot, data) => {
                    return Ok(IceTunnelEvent::Packet(
                        TransportId::IceTunnel(slot),
                        self.slots[slot].server_addr,
                        data,
                    ));
                }
                Notice::Written(slot, at) => {
                    let history = self.slots[slot]
                        .pending
                        .pop_front()
                        .expect("accepted tunnel write");
                    return Ok(IceTunnelEvent::Written(history, at));
                }
                Notice::Closed(slot, error) => {
                    let entry = &mut self.slots[slot];
                    entry.pending.clear();
                    entry.failed = true;
                    if self.selected == Some(slot) {
                        return Err(error);
                    }
                }
            }
        }
        if self.selected.is_some() {
            return Err(WriteError::TunnelClosed);
        }
        // No worker can wake this branch. Avoid an always-ready EOF in select!.
        std::future::pending().await
    }

    /// EOF drains only the selected relay. Keep reading its bounded event
    /// queue so neither incoming TURN data nor old probes can block completion.
    pub async fn drain(
        &mut self,
        mut on_sent: impl FnMut(&RtpTrivialPacket, Instant),
    ) -> Result<(), WriteError> {
        self.check_selected()?;
        if let Some(index) = self.selected {
            while !self.slots[index].pending.is_empty() {
                if let IceTunnelEvent::Written(Some(packet), at) = self.recv().await? {
                    on_sent(&packet, at);
                }
            }
        }
        Ok(())
    }
}

impl Drop for IceTunnelPool {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}

async fn report_closed(tx: &mpsc::Sender<Notice>, slot: usize, result: Result<(), WriteError>) {
    let error = result.err().unwrap_or(WriteError::TunnelClosed);
    let _ = tx.send(Notice::Closed(slot, error)).await;
}

async fn write_and_confirm(
    tx: &mpsc::Sender<Notice>,
    slot: usize,
    write: impl Future<Output = Result<(), WriteError>>,
) -> Result<(), WriteError> {
    // Reserve before starting the write. After the final byte is accepted
    // even a simultaneous read EOF cannot cancel the completion notification.
    let permit = tx.reserve().await.map_err(|_| WriteError::TunnelClosed)?;
    write.await?;
    permit.send(Notice::Written(slot, time::Instant::now().into_std()));
    Ok(())
}

async fn drive_stream(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    slot: usize,
    outgoing: &mut mpsc::Receiver<Bytes>,
    tx: &mpsc::Sender<Notice>,
    idle: Duration,
) -> Result<(), WriteError> {
    let (reader, mut writer) = tokio::io::split(stream);
    let mut source = FramedRead::new(reader, MessageFramed);
    // A successful read must never cancel a partial write. Only a terminal
    // failure or closing the tunnel ends the other half of the connection.
    let write_frames = async {
        let mut buffer = BytesMut::new();
        while let Some(bytes) = outgoing.recv().await {
            let msg = TurnMessage::decode(&bytes).ctx(WriteError::Tunnel, |e| {
                frame!("ice.tunnel.decode", slot).with_reason(e.diagnostic())
            })?;
            buffer.clear();
            MessageFramed
                .encode(msg, &mut buffer)
                .ctx(WriteError::Tunnel, |e| {
                    frame!("ice.tunnel.frame", slot).with_reason(e.diagnostic())
                })?;
            write_and_confirm(tx, slot, async {
                let mut remaining = &buffer[..];
                // The final empty step flushes any buffered TLS ciphertext.
                while let Some(n) = time::timeout(idle, write_step(&mut writer, remaining))
                    .await
                    .ctx(WriteError::Timeout, |_| frame!("ice.tunnel.write", slot))?
                    .ctx(WriteError::Tunnel, |e| {
                        frame!("ice.tunnel.write", slot).with_reason(e.diagnostic())
                    })?
                {
                    remaining = &remaining[n..];
                }
                Ok(())
            })
            .await?;
        }
        Ok(())
    };
    let reader = async {
        while let Some(result) = source.next().await {
            let msg = result.ctx(WriteError::Tunnel, |e| {
                frame!("ice.tunnel.read", slot).with_reason(e.diagnostic())
            })?;
            let raw = msg.encode().ctx(WriteError::Tunnel, |e| {
                frame!("ice.tunnel.encode", slot).with_reason(e.diagnostic())
            })?;
            tx.send(Notice::Packet(slot, raw.to_vec()))
                .await
                .map_err(|_| WriteError::TunnelClosed)?;
        }
        Ok(())
    };
    tokio::select! {
        result = write_frames => result,
        result = reader => result,
    }
}

async fn send_datagrams(
    socket: &UdpSocket,
    packets: Vec<Vec<u8>>,
    idle: Duration,
) -> Result<(), WriteError> {
    for packet in packets {
        if packet.is_empty()
            || time::timeout(idle, socket.send(&packet))
                .await
                .ctx(WriteError::Timeout, |_| frame!("ice.tunnel.dtls.write"))?
                .ctx(WriteError::Tunnel, |e| {
                    frame!("ice.tunnel.dtls.write").with_reason(e.diagnostic())
                })?
                != packet.len()
        {
            return Err(io::Error::from(io::ErrorKind::WriteZero)).ctx(WriteError::Tunnel, |e| {
                frame!("ice.tunnel.dtls.incomplete").with_reason(e.diagnostic())
            });
        }
    }
    Ok(())
}

async fn drive_dtls(
    socket: UdpSocket,
    mut dtls: ClientDtlsEndpoint,
    slot: usize,
    outgoing: &mut mpsc::Receiver<Bytes>,
    tx: &mpsc::Sender<Notice>,
    idle: Duration,
) -> Result<(), WriteError> {
    let mut rbuf = vec![0u8; 65536];
    let mut tap = NoopTap;
    loop {
        let next_timeout = dtls.next_timeout();
        let out = tokio::select! {
            _ = async {
                match next_timeout {
                    Some(deadline) => time::sleep_until(deadline.into()).await,
                    None => std::future::pending::<()>().await,
                }
            } => dtls.handle_timeout(Instant::now(), &mut tap),
            outgoing = outgoing.recv() => {
                let Some(bytes) = outgoing else { return Ok(()) };
                let packets = dtls.send_app_data(Instant::now(), &bytes, &mut tap)
                    .ctx(WriteError::Tunnel, |e| frame!("ice.tunnel.dtls.protect", slot).with_reason(e.reason()))?;
                write_and_confirm(tx, slot, send_application(&socket, packets, idle)).await?;
                continue;
            }
            recv = socket.recv(&mut rbuf) => {
                let n = recv.ctx(WriteError::Tunnel, |e| frame!("ice.tunnel.dtls.read", slot).with_reason(e.diagnostic()))?;
                dtls.handle_packet(Instant::now(), &rbuf[..n], &mut tap)
            }
        }.ctx(WriteError::Tunnel, |e| frame!("ice.tunnel.dtls.input", slot).with_reason(e.reason()))?;
        send_datagrams(&socket, out.packets_to_send, idle).await?;
        for packet in out.app_packets {
            tx.send(Notice::Packet(slot, packet))
                .await
                .map_err(|_| WriteError::TunnelClosed)?;
        }
        if out.closed {
            return Ok(());
        }
    }
}

async fn send_application(
    socket: &UdpSocket,
    packets: Vec<Vec<u8>>,
    idle: Duration,
) -> Result<(), WriteError> {
    if packets.is_empty() {
        return Err(io::Error::from(io::ErrorKind::WriteZero)).ctx(WriteError::Tunnel, |e| {
            frame!("ice.tunnel.dtls.empty").with_reason(e.diagnostic())
        });
    }
    send_datagrams(socket, packets, idle).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::header::RtpHeaderBuilder;
    use tokio::io::{AsyncReadExt, DuplexStream, duplex};
    use tokio_util::codec::Framed;
    use turn_formats::channel_data::ChannelData;
    use webrtc_proto::types::IceServerConfig;

    fn channel_data() -> Bytes {
        ChannelData::new(0x4001, vec![1, 2, 3, 4, 5])
            .encode()
            .unwrap()
    }

    fn history(seq: u16) -> Box<RtpTrivialPacket> {
        let header = RtpHeaderBuilder::new(Default::default())
            .sequence_number(seq)
            .build();
        Box::new(RtpTrivialPacket::new(header, Bytes::from_static(b"rtp")))
    }

    fn stream_pool(capacity: usize) -> (IceTunnelPool, DuplexStream) {
        let (stream, peer) = duplex(capacity);
        let (tx, mut outgoing) = mpsc::channel(TUNNEL_QUEUE_CAP);
        let (events, rx) = mpsc::channel(TUNNEL_EVENT_CAP);
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let result = drive_stream(stream, 0, &mut outgoing, &events, WRITE_TIMEOUT).await;
            report_closed(&events, 0, result).await;
        });
        let server_addr = "127.0.0.1:3478".parse().unwrap();
        let mut pool = IceTunnelPool {
            slots: vec![TunnelSlot {
                server_addr,
                local_addr: "127.0.0.1:0".parse().unwrap(),
                reliable: true,
                tx,
                pending: VecDeque::new(),
                failed: false,
            }],
            selected: None,
            rx,
            tasks,
        };
        pool.select(Some((TransportId::IceTunnel(0), server_addr)))
            .unwrap();
        (pool, peer)
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_fully_flushed_turn_frame_confirms_history_and_drain_is_cancel_safe() {
        let (mut pool, mut peer) = stream_pool(4);
        let bytes = channel_data();
        pool.send(0, bytes.clone(), Some(history(7))).unwrap();
        let mut wire = [0; 12];
        peer.read_exact(&mut wire[..4]).await.unwrap();
        // Even a short write that made real progress is not a complete frame.
        let mut committed = Vec::new();
        assert!(
            time::timeout(
                Duration::from_millis(10),
                pool.drain(|packet, _| { committed.push(packet.header.sequence_number) })
            )
            .await
            .is_err()
        );
        assert!(committed.is_empty());
        let earliest = time::Instant::now().into_std();
        peer.read_exact(&mut wire[4..]).await.unwrap();
        assert_eq!(&wire[..bytes.len()], &bytes[..]);
        assert_eq!(&wire[bytes.len()..], &[0; 3]);
        pool.drain(|packet, at| {
            assert!(at >= earliest);
            committed.push(packet.header.sequence_number);
        })
        .await
        .unwrap();
        pool.drain(|_, _| panic!("duplicate completion"))
            .await
            .unwrap();
        assert_eq!(committed, [7]);
    }

    #[tokio::test]
    async fn loopback_tcp_drains_control_media_and_close_in_order() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = ResolvedIceServer {
            addr,
            config: IceServerConfig::turn(format!("turn:{addr}?transport=tcp"), "test", "test"),
        };
        let mut pool = IceTunnelPool::connect(&[server], &ClientTlsConfig::default()).await;
        pool.select(Some((TransportId::IceTunnel(0), addr)))
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut peer = Framed::new(stream, MessageFramed);
        for seq in [None, Some(11), Some(12), None] {
            pool.send(0, channel_data(), seq.map(history)).unwrap();
        }
        let mut committed = Vec::new();
        time::timeout(
            Duration::from_secs(2),
            pool.drain(|packet, _| committed.push(packet.header.sequence_number)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(committed, [11, 12]);
        assert!(pool.slots[0].pending.is_empty());
        for _ in 0..4 {
            assert_eq!(
                peer.next().await.unwrap().unwrap().encode().unwrap(),
                channel_data()
            );
        }
        drop(peer);
        assert!(matches!(pool.recv().await, Err(WriteError::TunnelClosed)));
    }

    #[tokio::test(start_paused = true)]
    async fn positive_stream_progress_renews_only_the_stalled_write_deadline() {
        let (mut pool, mut peer) = stream_pool(4);
        let start = time::Instant::now();
        pool.send(0, channel_data(), Some(history(9))).unwrap();
        for _ in 0..3 {
            tokio::task::yield_now().await;
            time::advance(WRITE_TIMEOUT * 3 / 4).await;
            peer.read_exact(&mut [0; 4]).await.unwrap();
        }
        assert!(start.elapsed() > WRITE_TIMEOUT);
        assert!(
            matches!(pool.recv().await, Ok(IceTunnelEvent::Written(Some(packet), _)) if packet.header.sequence_number == 9)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_blocked_pool_stops_the_writer_without_sending_the_tail() {
        let (mut pool, mut peer) = stream_pool(1);
        pool.send(0, channel_data(), Some(history(1))).unwrap();
        pool.send(0, channel_data(), Some(history(2))).unwrap();
        peer.read_exact(&mut [0; 1]).await.unwrap();
        drop(pool);
        let mut tail = Vec::new();
        peer.read_to_end(&mut tail).await.unwrap();
        assert!(tail.len() <= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_tunnel_preserves_the_completed_prefix_and_discards_unwritten_history() {
        let (mut pool, _peer) = stream_pool(32);
        pool.send(0, channel_data(), Some(history(3))).unwrap();
        pool.send(0, Bytes::new(), Some(history(4))).unwrap();
        pool.send(0, channel_data(), Some(history(5))).unwrap();
        let mut committed = Vec::new();
        let result = pool
            .drain(|packet, _| committed.push(packet.header.sequence_number))
            .await;
        assert!(matches!(result, Err(WriteError::Tunnel(_))));
        assert_eq!(committed, [3]);
        assert!(pool.slots[0].pending.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn failed_writer_does_not_commit_or_spin_after_retirement() {
        let (mut pool, mut peer) = stream_pool(4);
        pool.send(0, channel_data(), Some(history(1))).unwrap();
        peer.read_exact(&mut [0; 4]).await.unwrap();
        drop(peer);
        assert!(matches!(
            pool.drain(|_, _| panic!("closed write committed")).await,
            Err(WriteError::TunnelClosed | WriteError::Tunnel(_))
        ));
        assert!(matches!(
            pool.send(0, channel_data(), None),
            Err(WriteError::TunnelClosed)
        ));
        let selected = (TransportId::IceTunnel(0), pool.slots[0].server_addr);
        pool.select(None).unwrap();
        // A late connectivity probe on this path no longer owns the session.
        pool.send(0, channel_data(), None).unwrap();
        assert!(
            time::timeout(Duration::from_millis(10), pool.recv())
                .await
                .is_err()
        );
        assert!(matches!(
            pool.select(Some(selected)),
            Err(WriteError::TunnelClosed)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn pending_history_and_control_are_bounded_and_stalled_drain_fails() {
        let (mut pool, _peer) = stream_pool(1);
        for _ in 0..TUNNEL_QUEUE_CAP {
            pool.send(0, channel_data(), None).unwrap();
        }
        assert!(!pool.can_queue_media());
        assert!(matches!(
            pool.send(0, channel_data(), Some(history(99))),
            Err(WriteError::TunnelFull)
        ));
        assert!(matches!(
            pool.send(0, channel_data(), None),
            Err(WriteError::TunnelFull)
        ));
        assert_eq!(pool.slots[0].pending.len(), TUNNEL_QUEUE_CAP);
        assert!(matches!(
            pool.drain(|_, _| panic!("unwritten RTP")).await,
            Err(WriteError::Timeout(_))
        ));
        assert!(pool.slots[0].pending.is_empty());
    }

    #[tokio::test]
    async fn dtls_confirms_only_a_complete_nonempty_datagram_group() {
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender.connect(peer.local_addr().unwrap()).await.unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        for packets in [vec![], vec![vec![1], vec![]]] {
            assert!(
                write_and_confirm(&tx, 0, send_application(&sender, packets, WRITE_TIMEOUT))
                    .await
                    .is_err()
            );
            assert!(rx.try_recv().is_err());
        }
        write_and_confirm(
            &tx,
            0,
            send_application(&sender, vec![vec![2], vec![3]], WRITE_TIMEOUT),
        )
        .await
        .unwrap();
        assert!(matches!(rx.try_recv(), Ok(Notice::Written(0, _))));
        assert!(rx.try_recv().is_err());
        for expected in 1..=3 {
            let mut buf = [0; 1];
            assert_eq!(peer.recv(&mut buf).await.unwrap(), 1);
            assert_eq!(buf, [expected]);
        }
    }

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
                pending: VecDeque::new(),
                failed: false,
            }],
            selected: None,
            rx: mpsc::channel(1).1,
            tasks: JoinSet::new(),
        };
        assert!(!pool.slots[0].reliable);
        pool.register_on(&mut ice);
    }
}
