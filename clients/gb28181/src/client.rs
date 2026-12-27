//! Async tokio driver for [`sip_proto::Gb28181DeviceEngine`] pushing PS-RTP over UDP or RFC 4571 TCP.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use bytes::BytesMut;
use media_core::MediaFrame;
use mpegps_adapter::{
    DEFAULT_MAX_RTP_PAYLOAD_LEN, MpegPsMuxer, PsRtpPacketizer, Rfc4571Framer, ns_to_ps_ticks,
};
use sip_formats::{
    GbDeviceId, GbMediaTransport, GbPtzCommand, SipFrameStatus, SipMessage, extract_sip_frame,
};
use sip_proto::{ActiveDeviceMedia, Gb28181DeviceConfig, Gb28181DeviceEngine, Gb28181DeviceEvent};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use url::Url;
use wire_codec::{TextInspect, WireEncode};
use yams_diagnostics::FailureCount;

use crate::errors::{Gb28181ClientError, Gb28181ClientResult};

/// Parsed `sip://[device_id[:password]@]host:port[/server_id]?transport=udp|tcp&channel=...` URL.
#[derive(Clone, PartialEq, Eq)]
pub struct Gb28181TargetUrl {
    pub server_addr: SocketAddr,
    pub server_id: GbDeviceId,
    pub domain: String,
    pub device_id: GbDeviceId,
    pub channel_id: GbDeviceId,
    pub password: Option<String>,
    pub use_tcp_sip: bool,
}

impl std::fmt::Debug for Gb28181TargetUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gb28181TargetUrl")
            .field("server_addr", &self.server_addr)
            .field("server_id", &self.server_id)
            .field("domain", &self.domain)
            .field("device_id", &self.device_id)
            .field("channel_id", &self.channel_id)
            .field("has_password", &self.password.is_some())
            .field("use_tcp_sip", &self.use_tcp_sip)
            .finish()
    }
}

impl Gb28181TargetUrl {
    pub fn parse(raw: &str) -> Gb28181ClientResult<Self> {
        let url =
            Url::parse(raw).map_err(|_| Gb28181ClientError::InvalidTarget("malformed URL"))?;
        if url.scheme() != "sip" {
            return Err(Gb28181ClientError::InvalidTarget("expected sip:// scheme"));
        }
        let host = url
            .host_str()
            .ok_or(Gb28181ClientError::InvalidTarget("missing host"))?;
        let ip: IpAddr = host
            .parse()
            .map_err(|_| Gb28181ClientError::InvalidTarget("expected numeric IP host"))?;
        let port = url.port().unwrap_or(5060);
        let default_server = GbDeviceId::try_new("34020000002000000001")?;
        let default_dev = GbDeviceId::try_new("34020000001180000001")?;
        let default_ch = GbDeviceId::try_new("34020000001320000001")?;

        let device_id = if url.username().is_empty() {
            default_dev
        } else {
            let decoded_user =
                percent_decode_strict(url.username()).map_err(Gb28181ClientError::InvalidTarget)?;
            GbDeviceId::try_new(&decoded_user)?
        };
        let password = match url.password() {
            Some(raw_pass) => {
                Some(percent_decode_strict(raw_pass).map_err(Gb28181ClientError::InvalidTarget)?)
            }
            None => None,
        };
        let path_seg = url.path().trim_matches('/');
        let server_id = if path_seg.is_empty() {
            default_server
        } else {
            GbDeviceId::try_new(path_seg)?
        };
        let mut channel_id = default_ch;
        let mut domain = server_id.as_str()[..10].to_owned();
        let mut use_tcp_sip = false;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "channel" => channel_id = GbDeviceId::try_new(v.as_ref())?,
                "domain" => domain = v.into_owned(),
                "transport" => use_tcp_sip = v.eq_ignore_ascii_case("tcp"),
                _ => {}
            }
        }
        Ok(Self {
            server_addr: SocketAddr::new(ip, port),
            server_id,
            domain,
            device_id,
            channel_id,
            password,
            use_tcp_sip,
        })
    }
}

#[derive(Clone)]
pub struct Gb28181ClientConfig {
    pub server_addr: SocketAddr,
    pub device: Gb28181DeviceConfig,
    pub connect_timeout: Duration,
    pub register_timeout: Duration,
    pub use_tcp_sip: bool,
    pub ptz_tx: Option<mpsc::Sender<GbPtzCommand>>,
}

impl Gb28181ClientConfig {
    pub fn from_target(target: &Gb28181TargetUrl, password: String) -> Self {
        Self {
            server_addr: target.server_addr,
            device: Gb28181DeviceConfig {
                device_id: target.device_id.clone(),
                channel_id: target.channel_id.clone(),
                password,
                server_id: target.server_id.clone(),
                server_domain: target.domain.clone(),
                local_host: "127.0.0.1".to_owned(),
                local_port: 0,
                transport: if target.use_tcp_sip {
                    "TCP".to_owned()
                } else {
                    "UDP".to_owned()
                },
                expires_secs: 3600,
                keepalive_interval: Duration::from_secs(15),
                manufacturer: "YAMS".to_owned(),
                model: "GB28181-Client".to_owned(),
            },
            connect_timeout: Duration::from_secs(5),
            register_timeout: Duration::from_secs(5),
            use_tcp_sip: target.use_tcp_sip,
            ptz_tx: None,
        }
    }
}

enum SipTransport {
    Udp(UdpSocket, SocketAddr),
    Tcp { stream: TcpStream, buf: BytesMut },
}

impl SipTransport {
    async fn send(&mut self, msg: &SipMessage) -> Gb28181ClientResult<()> {
        let raw = msg.try_to_wire_string()?;
        match self {
            Self::Udp(sock, peer) => {
                sock.send_to(raw.as_bytes(), *peer).await?;
            }
            Self::Tcp { stream, .. } => {
                stream.write_all(raw.as_bytes()).await?;
                stream.flush().await?;
            }
        }
        Ok(())
    }

    async fn recv(&mut self, scratch: &mut [u8]) -> Gb28181ClientResult<SipMessage> {
        match self {
            Self::Udp(sock, expected_peer) => {
                let mut unexpected = FailureCount::default();
                loop {
                    let (n, from) = sock.recv_from(scratch).await?;
                    if from.ip() != expected_peer.ip() {
                        if let Some(count) = unexpected.record() {
                            tracing::debug!(
                                %from,
                                expected = %expected_peer.ip(),
                                count,
                                "ignoring UDP SIP datagram from unexpected peer IP"
                            );
                        }
                        continue;
                    }
                    let text = std::str::from_utf8(&scratch[..n])
                        .map_err(|_| sip_formats::SipFormatError::InvalidUtf8)?;
                    return Ok(SipMessage::parse_text(text)?);
                }
            }
            Self::Tcp { stream, buf } => loop {
                match extract_sip_frame(buf)? {
                    SipFrameStatus::NeedMoreData => {}
                    SipFrameStatus::KeepAlive(signal) => {
                        bytes::Buf::advance(buf, signal.as_bytes().len());
                        continue;
                    }
                    SipFrameStatus::Frame { len } => {
                        let frame = buf.split_to(len);
                        let text = std::str::from_utf8(&frame)
                            .map_err(|_| sip_formats::SipFormatError::InvalidUtf8)?;
                        return Ok(SipMessage::parse_text(text)?);
                    }
                }
                let n = stream.read(scratch).await?;
                if n == 0 {
                    return Err(Gb28181ClientError::UnexpectedEof);
                }
                buf.extend_from_slice(&scratch[..n]);
            },
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Gb28181PushReport {
    pub frames_sent: u64,
    pub packets_sent: u64,
    pub bytes_sent: u64,
}

/// GB/T 28181 simulated device client: registers over UDP/TCP SIP, answers Catalog/PTZ/INVITE,
/// and pushes PS-RTP (`MP2P`) media from `frames`.
pub struct Gb28181DeviceClient {
    cfg: Gb28181ClientConfig,
}

impl Gb28181DeviceClient {
    pub fn new(cfg: Gb28181ClientConfig) -> Self {
        Self { cfg }
    }

    pub async fn run(
        mut self,
        frames: mpsc::Receiver<MediaFrame>,
        cancel: CancellationToken,
    ) -> Gb28181ClientResult<Gb28181PushReport> {
        let connect_timeout = self.cfg.connect_timeout;
        let register_timeout = self.cfg.register_timeout;
        let mut transport = if self.cfg.use_tcp_sip {
            let stream =
                tokio::time::timeout(connect_timeout, TcpStream::connect(self.cfg.server_addr))
                    .await
                    .map_err(|_| Gb28181ClientError::RegisterTimeout)??;
            let local = stream.local_addr()?;
            self.cfg.device.local_host = local.ip().to_string();
            self.cfg.device.local_port = local.port();
            self.cfg.device.transport = "TCP".to_owned();
            SipTransport::Tcp {
                stream,
                buf: BytesMut::new(),
            }
        } else {
            let bind_ip = if self.cfg.server_addr.is_ipv6() {
                IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
            } else if self.cfg.server_addr.ip().is_loopback() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            };
            let sock = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
            let local = sock.local_addr()?;
            let advertised_ip = if local.ip().is_unspecified() {
                // Determine outbound interface IP without transmitting any packet.
                let probe = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
                probe.connect(self.cfg.server_addr).await?;
                probe.local_addr()?.ip()
            } else {
                local.ip()
            };
            self.cfg.device.local_host = advertised_ip.to_string();
            self.cfg.device.local_port = local.port();
            self.cfg.device.transport = "UDP".to_owned();
            SipTransport::Udp(sock, self.cfg.server_addr)
        };

        let local_media_ip: IpAddr = self
            .cfg
            .device
            .local_host
            .parse()
            .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let ptz_tx = self.cfg.ptz_tx.take();
        let keepalive_interval = self.cfg.device.keepalive_interval;
        let server_addr = self.cfg.server_addr;
        let mut engine = Gb28181DeviceEngine::new(self.cfg.device);
        let reg = engine.build_register(None, None)?;
        transport.send(&reg).await?;
        let register_deadline = tokio::time::Instant::now() + register_timeout;

        let mut scratch = vec![0u8; 16 * 1024];
        let mut keepalive_tick = tokio::time::interval(keepalive_interval);
        keepalive_tick.tick().await;
        let mut pending_passive_listener: Option<(String, TcpListener)> = None;
        let mut media_task: Option<(
            String,
            CancellationToken,
            tokio::task::JoinHandle<Gb28181ClientResult<Gb28181PushReport>>,
        )> = None;
        let mut report = Gb28181PushReport::default();
        let mut frames_opt = Some(frames);
        let mut cached_configs = Vec::<MediaFrame>::new();

        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    if let Some((_, stop, handle)) = media_task.take() {
                        stop.cancel();
                        if let Ok(Ok(r)) = handle.await {
                            report = r;
                        }
                    }
                    if let Some(bye) = engine.build_bye(&server_addr.ip().to_string(), server_addr.port())? {
                        let _ = transport.send(&bye).await;
                    }
                    break;
                }
                _ = tokio::time::sleep_until(register_deadline), if !engine.is_registered() => {
                    return Err(Gb28181ClientError::RegisterTimeout);
                }
                _ = keepalive_tick.tick(), if engine.is_registered() => {
                    let ka = engine.build_keepalive()?;
                    transport.send(&ka).await?;
                }
                res = transport.recv(&mut scratch) => {
                    let msg = res?;
                    let events = engine.handle_message(msg)?;
                    for ev in events {
                        match ev {
                            Gb28181DeviceEvent::Send(out) => transport.send(&out).await?,
                            Gb28181DeviceEvent::Registered => {
                                let ka = engine.build_keepalive()?;
                                transport.send(&ka).await?;
                            }
                            Gb28181DeviceEvent::PtzReceived(ptz) => {
                                if let Some(ref tx) = ptz_tx {
                                    let _ = tx.try_send(ptz);
                                }
                            }
                            Gb28181DeviceEvent::BindPassiveListener { call_id } => {
                                let listener = TcpListener::bind(SocketAddr::new(local_media_ip, 0)).await?;
                                let port = listener.local_addr()?.port();
                                let ok_msg = engine.complete_passive_invite(&call_id, port)?;
                                pending_passive_listener = Some((call_id, listener));
                                transport.send(&ok_msg).await?;
                            }
                            Gb28181DeviceEvent::StartMedia(media) => {
                                if let Some((_, stop, handle)) = media_task.take() {
                                    stop.cancel();
                                    let _ = handle.await;
                                }
                                let passive_listener = pending_passive_listener
                                    .take()
                                    .filter(|(cid, _)| cid == &media.call_id)
                                    .map(|(_, l)| l);
                                if let Some(rx) = frames_opt.take() {
                                    let stop = cancel.child_token();
                                    let stop_clone = stop.clone();
                                    let cfgs = cached_configs.clone();
                                    let call_id = media.call_id.clone();
                                    let handle = tokio::spawn(async move {
                                        stream_ps_rtp(
                                            media,
                                            passive_listener,
                                            connect_timeout,
                                            cfgs,
                                            rx,
                                            stop_clone,
                                        )
                                        .await
                                    });
                                    media_task = Some((call_id, stop, handle));
                                }
                            }
                            Gb28181DeviceEvent::StopMedia { .. } => {
                                if let Some((_, stop, handle)) = media_task.take() {
                                    stop.cancel();
                                    if let Ok(res) = handle.await {
                                        report = res?;
                                    }
                                }
                                return Ok(report);
                            }
                        }
                    }
                }
                // Cache configs arriving before INVITE establishes media.
                frame = async {
                    match frames_opt.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => match frame {
                    Some(f) if f.is_sequence_header() => cached_configs.push(f),
                    Some(_) => {}
                    None => break,
                },
                res = async {
                    match media_task.as_mut() {
                        Some((_, _, handle)) => handle.await,
                        None => std::future::pending().await,
                    }
                } => {
                    match res {
                        Ok(Ok(r)) => report = r,
                        Ok(Err(err)) => {
                            if let Some(bye) = engine.build_bye(&server_addr.ip().to_string(), server_addr.port())? {
                                let _ = transport.send(&bye).await;
                            }
                            return Err(err);
                        }
                        Err(join_err) => {
                            return Err(Gb28181ClientError::Io(std::io::Error::other(join_err)));
                        }
                    }
                    if let Some(bye) = engine.build_bye(&server_addr.ip().to_string(), server_addr.port())? {
                        let _ = transport.send(&bye).await;
                    }
                    break;
                }
            }
        }
        Ok(report)
    }
}

const MEDIA_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

async fn stream_ps_rtp(
    media: ActiveDeviceMedia,
    passive_listener: Option<TcpListener>,
    connect_timeout: Duration,
    cached_configs: Vec<MediaFrame>,
    mut rx: mpsc::Receiver<MediaFrame>,
    stop: CancellationToken,
) -> Gb28181ClientResult<Gb28181PushReport> {
    let mut muxer = MpegPsMuxer::new();
    let mut pktzr = PsRtpPacketizer::try_new(96, media.ssrc_u32, 1, DEFAULT_MAX_RTP_PAYLOAD_LEN)?;
    for cfg in &cached_configs {
        muxer.mux_frame(cfg)?;
    }

    enum MediaTx {
        Udp(UdpSocket, SocketAddr),
        Tcp(TcpStream),
    }

    let mut tx = match media.transport {
        GbMediaTransport::Udp => {
            let ip: IpAddr = media
                .remote_ip
                .parse()
                .map_err(|_| Gb28181ClientError::InvalidTarget("invalid remote media IP"))?;
            let dest = SocketAddr::new(ip, media.remote_port);
            let bind_ip = if dest.is_ipv6() {
                IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
            } else {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            };
            let sock = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
            MediaTx::Udp(sock, dest)
        }
        GbMediaTransport::TcpActive => {
            let ip: IpAddr = media
                .remote_ip
                .parse()
                .map_err(|_| Gb28181ClientError::InvalidTarget("invalid remote media IP"))?;
            let dest = SocketAddr::new(ip, media.remote_port);
            let stream = tokio::time::timeout(connect_timeout, TcpStream::connect(dest))
                .await
                .map_err(|_| {
                    Gb28181ClientError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "GB28181 TCP media connect timed out",
                    ))
                })??;
            MediaTx::Tcp(stream)
        }
        GbMediaTransport::TcpPassive => {
            let expected_peer_ip: IpAddr = media
                .remote_ip
                .parse()
                .map_err(|_| Gb28181ClientError::InvalidTarget("invalid remote media IP"))?;
            let listener = passive_listener.ok_or(Gb28181ClientError::InvalidTarget(
                "missing passive TCP listener for TcpActive offer",
            ))?;
            let deadline = tokio::time::Instant::now() + MEDIA_ACCEPT_TIMEOUT;
            let mut rejected = FailureCount::default();
            let stream = loop {
                let (stream, peer) = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Ok(Gb28181PushReport::default()),
                    res = tokio::time::timeout_at(deadline, listener.accept()) => {
                        res.map_err(|_| {
                            Gb28181ClientError::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "GB28181 passive TCP media accept timed out",
                            ))
                        })??
                    }
                };
                if peer.ip() != expected_peer_ip {
                    if let Some(count) = rejected.record() {
                        tracing::warn!(
                            call_id = %media.call_id,
                            %peer,
                            expected = %expected_peer_ip,
                            count,
                            "rejected GB28181 passive TCP media connection from unexpected peer IP"
                        );
                    }
                    drop(stream);
                    continue;
                }
                break stream;
            };
            MediaTx::Tcp(stream)
        }
    };

    let mut report = Gb28181PushReport::default();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            maybe = rx.recv() => {
                let Some(frame) = maybe else { break; };
                let rtp_ts = ns_to_ps_ticks(frame.get_presentation_timestamp_ns(), 0).get() as u32;
                let pack = muxer.mux_frame(&frame)?;
                if pack.is_empty() {
                    continue;
                }
                let packets = pktzr.packetize(&pack, rtp_ts)?;
                for pkt in packets {
                    match &mut tx {
                        MediaTx::Udp(sock, target) => {
                            let raw = pkt.encode_to_bytes()?;
                            sock.send_to(&raw, *target).await?;
                            report.packets_sent += 1;
                            report.bytes_sent += raw.len() as u64;
                        }
                        MediaTx::Tcp(stream) => {
                            let framed = Rfc4571Framer::encode_rtp_packet(&pkt)?;
                            stream.write_all(&framed).await?;
                            report.packets_sent += 1;
                            report.bytes_sent += framed.len() as u64;
                        }
                    }
                }
                report.frames_sent += 1;
            }
        }
    }
    Ok(report)
}

fn percent_decode_strict(input: &str) -> Result<String, &'static str> {
    if !input.as_bytes().contains(&b'%') {
        return Ok(input.to_owned());
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err("invalid percent-encoding in URL credentials");
            }
            let hi =
                hex_digit(bytes[idx + 1]).ok_or("invalid percent-encoding in URL credentials")?;
            let lo =
                hex_digit(bytes[idx + 2]).ok_or("invalid percent-encoding in URL credentials")?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in URL credentials")
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_sip_skips_leading_crlf_without_consuming_message_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let mut transport = SipTransport::Tcp {
            stream,
            buf: BytesMut::new(),
        };
        server.write_all(b"\r\nSIP/2.0 200 OK\r\nContent-Length: 4\r\n\r\n\r\n\r\n\r\n\r\nSIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        server.shutdown().await.unwrap();
        let mut scratch = [0; 1];
        assert_eq!(transport.recv(&mut scratch).await.unwrap().body, "\r\n\r\n");
        assert!(transport.recv(&mut scratch).await.unwrap().body.is_empty());
    }

    #[test]
    fn target_url_percent_decodes_credentials_and_rejects_malformed_escapes() {
        let parsed = Gb28181TargetUrl::parse(
            "sip://34020000001180000001:p%40ss%3A%20word@127.0.0.1:5060/34020000002000000001",
        )
        .unwrap();
        assert_eq!(parsed.device_id.as_str(), "34020000001180000001");
        assert_eq!(parsed.password.as_deref(), Some("p@ss: word"));

        let enc_user = Gb28181TargetUrl::parse(
            "sip://%334020000001180000001:ok@127.0.0.1:5060/34020000002000000001",
        )
        .unwrap();
        assert_eq!(enc_user.device_id.as_str(), "34020000001180000001");

        for bad in [
            "sip://34020000001180000001:bad%ZZ@127.0.0.1:5060/34020000002000000001",
            "sip://34020000001180000001:bad%2@127.0.0.1:5060/34020000002000000001",
            "sip://34020000001180000001:bad%FF@127.0.0.1:5060/34020000002000000001",
        ] {
            assert!(Gb28181TargetUrl::parse(bad).is_err(), "{bad}");
        }
    }
}
