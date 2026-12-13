//! TCP/TLS and per-track UDP socket ownership for one RTSP connection.
use std::{
    io,
    net::{IpAddr, SocketAddr},
    task::Poll,
    time::Instant,
};

use client_utils::dial::TransportStream;
use rand::Rng;
use tokio::{
    io::{AsyncWriteExt, ReadBuf},
    net::UdpSocket,
};

use crate::{
    engine::{RtspClientEngine, RtspNegotiatedTransport, RtspUdpOutbound},
    errors::{RtspClientError, RtspClientResult},
};

struct UdpClientTrackSockets {
    track_index: usize,
    rtp_sock: UdpSocket,
    rtcp_sock: UdpSocket,
    connected: bool,
}

#[derive(Default)]
pub(super) struct UdpTracks(Vec<UdpClientTrackSockets>);

impl UdpTracks {
    pub(super) async fn bind(
        &mut self,
        track_index: usize,
        local_ip: IpAddr,
    ) -> RtspClientResult<(SocketAddr, SocketAddr)> {
        let (rtp_sock, rtcp_sock) = bind_even_odd_udp_pair(local_ip).await?;
        let local = (rtp_sock.local_addr()?, rtcp_sock.local_addr()?);
        self.0.push(UdpClientTrackSockets {
            track_index,
            rtp_sock,
            rtcp_sock,
            connected: false,
        });
        Ok(local)
    }

    pub(super) fn remove(&mut self, index: usize) {
        self.0.retain(|entry| entry.track_index != index);
    }

    pub(super) async fn connect(
        &mut self,
        index: usize,
        transport: &RtspNegotiatedTransport,
    ) -> io::Result<()> {
        if let RtspNegotiatedTransport::UdpUnicast {
            remote_rtp,
            remote_rtcp,
            ..
        } = transport
            && let Some(entry) = self.0.iter_mut().find(|entry| entry.track_index == index)
        {
            entry.rtp_sock.connect(*remote_rtp).await?;
            entry.rtcp_sock.connect(*remote_rtcp).await?;
            entry.connected = true;
        }
        Ok(())
    }

    fn connected(&self) -> impl Iterator<Item = (usize, bool, &UdpSocket)> {
        self.0.iter().filter(|s| s.connected).flat_map(|s| {
            [
                (s.track_index, false, &s.rtp_sock),
                (s.track_index, true, &s.rtcp_sock),
            ]
        })
    }

    pub(super) async fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, bool, usize)> {
        std::future::poll_fn(|cx| {
            for (index, is_rtcp, socket) in self.connected() {
                let mut rb = ReadBuf::new(buf);
                if let Poll::Ready(res) = socket.poll_recv(cx, &mut rb) {
                    res?;
                    return Poll::Ready(Ok((index, is_rtcp, rb.filled().len())));
                }
            }
            Poll::Pending
        })
        .await
    }

    pub(super) async fn send(&self, dgram: Option<&RtspUdpOutbound>) -> io::Result<()> {
        let Some(dgram) = dgram else {
            return std::future::pending().await;
        };
        let Some(track) = self.0.iter().find(|s| s.track_index == dgram.track_index) else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        let socket = if dgram.is_rtcp {
            &track.rtcp_sock
        } else {
            &track.rtp_sock
        };
        if track.connected {
            socket.send(&dgram.payload).await?;
        } else {
            socket.send_to(&dgram.payload, dgram.remote_addr).await?;
        }
        Ok(())
    }
    pub(super) fn try_receive(&self, buf: &mut [u8]) -> Option<(usize, bool, usize)> {
        self.connected().find_map(|(index, is_rtcp, socket)| {
            socket.try_recv(buf).ok().map(|n| (index, is_rtcp, n))
        })
    }
}

pub(super) async fn flush_all_outbound(
    engine: &mut RtspClientEngine,
    transport: &mut tokio::io::WriteHalf<TransportStream>,
    udp_sockets: &UdpTracks,
) -> RtspClientResult<()> {
    while engine.has_pending_udp() {
        udp_sockets.send(engine.pending_udp()).await?;
        engine.pop_outbound_udp();
    }
    while engine.has_pending_outbound() {
        let written = transport.write(engine.out_buf()).await?;
        if written == 0 {
            return Err(RtspClientError::UnexpectedEof("rtsp tcp write returned 0"));
        }
        engine.on_outbound_written(Instant::now(), written);
    }
    transport.flush().await?;
    Ok(())
}

async fn bind_even_odd_udp_pair(local_ip: IpAddr) -> RtspClientResult<(UdpSocket, UdpSocket)> {
    for _ in 0..48 {
        let candidate_even: u16 = (rand::rng().random_range(10_000u16..65_000u16)) & !1;
        let Ok(rtp_sock) = UdpSocket::bind(SocketAddr::new(local_ip, candidate_even)).await else {
            continue;
        };
        let Ok(rtcp_sock) = UdpSocket::bind(SocketAddr::new(local_ip, candidate_even + 1)).await
        else {
            continue;
        };
        return Ok((rtp_sock, rtcp_sock));
    }
    Err(RtspClientError::Io(io::Error::other(
        "failed to bind consecutive even/odd local UDP RTP/RTCP ports",
    )))
}
