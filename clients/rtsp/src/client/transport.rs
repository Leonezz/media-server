//! TCP/TLS and per-track UDP socket ownership for one RTSP connection.
use std::{
    collections::VecDeque,
    io,
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};

use tokio::{
    io::{AsyncWriteExt, ReadBuf},
    net::UdpSocket,
    time::Instant,
};
use utils::net::{RandomUdpBindError, bind_random_even_udp, recv_queued_udp};
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{
    engine::{RtspClientEngine, RtspNegotiatedTransport, RtspUdpOutbound},
    errors::{RtspClientError, RtspClientResult},
};

struct UdpClientTrackSockets {
    track_index: usize,
    rtp_sock: UdpSocket,
    // Keep the spare socket bound until SETUP confirms multiplexing.
    rtcp_sock: Option<UdpSocket>,
    connected: bool,
    multicast: Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)>,
}

impl Drop for UdpClientTrackSockets {
    fn drop(&mut self) {
        if let Some((group, interface)) = self.multicast {
            let _ = self.rtp_sock.leave_multicast_v4(group, interface);
            if let Some(rtcp) = &self.rtcp_sock {
                let _ = rtcp.leave_multicast_v4(group, interface);
            }
        }
    }
}

// Bound the synchronous snapshot at a PLAY boundary, including empty
// datagrams. Its payload budget matches the requested session receive buffers.
const SESSION_RECEIVE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TAIL_DATAGRAMS: usize = 4096;

pub(super) type PlaybackTail = VecDeque<RtspClientResult<PlaybackDatagram>>;

pub(super) struct PlaybackDatagram {
    pub(super) track: usize,
    pub(super) rtcp: bool,
    pub(super) data: Box<[u8]>,
}

pub(super) enum PlaybackEdge {
    /// Only a BYE read on a dedicated control socket needs reordering.
    Bye {
        track: usize,
    },
    Eof,
}

#[derive(Default)]
pub(super) struct UdpTracks {
    entries: Vec<UdpClientTrackSockets>,
    next: AtomicUsize,
}

impl UdpTracks {
    pub(super) async fn bind(
        &mut self,
        track_index: usize,
        local_ip: IpAddr,
    ) -> RtspClientResult<(SocketAddr, SocketAddr)> {
        let (rtp_sock, rtcp_sock) = bind_even_odd_udp_pair(local_ip, track_index).await?;
        let local = (rtp_sock.local_addr()?, rtcp_sock.local_addr()?);
        self.entries.push(UdpClientTrackSockets {
            track_index,
            rtp_sock,
            rtcp_sock: Some(rtcp_sock),
            connected: false,
            multicast: None,
        });
        Ok(local)
    }

    pub(super) fn join_multicast(
        &mut self,
        track_index: usize,
        group: std::net::Ipv4Addr,
        rtp_port: u16,
        rtcp_port: u16,
        interface: std::net::Ipv4Addr,
    ) -> RtspClientResult<()> {
        let bind_one = |port: u16, rtcp: bool| -> RtspClientResult<UdpSocket> {
            let sock = socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )
            .ctx(RtspClientError::Datagram, |error| {
                frame!("rtsp.mcast.socket", track = track_index, rtcp, port)
                    .with_reason(error.diagnostic())
            })?;
            sock.set_reuse_address(true)
                .ctx(RtspClientError::Datagram, |error| {
                    frame!("rtsp.mcast.reuse_addr", track = track_index, rtcp, port)
                        .with_reason(error.diagnostic())
                })?;
            #[cfg(unix)]
            sock.set_reuse_port(true)
                .ctx(RtspClientError::Datagram, |error| {
                    frame!("rtsp.mcast.reuse_port", track = track_index, rtcp, port)
                        .with_reason(error.diagnostic())
                })?;
            sock.set_nonblocking(true)
                .ctx(RtspClientError::Datagram, |error| {
                    frame!("rtsp.mcast.nonblocking", track = track_index, rtcp, port)
                        .with_reason(error.diagnostic())
                })?;
            sock.bind(&std::net::SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, port).into())
                .ctx(RtspClientError::Datagram, |error| {
                    frame!("rtsp.mcast.bind", track = track_index, rtcp, port)
                        .with_reason(error.diagnostic())
                })?;
            sock.join_multicast_v4(&group, &interface)
                .ctx(RtspClientError::Datagram, |error| {
                    frame!("rtsp.mcast.join", track = track_index, rtcp, port)
                        .with_reason(error.diagnostic())
                })?;
            UdpSocket::from_std(sock.into()).ctx(RtspClientError::Datagram, |error| {
                frame!("rtsp.mcast.tokio", track = track_index, rtcp, port)
                    .with_reason(error.diagnostic())
            })
        };
        let rtp_sock = bind_one(rtp_port, false)?;
        let rtcp_sock = bind_one(rtcp_port, true)?;
        self.entries.push(UdpClientTrackSockets {
            track_index,
            rtp_sock,
            rtcp_sock: Some(rtcp_sock),
            connected: true,
            multicast: Some((group, interface)),
        });
        Ok(())
    }

    pub(super) fn remove(&mut self, index: usize) {
        self.entries.retain(|entry| entry.track_index != index);
    }

    pub(super) async fn connect(
        &mut self,
        index: usize,
        transport: &RtspNegotiatedTransport,
    ) -> RtspClientResult<()> {
        if let RtspNegotiatedTransport::UdpUnicast {
            remote_rtp,
            remote_rtcp,
            ..
        } = transport
            && let Some(entry) = self
                .entries
                .iter_mut()
                .find(|entry| entry.track_index == index)
        {
            if transport.rtcp_mux() {
                entry.rtcp_sock = None;
            }
            for (socket, remote, rtcp) in std::iter::once((&entry.rtp_sock, *remote_rtp, false))
                .chain(
                    entry
                        .rtcp_sock
                        .as_ref()
                        .map(|socket| (socket, *remote_rtcp, true)),
                )
            {
                socket
                    .connect(remote)
                    .await
                    .ctx(RtspClientError::Datagram, |error| {
                        frame!(
                            "rtsp.udp.connect",
                            track = index,
                            rtcp,
                            port = remote.port()
                        )
                        .with_reason(error.diagnostic())
                    })?;
            }
            entry.connected = true;
        }
        Ok(())
    }

    pub(super) fn rtp_receive_buffer(&self, track: usize) -> Option<usize> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.track_index == track)?;
        socket2::SockRef::from(&entry.rtp_sock)
            .recv_buffer_size()
            .ok()
    }

    // Accommodate bursts of fragmented access units without adding a
    // second, unbounded queue above the delivery driver. These are requested
    // sizes. The kernel can clamp, double or reject SO_RCVBUF.
    pub(super) fn tune_receiver(&self, track: usize, tracks: usize) {
        const TRACK_BUDGET: usize = 2 * 1024 * 1024;
        let Some(entry) = self.entries.iter().find(|entry| entry.track_index == track) else {
            return;
        };
        let requested = (SESSION_RECEIVE_BYTES / tracks.max(1)).min(TRACK_BUDGET);
        let socket = socket2::SockRef::from(&entry.rtp_sock);
        if let Ok(current) = socket.recv_buffer_size()
            && current < requested
            && let Err(error) = socket.set_recv_buffer_size(requested)
        {
            log_failure!(
                DEBUG,
                "rtsp.udp.receive_buffer",
                &error,
                error.diagnostic_or("rtsp.udp.receive_buffer"),
                "Using the platform UDP receive buffer",
                track = track,
                requested = requested,
                current = current
            );
        }
    }

    // Share the cursor across blocking reads and nonblocking burst drains.
    // Never allow a busy first track to starve RTCP or another RTP track.
    fn connected(&self) -> impl Iterator<Item = (usize, usize, bool, &UdpSocket)> {
        let slots = self.entries.len() * 2;
        let first = self.next.load(Ordering::Relaxed);
        (0..slots).filter_map(move |offset| {
            let slot = (first + offset) % slots;
            let entry = &self.entries[slot / 2];
            if !entry.connected {
                return None;
            }
            let rtcp = slot % 2 == 1;
            let socket = if rtcp {
                entry.rtcp_sock.as_ref()?
            } else {
                &entry.rtp_sock
            };
            Some((slot, entry.track_index, rtcp, socket))
        })
    }

    pub(super) async fn receive(&self, buf: &mut [u8]) -> RtspClientResult<(usize, bool, usize)> {
        std::future::poll_fn(|cx| {
            for (slot, index, is_rtcp, socket) in self.connected() {
                let mut rb = ReadBuf::new(buf);
                if let Poll::Ready(res) = socket.poll_recv(cx, &mut rb) {
                    res.ctx(RtspClientError::Datagram, |error| {
                        frame!("rtsp.udp.receive", track = index, rtcp = is_rtcp)
                            .with_reason(error.diagnostic())
                    })?;
                    self.next.store(slot + 1, Ordering::Relaxed);
                    return Poll::Ready(Ok((index, is_rtcp, rb.filled().len())));
                }
            }
            Poll::Pending
        })
        .await
    }

    pub(super) async fn send(&self, dgram: Option<&RtspUdpOutbound>) -> RtspClientResult<()> {
        let Some(dgram) = dgram else {
            return std::future::pending().await;
        };
        let Some(track) = self
            .entries
            .iter()
            .find(|s| s.track_index == dgram.track_index)
        else {
            return check_send(dgram, Err(io::ErrorKind::NotConnected.into()));
        };
        let socket = if dgram.is_rtcp {
            track.rtcp_sock.as_ref().unwrap_or(&track.rtp_sock)
        } else {
            &track.rtp_sock
        };
        let sent = if track.connected && track.multicast.is_none() {
            socket.send(&dgram.payload).await
        } else {
            socket.send_to(&dgram.payload, dgram.remote_addr).await
        };
        check_send(dgram, sent)
    }

    /// Freeze only packets already queued at the edge. Never wait for
    /// another datagram or probe again after yielding to a blocked sink.
    /// The reactor may not have observed readiness on the other port yet.
    pub(super) fn playback_tail(&self, edge: PlaybackEdge, scratch: &mut [u8]) -> PlaybackTail {
        let mut tail = PlaybackTail::new();
        if let Err(error) = self.fill_playback_tail(
            edge,
            scratch,
            &mut tail,
            MAX_TAIL_DATAGRAMS,
            SESSION_RECEIVE_BYTES,
        ) {
            // Report a read failure only after delivering the accepted prefix.
            tail.push_back(Err(error));
        }
        tail
    }

    fn fill_playback_tail(
        &self,
        edge: PlaybackEdge,
        scratch: &mut [u8],
        tail: &mut PlaybackTail,
        max_datagrams: usize,
        max_bytes: usize,
    ) -> RtspClientResult<()> {
        let control = match edge {
            PlaybackEdge::Bye { track } => Some(track),
            PlaybackEdge::Eof => None,
        };
        let mut bytes = 0;
        let mut count = 0;
        // Only separate sockets need ordering. Multiplexed RTP/RTCP stays
        // in its single FIFO, classified by the engine after dequeue.
        for rtcp in [false, true] {
            if rtcp && control.is_some() {
                break;
            }
            loop {
                let before = tail.len();
                for (_, track, is_control, socket) in self.connected() {
                    if is_control != rtcp || control.is_some_and(|i| i != track) {
                        continue;
                    }
                    let Some(n) = check_receive(track, rtcp, recv_queued_udp(socket, scratch))?
                    else {
                        continue;
                    };
                    bytes += n;
                    count += 1;
                    if count > max_datagrams || bytes > max_bytes {
                        // An exact fit is legal. Only an actual excess
                        // datagram proves the snapshot would be truncated.
                        return Err(RtspClientError::Protocol(
                            "RTSP UDP playback backlog exceeds the receive budget".to_owned(),
                        ));
                    }
                    tail.push_back(Ok(PlaybackDatagram {
                        track,
                        rtcp,
                        data: scratch[..n].into(),
                    }));
                }
                if tail.len() == before {
                    break;
                }
            }
        }

        Ok(())
    }

    pub(super) fn try_receive(
        &self,
        buf: &mut [u8],
    ) -> RtspClientResult<Option<(usize, bool, usize)>> {
        for (slot, index, is_rtcp, socket) in self.connected() {
            if let Some(n) = check_receive(index, is_rtcp, socket.try_recv(buf))? {
                self.next.store(slot + 1, Ordering::Relaxed);
                return Ok(Some((index, is_rtcp, n)));
            }
        }
        Ok(None)
    }
}

fn check_receive(
    track: usize,
    rtcp: bool,
    result: io::Result<usize>,
) -> RtspClientResult<Option<usize>> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        result => result.map(Some).ctx(RtspClientError::Datagram, |error| {
            frame!("rtsp.udp.drain", track, rtcp).with_reason(error.diagnostic())
        }),
    }
}

fn check_send(dgram: &RtspUdpOutbound, sent: io::Result<usize>) -> RtspClientResult<()> {
    let track = dgram.track_index;
    let rtcp = dgram.is_rtcp;
    let expected = dgram.payload.len();
    let written = sent.ctx(RtspClientError::Datagram, |error| {
        frame!("rtsp.udp.send", track, rtcp, expected).with_reason(error.diagnostic())
    })?;
    if written != expected {
        return Err(RtspClientError::ShortDatagram {
            track,
            rtcp,
            written,
            expected,
        });
    }
    Ok(())
}

pub(super) async fn flush_all_outbound(
    engine: &mut RtspClientEngine,
    transport: &mut (impl tokio::io::AsyncWrite + Unpin),
    udp_sockets: &UdpTracks,
) -> RtspClientResult<()> {
    while engine.has_pending_udp() {
        udp_sockets.send(engine.pending_udp()).await?;
        engine.pop_outbound_udp(Instant::now().into_std());
    }
    while engine.has_pending_outbound() {
        let written = transport.write(engine.out_buf()).await?;
        if written == 0 {
            return Err(RtspClientError::UnexpectedEof("tcp_write_zero"));
        }
        engine.on_outbound_written(Instant::now().into_std(), written);
    }
    transport.flush().await?;
    Ok(())
}

async fn bind_even_odd_udp_pair(
    local_ip: IpAddr,
    track: usize,
) -> RtspClientResult<(UdpSocket, UdpSocket)> {
    match bind_random_even_udp(|even| async move {
        let rtp = UdpSocket::bind(SocketAddr::new(local_ip, even)).await?;
        let rtcp = UdpSocket::bind(SocketAddr::new(local_ip, even + 1)).await?;
        Ok((rtp, rtcp))
    })
    .await
    {
        Ok(pair) => Ok(pair),
        Err(RandomUdpBindError {
            attempt,
            even,
            source,
        }) => Err(source).ctx(RtspClientError::Datagram, |error| {
            frame!(
                "rtsp.udp.bind",
                track,
                attempt,
                even,
                ipv6 = local_ip.is_ipv6()
            )
            .with_reason(error.diagnostic())
        }),
    }
}

#[cfg(test)]
impl UdpTracks {
    // A successful send_to does not guarantee loopback delivery yet. Observe
    // one pending datagram without consuming it or advancing the reactor.
    pub(super) fn wait_for_queued_rtp(&self, track: usize) {
        let socket = &self
            .entries
            .iter()
            .find(|e| e.track_index == track)
            .unwrap()
            .rtp_sock;
        let probe: std::net::UdpSocket = socket2::SockRef::from(socket).try_clone().unwrap().into();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut bytes = vec![0; usize::from(u16::MAX)];
        loop {
            match probe.peek(&mut bytes) {
                Ok(_) => return,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::yield_now()
                }
                Err(e) => panic!("waiting for queued RTP: {e}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yams_diagnostics::{DiagnosticReport, find_source};

    #[tokio::test]
    async fn random_udp_bind_retries_only_port_collisions_and_preserves_the_os_error() {
        let mut calls = 0;
        let pair = bind_random_even_udp(|port| {
            assert!((10_000..65_000).contains(&port) && port.is_multiple_of(2));
            calls += 1;
            std::future::ready(if calls == 1 {
                Err(io::ErrorKind::AddrInUse.into())
            } else {
                Ok(port)
            })
        })
        .await
        .unwrap();
        assert_eq!(calls, 2);
        assert!(pair.is_multiple_of(2));
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::AddrNotAvailable,
        ] {
            let error = bind_random_even_udp(|_| std::future::ready(Err::<(), _>(kind.into())))
                .await
                .unwrap_err();
            assert_eq!(error.attempt, 1);
            assert_eq!(error.source.kind(), kind);
        }
        const WSAEACCES: i32 = 10013;
        let error = bind_random_even_udp(|_| {
            std::future::ready(Err::<(), _>(io::Error::from_raw_os_error(WSAEACCES)))
        })
        .await
        .unwrap_err();
        assert_eq!(error.source.raw_os_error(), Some(WSAEACCES));
        assert_eq!(error.attempt, if cfg!(windows) { 48 } else { 1 });
        let error = bind_random_even_udp(|_| {
            std::future::ready(Err::<(), _>(io::ErrorKind::AddrInUse.into()))
        })
        .await
        .unwrap_err();
        assert_eq!(error.attempt, 48);
        assert_eq!(error.source.kind(), io::ErrorKind::AddrInUse);
    }

    #[tokio::test]
    async fn mux_releases_spare_socket_filters_sender_and_rotates_receive_cursor() {
        use tokio::time::{Duration, timeout};

        let mut tracks = UdpTracks::default();
        let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let other = UdpSocket::bind((ip, 0)).await.unwrap();
        let mut senders = Vec::new();
        for index in 0..2 {
            let remote = UdpSocket::bind((ip, 0)).await.unwrap();
            let remote_rtp = remote.local_addr().unwrap();
            let (local_rtp, spare) = tracks.bind(index, ip).await.unwrap();
            tracks
                .connect(
                    index,
                    &RtspNegotiatedTransport::UdpUnicast {
                        local_rtp,
                        local_rtcp: local_rtp,
                        remote_rtp,
                        remote_rtcp: remote_rtp,
                    },
                )
                .await
                .unwrap();
            let _reused = UdpSocket::bind(spare)
                .await
                .expect("second socket released");
            tracks.tune_receiver(index, 2);
            assert!(
                tracks
                    .rtp_receive_buffer(index)
                    .is_some_and(|size| size > 0)
            );
            other.send_to(b"other", local_rtp).await.unwrap();
            for _ in 0..2 {
                remote
                    .send_to(&vec![index as u8; 4096], local_rtp)
                    .await
                    .unwrap();
            }
            senders.push(remote);
        }
        assert_eq!(tracks.connected().count(), 2);
        timeout(Duration::from_secs(2), async {
            for (_, _, _, socket) in tracks.connected() {
                socket.readable().await.unwrap();
            }
            let mut bytes = vec![0; usize::from(u16::MAX)];
            for expected in [0usize, 1, 0, 1] {
                let (track, _, len) = if expected == 0 {
                    tracks.receive(&mut bytes).await.unwrap()
                } else {
                    tracks.try_receive(&mut bytes).unwrap().unwrap()
                };
                assert_eq!((track, len), (expected, 4096));
                assert!(bytes[..len].iter().all(|&value| value == expected as u8));
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn playback_control_freezes_same_track_rtp_without_crossing_a_mux_fifo() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let mut tracks = UdpTracks::default();
        let peer = std::net::UdpSocket::bind((ip, 0)).unwrap();
        let control = std::net::UdpSocket::bind((ip, 0)).unwrap();
        let mut targets = Vec::new();
        for track in 0..2 {
            let (local_rtp, local_rtcp) = tracks.bind(track, ip).await.unwrap();
            let mux = track == 1;
            let transport = RtspNegotiatedTransport::UdpUnicast {
                local_rtp,
                local_rtcp: if mux { local_rtp } else { local_rtcp },
                remote_rtp: peer.local_addr().unwrap(),
                remote_rtcp: if mux {
                    peer.local_addr().unwrap()
                } else {
                    control.local_addr().unwrap()
                },
            };
            tracks.connect(track, &transport).await.unwrap();
            targets.push(local_rtp);
        }
        // Observe a separate control datagram before Tokio has reported the
        // corresponding RTP socket. The other track must stay untouched.
        peer.send_to(b"one", targets[0]).unwrap();
        peer.send_to(b"bye", targets[1]).unwrap();
        tracks.wait_for_queued_rtp(0);
        tracks.wait_for_queued_rtp(1);
        let mut scratch = [0u8; 32];
        let tail = tracks.playback_tail(PlaybackEdge::Bye { track: 0 }, &mut scratch);
        peer.send_to(b"after", targets[0]).unwrap();
        tracks.wait_for_queued_rtp(0);
        let entries = |queue: PlaybackTail| {
            queue
                .into_iter()
                .map(|result| {
                    let packet = result.unwrap();
                    (packet.track, packet.rtcp, packet.data.into_vec())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(entries(tail), vec![(0, false, b"one".to_vec())]);
        let tail = entries(tracks.playback_tail(PlaybackEdge::Eof, &mut scratch));
        assert_eq!(
            tail,
            vec![(0, false, b"after".to_vec()), (1, false, b"bye".to_vec()),]
        );
    }

    #[tokio::test]
    async fn playback_eof_reports_only_actual_snapshot_overflow_and_keeps_the_prefix() {
        let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let mut tracks = UdpTracks::default();
        let peer = std::net::UdpSocket::bind((ip, 0)).unwrap();
        let mut targets = Vec::new();
        let remote_rtp = peer.local_addr().unwrap();
        for track in 0..2 {
            let (local_rtp, _) = tracks.bind(track, ip).await.unwrap();
            tracks
                .connect(
                    track,
                    &RtspNegotiatedTransport::UdpUnicast {
                        local_rtp,
                        local_rtcp: local_rtp,
                        remote_rtp,
                        remote_rtcp: remote_rtp,
                    },
                )
                .await
                .unwrap();
            targets.push(local_rtp);
        }
        // Reaching either limit exactly succeeds, including a final empty
        // datagram. A further byte or packet must preserve the first packet.
        for (packets, extra, ok) in [(2, b"".as_slice(), true), (1, b"", false), (2, b"x", false)] {
            peer.send_to(b"head", targets[0]).unwrap();
            peer.send_to(extra, targets[1]).unwrap();
            tracks.wait_for_queued_rtp(0);
            tracks.wait_for_queued_rtp(1);
            let mut tail = PlaybackTail::new();
            let result =
                tracks.fill_playback_tail(PlaybackEdge::Eof, &mut [0; 16], &mut tail, packets, 4);
            assert_eq!(result.is_ok(), ok);
            assert_eq!(&*tail.pop_front().unwrap().unwrap().data, b"head");
            assert_eq!(tail.len(), usize::from(ok));
            assert!(
                tracks
                    .playback_tail(PlaybackEdge::Eof, &mut [0; 16])
                    .is_empty()
            );
        }
    }

    #[test]
    fn only_would_block_means_no_more_udp_after_tcp_eof() {
        assert_eq!(
            check_receive(3, true, Err(io::ErrorKind::WouldBlock.into())).unwrap(),
            None
        );
        assert_eq!(check_receive(3, false, Ok(0)).unwrap(), Some(0));
        let error = check_receive(
            3,
            true,
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "PRIVATE")),
        )
        .unwrap_err();
        assert_eq!(
            find_source::<io::Error>(&error).unwrap().kind(),
            io::ErrorKind::ConnectionReset
        );
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "io.connection_reset");
        let output = report.to_string();
        for field in ["rtsp.udp.drain", "track=3", "rtcp=true"] {
            assert!(output.contains(field), "{output}");
        }
        assert!(!output.contains("PRIVATE"));
    }

    #[test]
    fn a_short_datagram_does_not_advance_the_send_cursor() {
        let packet = RtspUdpOutbound {
            track_index: 1,
            is_rtcp: false,
            remote_addr: "127.0.0.1:5020".parse().unwrap(),
            payload: tokio_util::bytes::Bytes::from_static(&[1, 2, 3]),
        };
        check_send(&packet, Ok(3)).unwrap();
        assert!(matches!(
            check_send(&packet, Ok(2)),
            Err(RtspClientError::ShortDatagram {
                track: 1,
                rtcp: false,
                expected: 3,
                written: 2
            })
        ));
    }
}
