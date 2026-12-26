//! TCP/TLS and per-track UDP socket ownership for one RTSP connection.
use std::{
    io,
    net::{IpAddr, SocketAddr},
    task::Poll,
    time::Instant,
};

use rand::Rng;
use tokio::{
    io::{AsyncWriteExt, ReadBuf},
    net::UdpSocket,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    engine::{RtspClientEngine, RtspNegotiatedTransport, RtspUdpOutbound},
    errors::{RtspClientError, RtspClientResult},
};

struct UdpClientTrackSockets {
    track_index: usize,
    rtp_sock: UdpSocket,
    rtcp_sock: UdpSocket,
    connected: bool,
    multicast: Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)>,
}

impl Drop for UdpClientTrackSockets {
    fn drop(&mut self) {
        if let Some((group, interface)) = self.multicast {
            let _ = self.rtp_sock.leave_multicast_v4(group, interface);
            let _ = self.rtcp_sock.leave_multicast_v4(group, interface);
        }
    }
}

#[derive(Default)]
pub(super) struct UdpTracks(Vec<UdpClientTrackSockets>);

impl UdpTracks {
    pub(super) async fn bind(
        &mut self,
        track_index: usize,
        local_ip: IpAddr,
    ) -> RtspClientResult<(SocketAddr, SocketAddr)> {
        let (rtp_sock, rtcp_sock) = bind_even_odd_udp_pair(local_ip, track_index).await?;
        let local = (rtp_sock.local_addr()?, rtcp_sock.local_addr()?);
        self.0.push(UdpClientTrackSockets {
            track_index,
            rtp_sock,
            rtcp_sock,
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
        self.0.push(UdpClientTrackSockets {
            track_index,
            rtp_sock,
            rtcp_sock,
            connected: true,
            multicast: Some((group, interface)),
        });
        Ok(())
    }

    pub(super) fn remove(&mut self, index: usize) {
        self.0.retain(|entry| entry.track_index != index);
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
            && let Some(entry) = self.0.iter_mut().find(|entry| entry.track_index == index)
        {
            for (socket, remote, rtcp) in [
                (&entry.rtp_sock, *remote_rtp, false),
                (&entry.rtcp_sock, *remote_rtcp, true),
            ] {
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

    fn connected(&self) -> impl Iterator<Item = (usize, bool, &UdpSocket)> {
        self.0.iter().filter(|s| s.connected).flat_map(|s| {
            [
                (s.track_index, false, &s.rtp_sock),
                (s.track_index, true, &s.rtcp_sock),
            ]
        })
    }

    pub(super) async fn receive(&self, buf: &mut [u8]) -> RtspClientResult<(usize, bool, usize)> {
        std::future::poll_fn(|cx| {
            for (index, is_rtcp, socket) in self.connected() {
                let mut rb = ReadBuf::new(buf);
                if let Poll::Ready(res) = socket.poll_recv(cx, &mut rb) {
                    res.ctx(RtspClientError::Datagram, |error| {
                        frame!("rtsp.udp.receive", track = index, rtcp = is_rtcp)
                            .with_reason(error.diagnostic())
                    })?;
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
        let Some(track) = self.0.iter().find(|s| s.track_index == dgram.track_index) else {
            return check_send(dgram, Err(io::ErrorKind::NotConnected.into()));
        };
        let socket = if dgram.is_rtcp {
            &track.rtcp_sock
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

    pub(super) fn try_receive(
        &self,
        buf: &mut [u8],
    ) -> RtspClientResult<Option<(usize, bool, usize)>> {
        for (index, is_rtcp, socket) in self.connected() {
            if let Some(n) = check_receive(index, is_rtcp, socket.try_recv(buf))? {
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
        engine.pop_outbound_udp();
    }
    while engine.has_pending_outbound() {
        let written = transport.write(engine.out_buf()).await?;
        if written == 0 {
            return Err(RtspClientError::UnexpectedEof("tcp_write_zero"));
        }
        engine.on_outbound_written(Instant::now(), written);
    }
    transport.flush().await?;
    Ok(())
}

async fn bind_even_odd_udp_pair(
    local_ip: IpAddr,
    track: usize,
) -> RtspClientResult<(UdpSocket, UdpSocket)> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let even = rand::rng().random_range(10_000u16..65_000u16) & !1;
        let pair = async {
            let rtp = UdpSocket::bind(SocketAddr::new(local_ip, even)).await?;
            let rtcp = UdpSocket::bind(SocketAddr::new(local_ip, even + 1)).await?;
            Ok::<_, io::Error>((rtp, rtcp))
        }
        .await;
        match pair {
            Err(error) if error.kind() == io::ErrorKind::AddrInUse && attempt < 48 => continue,
            result => {
                return result.ctx(RtspClientError::Datagram, |error| {
                    frame!(
                        "rtsp.udp.bind",
                        track,
                        attempt,
                        even,
                        ipv6 = local_ip.is_ipv6()
                    )
                    .with_reason(error.diagnostic())
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yams_diagnostics::{DiagnosticReport, find_source};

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
