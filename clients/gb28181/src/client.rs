//! Async tokio driver for [`sip_proto::Gb28181DeviceEngine`] pushing PS-RTP over UDP or RFC 4571 TCP.

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use bytes::{Buf, Bytes, BytesMut};
use client_utils::tap::{NoopTap, TapDir, TapEvent, TapSignalingEvent, WireTap};
use media_core::MediaFrame;
use mpegps_adapter::{
    DEFAULT_MAX_RTP_PAYLOAD_LEN, MpegPsMuxer, PsRtpPacketizer, Rfc4571Framer, ns_to_ps_ticks,
};
use sip_formats::{
    GbDeviceId, GbMediaTransport, GbPtzCommand, SipFrameStatus, SipMessage, SipStartLine,
    extract_sip_frame,
};
use sip_proto::device::INVITE_ACK_TIMEOUT;
use sip_proto::{ActiveDeviceMedia, Gb28181DeviceConfig, Gb28181DeviceEngine, Gb28181DeviceEvent};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};
use wire_codec::{TextInspect, WireEncode};
use yams_diagnostics::FailureCount;

use crate::errors::{Gb28181ClientError, Gb28181ClientResult};

/// Parsed `sip://[device_id[:password]@]host:port[/server_id]?transport=udp|tcp&channel=...&mediaIp=...` URL.
#[derive(Clone, PartialEq, Eq)]
pub struct Gb28181TargetUrl {
    pub server_addr: SocketAddr,
    /// An explicitly trusted media gateway. Defaults to the SIP peer.
    pub media_ip: Option<IpAddr>,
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
            .field("media_ip", &self.media_ip)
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
        let ip = match url
            .host()
            .ok_or(Gb28181ClientError::InvalidTarget("missing host"))?
        {
            Host::Ipv6(ip) => IpAddr::V6(ip),
            Host::Ipv4(ip) => IpAddr::V4(ip),
            // The URL crate treats sip:// as a non-special scheme, so
            // dotted-decimal IPv4 can be reported as an opaque host.
            Host::Domain(host) => host
                .parse()
                .map_err(|_| Gb28181ClientError::InvalidTarget("expected numeric IP host"))?,
        };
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
        let mut media_ip = None;
        for (k, v) in url.query_pairs() {
            match k.as_ref() {
                "channel" => channel_id = GbDeviceId::try_new(v.as_ref())?,
                "domain" => domain = v.into_owned(),
                "transport" => use_tcp_sip = v.eq_ignore_ascii_case("tcp"),
                "mediaIp" => {
                    if media_ip.is_some() {
                        return Err(Gb28181ClientError::InvalidTarget("duplicate mediaIp"));
                    }
                    let gateway = v
                        .parse::<IpAddr>()
                        .map_err(|_| Gb28181ClientError::InvalidTarget("expected numeric mediaIp"))?
                        .to_canonical();
                    if gateway.is_ipv4() != ip.to_canonical().is_ipv4()
                        || !sip_proto::is_unicast_media_ip(gateway)
                    {
                        return Err(Gb28181ClientError::InvalidTarget(
                            "mediaIp must be unicast in the SIP address family",
                        ));
                    }
                    media_ip = Some(gateway);
                }
                _ => {}
            }
        }
        Ok(Self {
            server_addr: SocketAddr::new(ip, port),
            media_ip,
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
                expected_media_ip: target.media_ip.unwrap_or_else(|| target.server_addr.ip()),
                local_addr: SocketAddr::new(local_bind_ip(target.server_addr.ip()), 0),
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

fn local_bind_ip(peer: IpAddr) -> IpAddr {
    match peer {
        IpAddr::V4(ip) if ip.is_loopback() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_loopback() => IpAddr::V6(ip),
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED),
    }
}

enum SipTransport {
    Udp {
        sock: UdpSocket,
        peer: SocketAddr,
        unexpected: FailureCount,
    },
    Tcp {
        stream: TcpStream,
        buf: BytesMut,
    },
}

fn status_code(msg: &SipMessage) -> Option<u16> {
    match msg.start_line {
        SipStartLine::Request { .. } => None,
        SipStartLine::Response { status_code, .. } => Some(status_code),
    }
}

struct PendingSip {
    remaining: Bytes,
    // Computed only when capture is enabled, before partial TCP writes.
    summary: Option<TapSignalingEvent>,
}

// Only the current engine action batch can be queued. Do not accept more
// input or keepalives until it drains. The sole write cursor survives select!
struct SipOutbox<T> {
    frames: VecDeque<PendingSip>,
    tap: T,
    timeout: Duration,
    write_by: tokio::time::Instant,
}

impl<T: WireTap> SipOutbox<T> {
    fn new(timeout: Duration, tap: T) -> Self {
        Self {
            tap,
            frames: VecDeque::new(),
            timeout,
            write_by: tokio::time::Instant::now(),
        }
    }

    fn queue(&mut self, msg: &SipMessage) -> Gb28181ClientResult<()> {
        let frame = Bytes::from(msg.try_to_wire_string()?);
        if self.frames.is_empty() {
            self.reset_stall_deadline()?;
        }
        self.frames.push_back(PendingSip {
            summary: T::ENABLED.then(|| TapSignalingEvent::SipControl {
                direction: TapDir::Tx,
                status_code: status_code(msg),
                bytes: frame.len(),
            }),
            remaining: frame,
        });
        Ok(())
    }

    fn reset_stall_deadline(&mut self) -> Gb28181ClientResult<()> {
        self.write_by = tokio::time::Instant::now()
            .checked_add(self.timeout)
            .ok_or(Gb28181ClientError::InvalidTarget(
                "invalid SIP write timeout",
            ))?;
        Ok(())
    }

    fn commit(&mut self, n: usize) -> Gb28181ClientResult<()> {
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
        }
        let frame = self.frames.front_mut().expect("SIP write in progress");
        frame.remaining.advance(n);
        if frame.remaining.is_empty() {
            if T::ENABLED
                && let Some(summary) = frame.summary.take()
            {
                self.tap
                    .on_event(std::time::Instant::now(), TapEvent::Signaling(summary));
            }
            self.frames.pop_front();
        }
        if !self.frames.is_empty() {
            self.reset_stall_deadline()?;
        }
        Ok(())
    }
}

impl SipTransport {
    async fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Udp { sock, peer, .. } => {
                let sent = sock.send_to(data, *peer).await?;
                if sent != data.len() {
                    return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
                }
                Ok(sent)
            }
            Self::Tcp { stream, .. } => stream.write(data).await,
        }
    }

    async fn advance<T: WireTap>(
        &mut self,
        out: &mut SipOutbox<T>,
        scratch: &mut [u8],
    ) -> Gb28181ClientResult<Option<SipMessage>> {
        let Some(frame) = out.frames.front() else {
            let (msg, bytes) = self.recv(scratch).await?;
            if T::ENABLED {
                out.tap.on_event(
                    std::time::Instant::now(),
                    TapEvent::Signaling(TapSignalingEvent::SipControl {
                        direction: TapDir::Rx,
                        status_code: status_code(&msg),
                        bytes,
                    }),
                );
            }
            return Ok(Some(msg));
        };
        let n = tokio::time::timeout_at(out.write_by, self.write(&frame.remaining))
            .await
            .map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "SIP write stalled")
            })??;
        out.commit(n)?;
        Ok(None)
    }

    async fn finish<T: WireTap>(
        &mut self,
        out: &mut SipOutbox<T>,
        bye: Option<SipMessage>,
    ) -> Gb28181ClientResult<()> {
        if let Some(msg) = bye {
            out.queue(&msg)?;
        }
        while !out.frames.is_empty() {
            self.advance(out, &mut []).await?;
        }
        Ok(())
    }

    async fn recv(&mut self, scratch: &mut [u8]) -> Gb28181ClientResult<(SipMessage, usize)> {
        match self {
            Self::Udp {
                sock,
                peer: expected_peer,
                unexpected,
            } => loop {
                let (n, from) = sock.recv_from(scratch).await?;
                if from != *expected_peer {
                    if let Some(count) = unexpected.record_at(std::time::Instant::now()) {
                        tracing::debug!(
                            %from,
                            expected = %expected_peer,
                            count,
                            "ignoring UDP SIP datagram from unexpected endpoint"
                        );
                    }
                    continue;
                }
                let text = std::str::from_utf8(&scratch[..n])
                    .map_err(|_| sip_formats::SipFormatError::InvalidUtf8)?;
                return Ok((SipMessage::parse_text(text)?, text.len()));
            },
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
                        return Ok((SipMessage::parse_text(text)?, text.len()));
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

struct MediaInput {
    frames: mpsc::Receiver<MediaFrame>,
    video: Option<MediaFrame>,
    audio: Option<MediaFrame>,
    report: Gb28181PushReport,
}

impl MediaInput {
    fn new(frames: mpsc::Receiver<MediaFrame>) -> Self {
        Self {
            frames,
            video: None,
            audio: None,
            report: Gb28181PushReport::default(),
        }
    }

    fn remember(&mut self, frame: &MediaFrame) {
        match frame {
            MediaFrame::VideoConfig { .. } => self.video = Some(frame.clone()),
            MediaFrame::AudioConfig { .. } => self.audio = Some(frame.clone()),
            _ => {}
        }
    }
}

/// The SIP driver polls its own media future. Dropping it closes even a pending
/// accept or write. BYE returns the live input and configuration to the registered device.
enum DeviceMedia {
    Waiting(Box<MediaInput>),
    Running(MediaSession),
}

type MediaWork = std::pin::Pin<Box<dyn Future<Output = Gb28181ClientResult<MediaInput>> + Send>>;

struct MediaSession {
    call_id: String,
    stop: CancellationToken,
    work: MediaWork,
}

impl MediaSession {
    async fn finish(self) -> Gb28181ClientResult<MediaInput> {
        self.stop.cancel();
        self.work.await
    }
}

impl DeviceMedia {
    async fn advance(&mut self) -> Gb28181ClientResult<Option<Gb28181PushReport>> {
        match self {
            Self::Waiting(input) => match input.frames.recv().await {
                Some(frame) => {
                    input.remember(&frame);
                    Ok(None)
                }
                None => Ok(Some(input.report)),
            },
            Self::Running(active) => Ok(Some(active.work.as_mut().await?.report)),
        }
    }
}

/// GB/T 28181 simulated device client: registers over UDP/TCP SIP, answers Catalog/PTZ/INVITE,
/// and pushes PS-RTP (`MP2P`) media from `frames`.
pub struct Gb28181DeviceClient<T: WireTap = NoopTap> {
    cfg: Gb28181ClientConfig,
    tap: T,
}

impl Gb28181DeviceClient {
    pub fn new(cfg: Gb28181ClientConfig) -> Self {
        Self { cfg, tap: NoopTap }
    }

    pub fn with_tap<T: WireTap>(self, tap: T) -> Gb28181DeviceClient<T> {
        Gb28181DeviceClient { cfg: self.cfg, tap }
    }
}

impl<T: WireTap> Gb28181DeviceClient<T> {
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
            self.cfg.device.local_addr = stream.local_addr()?;
            self.cfg.device.transport = "TCP".to_owned();
            SipTransport::Tcp {
                stream,
                buf: BytesMut::new(),
            }
        } else {
            let bind_ip = local_bind_ip(self.cfg.server_addr.ip());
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
            self.cfg.device.local_addr = SocketAddr::new(advertised_ip, local.port());
            self.cfg.device.transport = "UDP".to_owned();
            SipTransport::Udp {
                sock,
                peer: self.cfg.server_addr,
                unexpected: FailureCount::default(),
            }
        };

        let local_media_ip = self.cfg.device.local_addr.ip();
        let ptz_tx = self.cfg.ptz_tx.take();
        let keepalive_interval = self.cfg.device.keepalive_interval;
        let server_addr = self.cfg.server_addr;
        let mut engine = Gb28181DeviceEngine::new(self.cfg.device);
        let reg = engine.build_register(None, None)?;
        let mut outbox = SipOutbox::new(connect_timeout, self.tap);
        outbox.queue(&reg)?;
        let register_deadline = tokio::time::Instant::now() + register_timeout;

        let mut scratch = vec![0u8; 16 * 1024];
        let mut keepalive_tick = tokio::time::interval(keepalive_interval);
        keepalive_tick.tick().await;
        let mut pending_passive_listener: Option<(String, TcpListener)> = None;
        let mut state = DeviceMedia::Waiting(Box::new(MediaInput::new(frames)));
        let mut ack_by = None;

        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let input = match state {
                        DeviceMedia::Waiting(input) => *input,
                        DeviceMedia::Running(active) => active.finish().await?,
                    };
                    let bye = engine.build_bye(tokio::time::Instant::now().into_std(), server_addr);
                    let _ = tokio::time::timeout(connect_timeout, transport.finish(&mut outbox, bye)).await;
                    return Ok(input.report);
                }
                _ = tokio::time::sleep_until(register_deadline), if !engine.is_registered() => {
                    return Err(Gb28181ClientError::RegisterTimeout);
                }
                _ = tokio::time::sleep_until(ack_by.unwrap_or(register_deadline)), if ack_by.is_some() => {
                    engine.expire_unconfirmed_invite(tokio::time::Instant::now().into_std());
                    pending_passive_listener = None;
                    ack_by = None;
                }
                _ = keepalive_tick.tick(), if engine.is_registered() && outbox.frames.is_empty() => {
                    let ka = engine.build_keepalive()?;
                    outbox.queue(&ka)?;
                }
                res = transport.advance(&mut outbox, &mut scratch) => {
                    let Some(msg) = res? else {continue};
                    let events = engine.handle_message(tokio::time::Instant::now().into_std(), msg)?;
                    for ev in events {
                        match ev {
                            Gb28181DeviceEvent::Send(out) => outbox.queue(&out)?,
                            Gb28181DeviceEvent::Registered => {
                                let ka = engine.build_keepalive()?;
                                outbox.queue(&ka)?;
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
                                outbox.queue(&ok_msg)?;
                            }
                            Gb28181DeviceEvent::StartMedia(media) => {
                                if let DeviceMedia::Waiting(input) = state {
                                    let passive_listener = pending_passive_listener.take()
                                        .filter(|(cid, _)| cid == &media.call_id).map(|(_, listener)| listener);
                                    let stop = cancel.child_token();
                                    let call_id = media.call_id.clone();
                                    let work = Box::pin(stream_ps_rtp(
                                        media, passive_listener, connect_timeout, *input, stop.clone(),
                                    ));
                                    state = DeviceMedia::Running(MediaSession { call_id, stop, work });
                                }
                            }
                            Gb28181DeviceEvent::StopMedia { call_id } => {
                                pending_passive_listener = None;
                                if let DeviceMedia::Running(active) = state {
                                    state = if active.call_id == call_id {
                                        DeviceMedia::Waiting(Box::new(active.finish().await?))
                                    } else {
                                        DeviceMedia::Running(active)
                                    };
                                }
                            }
                        }
                    }
                    if engine.awaiting_invite_ack() {
                        // RFC 3261 section 13.3.1.4, 64 * default T1. Repeated
                        // INVITEs reuse the answer without renewing this deadline.
                        ack_by.get_or_insert_with(|| tokio::time::Instant::now() + INVITE_ACK_TIMEOUT);
                    } else {
                        ack_by = None;
                    }
                }
                // Before registration the server cannot invite us. Backpressure
                // the source so an early EOF cannot mask a failed REGISTER.
                res = state.advance(), if engine.is_registered() => {
                    if matches!(res, Ok(None)) { continue; }
                    let bye = engine.build_bye(tokio::time::Instant::now().into_std(), server_addr);
                    let _ = tokio::time::timeout(connect_timeout, transport.finish(&mut outbox, bye)).await;
                    if let Some(report) = res? { return Ok(report); }
                }
            }
        }
    }
}

const MEDIA_ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

async fn stream_ps_rtp(
    media: ActiveDeviceMedia,
    passive_listener: Option<TcpListener>,
    connect_timeout: Duration,
    mut input: MediaInput,
    stop: CancellationToken,
) -> Gb28181ClientResult<MediaInput> {
    tokio::select! {
        biased;
        _ = stop.cancelled() => {}
        result = send_ps_rtp(media, passive_listener, connect_timeout, &mut input) => result?,
    }
    Ok(input)
}

async fn send_ps_rtp(
    media: ActiveDeviceMedia,
    passive_listener: Option<TcpListener>,
    connect_timeout: Duration,
    input: &mut MediaInput,
) -> Gb28181ClientResult<()> {
    let mut muxer = MpegPsMuxer::new();
    let mut pktzr = PsRtpPacketizer::try_new(96, media.ssrc_u32, 1, DEFAULT_MAX_RTP_PAYLOAD_LEN)?;
    for cfg in input.video.iter().chain(input.audio.iter()) {
        muxer.mux_frame(cfg)?;
    }

    enum MediaTx {
        Udp(UdpSocket, SocketAddr),
        Tcp(TcpStream),
    }

    let dest = media.remote_addr;
    let mut tx = match media.transport {
        GbMediaTransport::Udp => {
            let bind_ip = local_bind_ip(dest.ip());
            let sock = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
            MediaTx::Udp(sock, dest)
        }
        GbMediaTransport::TcpActive => {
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
            let expected_peer_ip = dest.ip();
            let listener = passive_listener.ok_or(Gb28181ClientError::InvalidTarget(
                "missing passive TCP listener for TcpActive offer",
            ))?;
            let deadline = tokio::time::Instant::now() + MEDIA_ACCEPT_TIMEOUT;
            let mut rejected = FailureCount::default();
            let stream = loop {
                let (stream, peer) = tokio::time::timeout_at(deadline, listener.accept())
                    .await
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "GB28181 passive TCP media accept timed out",
                        )
                    })??;
                if peer.ip() != expected_peer_ip {
                    if let Some(count) = rejected.record_at(std::time::Instant::now()) {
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

    while let Some(frame) = input.frames.recv().await {
        input.remember(&frame);
        let report = &mut input.report;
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
    Ok(())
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
        let first = "SIP/2.0 200 OK\r\nContent-Length: 4\r\n\r\n\r\n\r\n";
        let second = "SIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n";
        server
            .write_all(format!("\r\n{first}\r\n\r\n{second}").as_bytes())
            .await
            .unwrap();
        server.shutdown().await.unwrap();
        let mut scratch = [0; 1];
        for (raw, body) in [(first, "\r\n\r\n"), (second, "")] {
            let (message, bytes) = transport.recv(&mut scratch).await.unwrap();
            assert_eq!(message.body, body);
            assert_eq!(bytes, raw.len());
        }
    }

    #[test]
    fn sip_outbox_advances_only_the_first_frame_and_rejects_write_zero() {
        let tap = client_utils::tap::MemoryTap::new();
        let mut out = SipOutbox::new(Duration::from_secs(3), tap.clone());
        let msg = SipMessage::response(200, "PRIVATE reason")
            .with_header("Authorization", "Digest username=\"PRIVATE\"");
        out.queue(&msg).unwrap();
        let first = out.frames[0].remaining.clone();
        let deadline = out.write_by;
        out.queue(&msg).unwrap();
        assert_eq!(out.write_by, deadline);
        assert!(
            matches!(out.commit(0), Err(Gb28181ClientError::Io(e)) if e.kind() == std::io::ErrorKind::WriteZero)
        );
        out.commit(1).unwrap();
        assert_eq!(out.frames[0].remaining, first.slice(1..));
        assert!(tap.is_empty());
        out.commit(first.len() - 1).unwrap();
        let events = tap.snapshot();
        assert!(!format!("{events:?}").contains("PRIVATE"));
        assert!(
            matches!(events.as_slice(), [(_, TapEvent::Signaling(TapSignalingEvent::SipControl{
            direction:TapDir::Tx, status_code:Some(200),bytes
        }))] if *bytes == first.len())
        );
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0].remaining, first);
    }

    #[tokio::test(start_paused = true)]
    async fn early_input_eof_cannot_mask_a_register_timeout() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = Gb28181TargetUrl::parse(&format!(
            "sip://34020000001180000001@{}/34020000002000000001",
            peer.local_addr().unwrap()
        ))
        .unwrap();
        let cfg = Gb28181ClientConfig::from_target(&target, String::new());
        let tap = client_utils::tap::MemoryTap::new();
        let client = Gb28181DeviceClient::new(cfg).with_tap(tap.clone());
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let result = client.run(rx, CancellationToken::new()).await;
        assert!(matches!(result, Err(Gb28181ClientError::RegisterTimeout)));
        assert!(matches!(
            tap.snapshot().as_slice(),
            [(
                _,
                TapEvent::Signaling(TapSignalingEvent::SipControl {
                    direction: TapDir::Tx,
                    status_code: None,
                    ..
                })
            )]
        ));
    }

    #[tokio::test]
    async fn sip_tap_counts_only_complete_received_messages_and_withholds_fields() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut transport = SipTransport::Tcp {
            stream,
            buf: BytesMut::new(),
        };
        let tap = client_utils::tap::MemoryTap::new();
        let mut out = SipOutbox::new(Duration::from_secs(2), tap.clone());
        let first = b"SIP/2.0 401 SECRET\r\nWWW-Authenticate: Digest realm=\"SECRET\"\r\nContent-Length: 0\r\n\r\n";
        let next = b"SIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n";
        peer.write_all(&[&first[..], next].concat()).await.unwrap();
        let mut scratch = [0u8; 31];
        for (code, len) in [(401, first.len()), (200, next.len())] {
            let received = transport
                .advance(&mut out, &mut scratch)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status_code(&received), Some(code));
            let events = tap.snapshot();
            assert!(!format!("{events:?}").contains("SECRET"));
            assert!(
                matches!(events.last(), Some((_, TapEvent::Signaling(TapSignalingEvent::SipControl{
                direction: TapDir::Rx,status_code:Some(actual),bytes
            }))) if *actual==code && *bytes==len)
            );
        }
        assert_eq!(tap.len(), 2);
    }

    #[tokio::test]
    async fn media_future_owns_the_receiver_and_releases_it_on_driver_drop() {
        let (tx, rx) = mpsc::channel(1);
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let media = ActiveDeviceMedia {
            call_id: "call".into(),
            remote_addr: SocketAddr::new(addr.ip(), 9),
            transport: GbMediaTransport::TcpPassive,
            ssrc_u32: 1,
            ssrc_str: "0000000001".into(),
        };
        let mut work = Box::pin(stream_ps_rtp(
            media,
            Some(listener),
            Duration::from_secs(1),
            MediaInput::new(rx),
            CancellationToken::new(),
        ));
        // Poll until pending on accept, then simulate an error on the SIP transport.
        tokio::select! {
            biased;
            _ = &mut work => panic!("media accept unexpectedly completed"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(!tx.is_closed());
        drop(work);
        assert!(tx.is_closed());
        let _rebound = TcpListener::bind(addr).await.unwrap();
    }

    #[test]
    fn target_pins_only_the_configured_media_gateway() {
        for (url, expected) in [
            ("sip://192.0.2.1:5060", "192.0.2.1"),
            (
                "sip://192.0.2.1:5060?transport=tcp&mediaIp=192.0.2.2",
                "192.0.2.2",
            ),
            (
                "sip://[2001:db8::1]?mediaIp=2001%3Adb8%3A%3A2",
                "2001:db8::2",
            ),
        ] {
            let target = Gb28181TargetUrl::parse(url).unwrap();
            let cfg = Gb28181ClientConfig::from_target(&target, String::new());
            assert_eq!(
                cfg.device.expected_media_ip,
                expected.parse::<IpAddr>().unwrap()
            );
            assert_eq!(cfg.server_addr, target.server_addr);
        }
        for invalid in [
            "",
            "invalid",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "192.0.2.2&mediaIp=192.0.2.3",
            "::ffff:224.0.0.1",
        ] {
            assert!(
                Gb28181TargetUrl::parse(&format!("sip://192.0.2.1?mediaIp={invalid}")).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn target_url_accepts_numeric_ipv6() {
        let target = Gb28181TargetUrl::parse("sip://[::1]:5070").unwrap();
        assert_eq!(target.server_addr, "[::1]:5070".parse().unwrap());
        let mut cfg = Gb28181ClientConfig::from_target(&target, String::new());
        cfg.device.local_addr = "[::1]:5062".parse().unwrap();
        let request = Gb28181DeviceEngine::new(cfg.device)
            .build_register(None, None)
            .unwrap();
        for name in ["Via", "Contact"] {
            assert!(request.header(name).unwrap().contains("[::1]:5062"));
        }
        assert!(Gb28181TargetUrl::parse("sip://example.net").is_err());
    }

    #[test]
    fn sip_targets_distinguish_bracketed_ipv6_from_unresolvable_names() {
        for (uri, expected) in [
            ("sip://[::1]", "[::1]:5060"),
            (
                "sip://[2001:db8::5]:5070?transport=tcp",
                "[2001:db8::5]:5070",
            ),
            ("sip://127.0.0.1:5090", "127.0.0.1:5090"),
        ] {
            let target = Gb28181TargetUrl::parse(uri).unwrap();
            assert_eq!(target.server_addr, expected.parse().unwrap());
            let config = Gb28181ClientConfig::from_target(&target, String::new());
            assert_eq!(
                config.device.local_addr.is_ipv6(),
                target.server_addr.is_ipv6()
            );
        }
        for uri in ["sip://::1:5060", "sip://[::1", "sip://example.test"] {
            assert!(Gb28181TargetUrl::parse(uri).is_err());
        }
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
