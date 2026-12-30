//! Bound RTP/RTCP sockets for UDP tracks. Track indices also count interleaved
//! tracks, so use the index the engine actually committed for each pair.
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};

use tokio::{io::ReadBuf, net::UdpSocket};
use utils::net::{bind_random_even_udp, recv_queued_udp};
use yams_diagnostics::FailureCount;

use crate::{
    engine::{RtspUdpDatagram, RtspUdpSendOutcome},
    errors::{RtspServerError, RtspServerResult},
};

pub(super) struct UdpPair {
    rtp_sock: UdpSocket,
    // None means SETUP agreed to the first socket for both protocols.
    rtcp_sock: Option<UdpSocket>,
    rtp_port: u16,
}

impl UdpPair {
    pub(super) async fn bind(
        peer_ip: IpAddr,
        (peer_rtp_port, peer_rtcp_port): (u16, u16),
    ) -> RtspServerResult<Self> {
        let bind_ip = if peer_ip.is_ipv6() {
            IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        };

        let pair = bind_random_even_udp(|even| async move {
            let rtp_sock = UdpSocket::bind(SocketAddr::new(bind_ip, even)).await?;
            let rtcp_sock = if peer_rtp_port == peer_rtcp_port {
                None
            } else {
                Some(UdpSocket::bind(SocketAddr::new(bind_ip, even + 1)).await?)
            };
            Ok(Self {
                rtp_sock,
                rtcp_sock,
                rtp_port: even,
            })
        })
        .await
        .map_err(|error| RtspServerError::IoError(error.source))?;
        if let Some(socket) = &pair.rtcp_sock {
            socket
                .connect(SocketAddr::new(peer_ip, peer_rtcp_port))
                .await?;
        }
        pair.rtp_sock
            .connect(SocketAddr::new(peer_ip, peer_rtp_port))
            .await?;
        Ok(pair)
    }

    pub(super) fn ports(&self) -> (u16, u16) {
        (
            self.rtp_port,
            self.rtp_port + u16::from(self.rtcp_sock.is_some()),
        )
    }

    fn receiver(&self, control: bool) -> Option<&UdpSocket> {
        if control {
            self.rtcp_sock.as_ref()
        } else {
            Some(&self.rtp_sock)
        }
    }

    fn is_control(&self, rtcp_socket: bool, data: &[u8]) -> bool {
        rtcp_socket || (self.rtcp_sock.is_none() && rtp_session::mux::is_rtcp_packet(data))
    }

    fn sender(&self, rtcp: bool) -> &UdpSocket {
        if rtcp {
            self.rtcp_sock.as_ref().unwrap_or(&self.rtp_sock)
        } else {
            &self.rtp_sock
        }
    }
}

// Snapshot before publishing (which may await). Bound both a flood of
// tiny datagrams and a burst of full-sized ones, including the final read.
const RECORD_BURST_PACKETS: usize = 128;
// A full RTP burst must not starve a final SR or BYE on a separate port.
const RECORD_CONTROL_PACKETS: usize = 16;
const RECORD_BURST_BYTES: usize = 256 * 1024;

pub(super) enum RecordingEdge {
    Control(usize),
    Finish,
}

pub(super) struct RecordingPacket {
    pub(super) index: usize,
    pub(super) rtcp: bool,
    pub(super) data: Vec<u8>,
}

#[derive(Default)]
pub(super) struct UdpTracks {
    scratch: Vec<u8>,
    tail_errors: FailureCount,
    pairs: Vec<(usize, UdpPair)>,
    next: AtomicUsize,
}

impl UdpTracks {
    pub(super) fn add(&mut self, index: usize, pair: UdpPair) {
        self.pairs.push((index, pair));
    }

    pub(super) fn clear(&mut self) {
        self.pairs.clear();
        self.scratch = Vec::new();
        self.next.store(0, Ordering::Relaxed);
    }

    pub(super) async fn send(&self, packet: Option<&RtspUdpDatagram>) -> RtspUdpSendOutcome {
        let Some(packet) = packet else {
            return std::future::pending().await;
        };
        let Some((_, pair)) = self.pairs.iter().find(|(i, _)| *i == packet.track_index) else {
            return RtspUdpSendOutcome::Io(io::Error::other("UDP track released"));
        };
        let socket = pair.sender(packet.is_rtcp);
        send_with_deadline(packet.deadline, socket.send(&packet.payload)).await
    }

    pub(super) fn try_send(&self, packet: &RtspUdpDatagram) -> Option<RtspUdpSendOutcome> {
        let Some((_, pair)) = self.pairs.iter().find(|(i, _)| *i == packet.track_index) else {
            return Some(RtspUdpSendOutcome::Io(io::Error::other(
                "UDP track released",
            )));
        };
        let socket = pair.sender(packet.is_rtcp);
        if tokio::time::Instant::from_std(packet.deadline) <= tokio::time::Instant::now() {
            return Some(RtspUdpSendOutcome::QueueExpired);
        }
        match socket.try_send(&packet.payload) {
            Ok(n) => Some(RtspUdpSendOutcome::Sent(n)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => None,
            Err(err) => Some(RtspUdpSendOutcome::Io(err)),
        }
    }

    /// Snapshot a bounded burst without waiting for another readiness notification.
    /// Separate RTP and RTCP ports have no common FIFO. Visit each eligible RTP
    /// socket once per pass before looking at control. A muxed port is one FIFO.
    pub(super) fn recording_tail(&mut self, edge: RecordingEdge) -> Vec<RecordingPacket> {
        let mut packets = Vec::new();
        let pairs = match edge {
            RecordingEdge::Control(track) => {
                let Some(entry) = self.pairs.iter().find(|(index, _)| *index == track) else {
                    return packets;
                };
                if entry.1.rtcp_sock.is_none() {
                    return packets;
                }
                std::slice::from_ref(entry)
            }
            RecordingEdge::Finish => &self.pairs[..],
        };
        if pairs.is_empty() {
            return packets;
        }
        self.scratch.resize(super::UDP_READ_SCRATCH_LEN, 0);
        let first = self.next.load(Ordering::Relaxed) / 2;
        for control in [false, true] {
            if control && matches!(edge, RecordingEdge::Control(_)) {
                break;
            }
            let mut bytes = 0;
            let base = packets.len();
            let limit = if control {
                RECORD_CONTROL_PACKETS
            } else {
                RECORD_BURST_PACKETS
            };
            'phase: loop {
                let start = packets.len();
                for offset in 0..pairs.len() {
                    let (index, pair) = &pairs[(first + offset) % pairs.len()];
                    let Some(socket) = pair.receiver(control) else {
                        continue;
                    };
                    // This opportunistic read must not discard earlier
                    // datagrams or stop the engine flushing accepted media.
                    let n = match recv_queued_udp(socket, &mut self.scratch) {
                        Ok(n) => n,
                        Err(error) => {
                            if error.kind() != io::ErrorKind::WouldBlock
                                && let Some(count) = self.tail_errors.record()
                            {
                                tracing::debug!(code = "rtsp.udp.record_tail", track_index = *index, rtcp = control, kind = ?error.kind(), count, "could not read queued recording datagram");
                            }
                            continue;
                        }
                    };
                    let data = &self.scratch[..n];
                    packets.push(RecordingPacket {
                        index: *index,
                        rtcp: pair.is_control(control, data),
                        data: data.to_vec(),
                    });
                    bytes += n;
                    if packets.len() - base >= limit
                        || bytes > RECORD_BURST_BYTES - self.scratch.len()
                    {
                        break 'phase;
                    }
                }
                if packets.len() == start {
                    break;
                }
            }
        }
        packets
    }

    pub(super) async fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, bool, usize)> {
        std::future::poll_fn(|cx| {
            let count = 2 * self.pairs.len();
            let first = self.next.load(Ordering::Relaxed);
            for offset in 0..count {
                let slot = (first + offset) % count;
                let (index, pair) = &self.pairs[slot / 2];
                let rtcp = slot % 2 == 1;
                let Some(socket) = pair.receiver(rtcp) else {
                    continue;
                };
                let mut rb = ReadBuf::new(buf);
                if let Poll::Ready(result) = socket.poll_recv(cx, &mut rb) {
                    result?;
                    self.next.store(slot + 1, Ordering::Relaxed);
                    let rtcp = pair.is_control(rtcp, rb.filled());
                    return Poll::Ready(Ok((*index, rtcp, rb.filled().len())));
                }
            }
            Poll::Pending
        })
        .await
    }
}

async fn send_with_deadline<F>(deadline: std::time::Instant, send: F) -> RtspUdpSendOutcome
where
    F: std::future::Future<Output = io::Result<usize>>,
{
    let deadline = tokio::time::Instant::from_std(deadline);
    if deadline <= tokio::time::Instant::now() {
        return RtspUdpSendOutcome::QueueExpired;
    }
    match tokio::time::timeout_at(deadline, send).await {
        Ok(Ok(n)) => RtspUdpSendOutcome::Sent(n),
        Ok(Err(err)) => RtspUdpSendOutcome::Io(err),
        Err(_) => RtspUdpSendOutcome::SendTimedOut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn recording_control_drains_only_the_paired_rtp_fifo_and_never_reads_past_muxed_bye() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let peer = || std::net::UdpSocket::bind((ip, 0)).unwrap();
        let (rtp, rtcp, mux) = (peer(), peer(), peer());
        let port = |socket: &std::net::UdpSocket| socket.local_addr().unwrap().port();
        let split = UdpPair::bind(ip, (port(&rtp), port(&rtcp))).await.unwrap();
        let shared = UdpPair::bind(ip, (port(&mux), port(&mux))).await.unwrap();
        let (media, control) = split.ports();
        let dest = shared.ports().0;
        let mut tracks = UdpTracks::default();
        tracks.add(3, split);
        tracks.add(5, shared);
        let bye = [0x81, 203, 0, 1, 1, 2, 3, 4];
        let packet = [0x80, 0xe0, 0, 4, 0, 0, 0, 0, 1, 2, 3, 4];
        mux.send_to(&bye, (ip, dest)).unwrap();
        mux.send_to(&packet, (ip, dest)).unwrap();
        rtcp.send_to(&bye, (ip, control)).unwrap();
        rtp.send_to(&packet, (ip, media)).unwrap();
        assert!(tracks.recording_tail(RecordingEdge::Control(1)).is_empty());
        assert!(tracks.recording_tail(RecordingEdge::Control(5)).is_empty());
        let pending = tracks.recording_tail(RecordingEdge::Control(3));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].index, 3);
        assert!(!pending[0].rtcp);
        assert_eq!(pending[0].data, packet);
        let rest = tracks.recording_tail(RecordingEdge::Finish);
        assert_eq!(
            rest.iter().map(|p| (p.index, p.rtcp)).collect::<Vec<_>>(),
            [(5, true), (5, false), (3, true)]
        );
        assert_eq!(rest[0].data, bye);
        assert_eq!(rest[1].data, packet);
        assert_eq!(rest[2].data, bye);
        assert!(tracks.recording_tail(RecordingEdge::Finish).is_empty());
    }

    #[tokio::test]
    async fn mux_sends_and_classifies_both_protocols_on_one_connected_socket() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let peer = UdpSocket::bind((ip, 0)).await.unwrap();
        let port = peer.local_addr().unwrap().port();
        let pair = UdpPair::bind(ip, (port, port)).await.unwrap();
        assert!(pair.rtcp_sock.is_none());
        let (rtp, rtcp) = pair.ports();
        assert_eq!(rtp, rtcp);
        let mut tracks = UdpTracks::default();
        tracks.add(3, pair);
        let mut buffer = [0; 64];
        tokio::time::timeout(Duration::from_secs(2), async {
            for (control, data) in [
                (false, &[0x80, 0xe0, 0, 4, 0, 0, 0, 0, 1, 2, 3, 4][..]),
                (true, &[0x80, 201, 0, 1, 1, 2, 3, 4][..]),
            ] {
                let dgram = RtspUdpDatagram::test_dummy(3, control, Instant::now() + Duration::from_secs(1), data);
                assert!(matches!(tracks.send(Some(&dgram)).await, RtspUdpSendOutcome::Sent(n) if n == data.len()));
                let (n, source) = peer.recv_from(&mut buffer).await.unwrap();
                assert_eq!(source.port(), rtp);
                assert_eq!(&buffer[..n], data);
                peer.send_to(data, source).await.unwrap();
                assert_eq!(tracks.receive(&mut buffer).await.unwrap(), (3, control, data.len()));
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn udp_tracks_distinguish_queue_expiry_from_sent_and_burst_try_send() {
        let peer_rtp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_rtcp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let pair = UdpPair::bind(
            "127.0.0.1".parse().unwrap(),
            (
                peer_rtp.local_addr().unwrap().port(),
                peer_rtcp.local_addr().unwrap().port(),
            ),
        )
        .await
        .unwrap();
        let mut tracks = UdpTracks::default();
        tracks.add(0, pair);

        let now = Instant::now();
        let expired = RtspUdpDatagram::test_dummy(0, false, now - Duration::from_millis(1), b"old");
        assert!(matches!(
            tracks.send(Some(&expired)).await,
            RtspUdpSendOutcome::QueueExpired
        ));
        assert!(matches!(
            tracks.try_send(&expired),
            Some(RtspUdpSendOutcome::QueueExpired)
        ));

        let fresh_a = RtspUdpDatagram::test_dummy(0, false, now + Duration::from_secs(1), b"pkt-a");
        let fresh_b = RtspUdpDatagram::test_dummy(0, false, now + Duration::from_secs(1), b"pkt-b");
        assert!(matches!(
            tracks.send(Some(&fresh_a)).await,
            RtspUdpSendOutcome::Sent(5)
        ));
        assert!(matches!(
            tracks.try_send(&fresh_b),
            Some(RtspUdpSendOutcome::Sent(5))
        ));

        let mut buf = [0u8; 32];
        let (len_a, _) = peer_rtp.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..len_a], b"pkt-a");
        let (len_b, _) = peer_rtp.recv_from(&mut buf).await.unwrap();
        assert_eq!(&buf[..len_b], b"pkt-b");
    }

    #[tokio::test(start_paused = true)]
    async fn send_with_deadline_distinguishes_queue_expiry_send_timeout_sent_and_io_error() {
        let t0 = tokio::time::Instant::now().into_std();

        // Pre-expired datagram returns QueueExpired without polling the socket send future.
        let mut polled = false;
        let outcome = send_with_deadline(
            t0,
            std::future::poll_fn(|_| {
                polled = true;
                Poll::Ready(Ok(1))
            }),
        )
        .await;
        assert!(matches!(outcome, RtspUdpSendOutcome::QueueExpired));
        assert!(!polled, "pre-expired datagram must not poll socket send");

        // Blocked socket that becomes writable just before deadline (249ms < 250ms) succeeds.
        let deadline = t0 + Duration::from_millis(250);
        let outcome = send_with_deadline(deadline, async {
            tokio::time::sleep(Duration::from_millis(249)).await;
            Ok(120)
        })
        .await;
        assert!(matches!(outcome, RtspUdpSendOutcome::Sent(120)));

        // Blocked socket that stays Pending past deadline returns SendTimedOut.
        let now = tokio::time::Instant::now().into_std();
        let outcome = send_with_deadline(
            now + Duration::from_millis(250),
            std::future::pending::<io::Result<usize>>(),
        )
        .await;
        assert!(matches!(outcome, RtspUdpSendOutcome::SendTimedOut));

        // Immediate or delayed I/O error preserves the underlying ErrorKind.
        let now = tokio::time::Instant::now().into_std();
        let outcome = send_with_deadline(now + Duration::from_millis(250), async {
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "icmp"))
        })
        .await;
        assert!(matches!(
            outcome,
            RtspUdpSendOutcome::Io(err) if err.kind() == io::ErrorKind::ConnectionRefused
        ));
    }
}
