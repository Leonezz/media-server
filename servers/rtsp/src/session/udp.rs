//! Bound RTP/RTCP sockets for UDP tracks. Track indices also count interleaved
//! tracks, so use the index the engine actually committed for each pair.
use std::{
    io,
    net::{IpAddr, SocketAddr},
    task::Poll,
};

use tokio::{io::ReadBuf, net::UdpSocket};
use utils::random::random_u16;

use crate::{
    engine::RtspServerEngine,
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
pub(super) struct UdpTracks(Vec<(usize, UdpPair)>);

impl UdpTracks {
    pub(super) fn add(&mut self, index: usize, pair: UdpPair) {
        self.0.push((index, pair));
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) async fn flush(&self, engine: &mut RtspServerEngine) {
        while let Some(dgram) = engine.pop_outbound_udp() {
            if let Some((_, pair)) = self.0.iter().find(|(index, _)| *index == dgram.track_index) {
                let socket = if dgram.is_rtcp {
                    &pair.rtcp_sock
                } else {
                    &pair.rtp_sock
                };
                let _ = socket.send(&dgram.payload).await;
            }
        }
    }

    pub(super) async fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, bool, usize)> {
        std::future::poll_fn(|cx| {
            for (index, pair) in &self.0 {
                for (is_rtcp, socket) in [(false, &pair.rtp_sock), (true, &pair.rtcp_sock)] {
                    let mut rb = ReadBuf::new(buf);
                    if let Poll::Ready(res) = socket.poll_recv(cx, &mut rb) {
                        res?;
                        return Poll::Ready(Ok((*index, is_rtcp, rb.filled().len())));
                    }
                }
            }
            Poll::Pending
        })
        .await
    }
}
