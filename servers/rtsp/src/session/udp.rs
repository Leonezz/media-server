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
    engine::RtspUdpDatagram,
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

    pub(super) async fn send(&self, packet: Option<&RtspUdpDatagram>) -> io::Result<usize> {
        let Some(packet) = packet else {
            return std::future::pending().await;
        };
        let (_, pair) = self
            .pairs
            .iter()
            .find(|(i, _)| *i == packet.track_index)
            .ok_or_else(|| io::Error::other("UDP track released"))?;
        let socket = if packet.is_rtcp {
            &pair.rtcp_sock
        } else {
            &pair.rtp_sock
        };
        let deadline = tokio::time::Instant::from_std(packet.deadline);
        if deadline <= tokio::time::Instant::now() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        tokio::time::timeout_at(deadline, socket.send(&packet.payload))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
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
