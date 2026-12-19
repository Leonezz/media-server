//! Bound RTP/RTCP sockets for UDP tracks. Track indices also count interleaved
//! tracks, so use the index the engine actually committed for each pair.
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicUsize, Ordering},
    task::Poll,
};

use tokio::{io::ReadBuf, net::UdpSocket};
use utils::random::random_u16;

use crate::{
    engine::{RtspUdpDatagram, RtspUdpSendOutcome},
    errors::{RtspServerError, RtspServerResult},
};

pub(super) struct UdpPair {
    rtp_sock: UdpSocket,
    rtcp_sock: UdpSocket,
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

        for _ in 0..32 {
            let candidate_even = (random_u16() & !1).clamp(10_000, 65_000);
            let Ok(rtp_sock) = UdpSocket::bind(SocketAddr::new(bind_ip, candidate_even)).await
            else {
                continue;
            };
            let Ok(rtcp_sock) = UdpSocket::bind(SocketAddr::new(bind_ip, candidate_even + 1)).await
            else {
                continue;
            };
            rtp_sock
                .connect(SocketAddr::new(peer_ip, peer_rtp_port))
                .await?;
            rtcp_sock
                .connect(SocketAddr::new(peer_ip, peer_rtcp_port))
                .await?;

            return Ok(Self {
                rtp_sock,
                rtcp_sock,
                rtp_port: candidate_even,
            });
        }

        Err(RtspServerError::IoError(io::Error::other(
            "failed to bind consecutive even/odd UDP RTP/RTCP port pair",
        )))
    }

    pub(super) fn ports(&self) -> (u16, u16) {
        (self.rtp_port, self.rtp_port + 1)
    }
}

#[derive(Default)]
pub(super) struct UdpTracks {
    pairs: Vec<(usize, UdpPair)>,
    next: AtomicUsize,
}

impl UdpTracks {
    pub(super) fn add(&mut self, index: usize, pair: UdpPair) {
        self.pairs.push((index, pair));
    }

    pub(super) fn clear(&mut self) {
        self.pairs.clear();
    }

    pub(super) async fn send(&self, packet: Option<&RtspUdpDatagram>) -> RtspUdpSendOutcome {
        let Some(packet) = packet else {
            return std::future::pending().await;
        };
        let Some((_, pair)) = self.pairs.iter().find(|(i, _)| *i == packet.track_index) else {
            return RtspUdpSendOutcome::Io(io::Error::other("UDP track released"));
        };
        let socket = if packet.is_rtcp {
            &pair.rtcp_sock
        } else {
            &pair.rtp_sock
        };
        send_with_deadline(packet.deadline, socket.send(&packet.payload)).await
    }

    pub(super) fn try_send(&self, packet: &RtspUdpDatagram) -> Option<RtspUdpSendOutcome> {
        let Some((_, pair)) = self.pairs.iter().find(|(i, _)| *i == packet.track_index) else {
            return Some(RtspUdpSendOutcome::Io(io::Error::other(
                "UDP track released",
            )));
        };
        let socket = if packet.is_rtcp {
            &pair.rtcp_sock
        } else {
            &pair.rtp_sock
        };
        if tokio::time::Instant::from_std(packet.deadline) <= tokio::time::Instant::now() {
            return Some(RtspUdpSendOutcome::QueueExpired);
        }
        match socket.try_send(&packet.payload) {
            Ok(n) => Some(RtspUdpSendOutcome::Sent(n)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => None,
            Err(err) => Some(RtspUdpSendOutcome::Io(err)),
        }
    }

    pub(super) async fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, bool, usize)> {
        std::future::poll_fn(|cx| {
            let count = 2 * self.pairs.len();
            let first = self.next.load(Ordering::Relaxed);
            for offset in 0..count {
                let slot = (first + offset) % count;
                let (index, pair) = &self.pairs[slot / 2];
                let rtcp = slot % 2 == 1;
                let socket = if rtcp {
                    &pair.rtcp_sock
                } else {
                    &pair.rtp_sock
                };
                let mut rb = ReadBuf::new(buf);
                if let Poll::Ready(result) = socket.poll_recv(cx, &mut rb) {
                    result?;
                    self.next.store(slot + 1, Ordering::Relaxed);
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
