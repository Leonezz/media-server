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
    net::{TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use url::Url;
use wire_codec::{TextInspect, WireEncode};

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
            GbDeviceId::try_new(url.username())?
        };
        let password = url.password().map(ToOwned::to_owned);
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
        let raw = msg.to_wire_string();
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
            Self::Udp(sock, _) => {
                let (n, _) = sock.recv_from(scratch).await?;
                let text = std::str::from_utf8(&scratch[..n])
                    .map_err(|_| sip_formats::SipFormatError::InvalidUtf8)?;
                Ok(SipMessage::parse_text(text)?)
            }
            Self::Tcp { stream, buf } => loop {
                if let SipFrameStatus::Frame { len } = extract_sip_frame(buf)? {
                    let frame = buf.split_to(len);
                    let text = std::str::from_utf8(&frame)
                        .map_err(|_| sip_formats::SipFormatError::InvalidUtf8)?;
                    return Ok(SipMessage::parse_text(text)?);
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
        let mut transport = if self.cfg.use_tcp_sip {
            let stream = TcpStream::connect(self.cfg.server_addr).await?;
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
            } else {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            };
            let sock = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
            let local = sock.local_addr()?;
            self.cfg.device.local_host = local.ip().to_string();
            self.cfg.device.local_port = local.port();
            self.cfg.device.transport = "UDP".to_owned();
            SipTransport::Udp(sock, self.cfg.server_addr)
        };

        let ptz_tx = self.cfg.ptz_tx.take();
        let keepalive_interval = self.cfg.device.keepalive_interval;
        let server_addr = self.cfg.server_addr;
        let mut engine = Gb28181DeviceEngine::new(self.cfg.device);
        let reg = engine.build_register(None, None)?;
        transport.send(&reg).await?;

        let mut scratch = vec![0u8; 16 * 1024];
        let mut keepalive_tick = tokio::time::interval(keepalive_interval);
        keepalive_tick.tick().await;
        let mut media_task: Option<(
            String,
            CancellationToken,
            tokio::task::JoinHandle<Gb28181PushReport>,
        )> = None;
        let mut report = Gb28181PushReport::default();
        let mut frames_opt = Some(frames);
        let mut eof_sent = false;
        let mut cached_configs = Vec::<MediaFrame>::new();

        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    if let Some((_, stop, handle)) = media_task.take() {
                        stop.cancel();
                        if let Ok(r) = handle.await {
                            report = r;
                        }
                    }
                    if let Some(bye) = engine.build_bye(&server_addr.ip().to_string(), server_addr.port())? {
                        let _ = transport.send(&bye).await;
                    }
                    break;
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
                            Gb28181DeviceEvent::StartMedia(media) => {
                                if let Some((_, stop, handle)) = media_task.take() {
                                    stop.cancel();
                                    let _ = handle.await;
                                }
                                if let Some(rx) = frames_opt.take() {
                                    let stop = cancel.child_token();
                                    let stop_clone = stop.clone();
                                    let cfgs = cached_configs.clone();
                                    let call_id = media.call_id.clone();
                                    let handle = tokio::spawn(async move {
                                        stream_ps_rtp(media, cfgs, rx, stop_clone).await
                                    });
                                    media_task = Some((call_id, stop, handle));
                                }
                            }
                            Gb28181DeviceEvent::StopMedia { .. } => {
                                if let Some((_, stop, handle)) = media_task.take() {
                                    stop.cancel();
                                    if let Ok(r) = handle.await {
                                        report = r;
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
                    None => {
                        eof_sent = true;
                        break;
                    }
                },
                res = async {
                    match media_task.as_mut() {
                        Some((_, _, handle)) => handle.await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok(r) = res {
                        report = r;
                    }
                    if let Some(bye) = engine.build_bye(&server_addr.ip().to_string(), server_addr.port())? {
                        let _ = transport.send(&bye).await;
                    }
                    eof_sent = true;
                    break;
                }
            }
        }
        let _ = eof_sent;
        Ok(report)
    }
}

async fn stream_ps_rtp(
    media: ActiveDeviceMedia,
    cached_configs: Vec<MediaFrame>,
    mut rx: mpsc::Receiver<MediaFrame>,
    stop: CancellationToken,
) -> Gb28181PushReport {
    let dest: SocketAddr = match media.remote_ip.parse() {
        Ok(ip) => SocketAddr::new(ip, media.remote_port),
        Err(_) => return Gb28181PushReport::default(),
    };
    let mut muxer = MpegPsMuxer::new();
    let mut pktzr =
        match PsRtpPacketizer::try_new(96, media.ssrc_u32, 1, DEFAULT_MAX_RTP_PAYLOAD_LEN) {
            Ok(p) => p,
            Err(_) => return Gb28181PushReport::default(),
        };
    for cfg in &cached_configs {
        let _ = muxer.mux_frame(cfg);
    }

    enum MediaTx {
        Udp(UdpSocket, SocketAddr),
        Tcp(TcpStream),
    }

    let mut tx = match media.transport {
        GbMediaTransport::Udp => {
            let bind_ip = if dest.is_ipv6() {
                IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
            } else {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            };
            let Ok(sock) = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await else {
                return Gb28181PushReport::default();
            };
            MediaTx::Udp(sock, dest)
        }
        GbMediaTransport::TcpPassive | GbMediaTransport::TcpActive => {
            let Ok(stream) = TcpStream::connect(dest).await else {
                return Gb28181PushReport::default();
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
                let Ok(pack) = muxer.mux_frame(&frame) else { continue; };
                if pack.is_empty() {
                    continue;
                }
                let Ok(packets) = pktzr.packetize(&pack, rtp_ts) else { continue; };
                for pkt in packets {
                    match &mut tx {
                        MediaTx::Udp(sock, target) => {
                            if let Ok(raw) = pkt.encode_to_bytes()
                                && sock.send_to(&raw, *target).await.is_ok()
                            {
                                report.packets_sent += 1;
                                report.bytes_sent += raw.len() as u64;
                            }
                        }
                        MediaTx::Tcp(stream) => {
                            if let Ok(framed) = Rfc4571Framer::encode_rtp_packet(&pkt) {
                                if stream.write_all(&framed).await.is_ok() {
                                    report.packets_sent += 1;
                                    report.bytes_sent += framed.len() as u64;
                                } else {
                                    return report;
                                }
                            }
                        }
                    }
                }
                report.frames_sent += 1;
            }
        }
    }
    report
}
