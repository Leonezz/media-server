//! TCP/TLS and per-track UDP socket ownership for one RTSP connection.
use std::{
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use client_utils::{
    tap::{TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, RustlsClientStream},
};
use rand::Rng;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpStream, UdpSocket},
    time::timeout,
};

use crate::{
    engine::{RtspClientEngine, RtspNegotiatedTransport},
    errors::{RtspClientError, RtspClientResult},
    url::RtspTargetUrl,
};

pub(super) enum RtspTransportStream {
    Plain(TcpStream),
    Tls(Box<RustlsClientStream<TcpStream>>),
}

impl RtspTransportStream {
    pub(super) async fn dial<T: WireTap>(
        target: &RtspTargetUrl,
        tls_cfg: &ClientTlsConfig,
        connect_timeout: Duration,
        tap: &mut T,
    ) -> RtspClientResult<(Self, SocketAddr, SocketAddr)> {
        let t0 = Instant::now();
        let tcp = timeout(
            connect_timeout,
            TcpStream::connect((target.host.as_str(), target.port)),
        )
        .await
        .map_err(|_| RtspClientError::ConnectTimeout(connect_timeout))??;
        let _ = tcp.set_nodelay(true);
        let local_addr = tcp.local_addr()?;
        let peer_addr = tcp.peer_addr()?;
        let connect_dur = t0.elapsed();

        if T::ENABLED {
            tap.on_event(
                Instant::now(),
                TapEvent::Handshake(TapHandshakeEvent::TcpConnected {
                    local_addr,
                    peer_addr,
                    duration: connect_dur,
                }),
            );
        }

        if target.is_tls {
            let rustls_cfg = tls_cfg.build_rustls_config();
            let tls = timeout(
                connect_timeout,
                RustlsClientStream::connect_with_tap(tcp, &target.host, rustls_cfg, tap),
            )
            .await
            .map_err(|_| RtspClientError::ConnectTimeout(connect_timeout))??;
            Ok((Self::Tls(Box::new(tls)), local_addr, peer_addr))
        } else {
            Ok((Self::Plain(tcp), local_addr, peer_addr))
        }
    }
}

impl AsyncRead for RtspTransportStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RtspTransportStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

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

    pub(super) fn try_receive(&self, buf: &mut [u8]) -> Option<(usize, bool, usize)> {
        self.connected().find_map(|(index, is_rtcp, socket)| {
            socket.try_recv(buf).ok().map(|n| (index, is_rtcp, n))
        })
    }
}

pub(super) async fn flush_all_outbound(
    engine: &mut RtspClientEngine,
    transport: &mut RtspTransportStream,
    udp_sockets: &UdpTracks,
) -> RtspClientResult<()> {
    while let Some(dgram) = engine.pop_outbound_udp() {
        if let Some(entry) = udp_sockets
            .0
            .iter()
            .find(|s| s.track_index == dgram.track_index)
        {
            let sock = if dgram.is_rtcp {
                &entry.rtcp_sock
            } else {
                &entry.rtp_sock
            };
            if entry.connected {
                let _ = sock.send(&dgram.payload).await;
            } else {
                let _ = sock.send_to(&dgram.payload, dgram.remote_addr).await;
            }
        }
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
