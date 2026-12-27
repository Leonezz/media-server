//! SRT v1.5 pull and push client with `WireTap` redaction and MPEG-TS lineage.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    ops::ControlFlow,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::{Bytes, BytesMut};
use client_utils::{
    errors::ClientUtilsError,
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions, settle_delivery,
    },
    tap::{NoopTap, TapDir, TapEvent, TapHandshakeEvent, TapSequencer, TapTransportKind, WireTap},
};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsMuxPlan, MpegTsMuxer, MpegTsStreamInfo};
use mpegts_client::DatagramTsDelivery;
use srt_formats::{
    HandshakeType, HsExtension, KM_SALT_LEN, KmPayload, RedactedSalt, RedactedWrappedKeys,
    SeqNumber, SrtControlCif, SrtPacket,
};
use srt_proto::{
    SRT_MAX_LIVE_PAYLOAD, SrtAction, SrtDelivery, SrtEstablishedInfo, SrtMode, SrtProtoError,
    SrtSessionConfig, SrtSessionEngine, SrtState, SrtTargetUrl, SynCookieGenerator,
    csprng_initial_seq, csprng_socket_id,
};
use tokio::{net::UdpSocket, sync::mpsc};
use wire_codec::{ByteWriter, WireDecode, WireEncode};
use yams_diagnostics::{Diagnostic, DiagnosticReport, FailureCount};

use crate::errors::{SrtClientError, SrtClientResult};

#[derive(Clone)]
pub struct SrtClientConfig {
    pub session: SessionOptions,
    pub demux: MpegTsDemuxConfig,
    /// Checked MPEG-TS output layout for push sessions.
    pub mux: MpegTsMuxPlan,
    pub connect_timeout: Duration,
    pub read_idle_timeout: Duration,
}

impl Default for SrtClientConfig {
    fn default() -> Self {
        Self {
            session: SessionOptions::default(),
            demux: MpegTsDemuxConfig::default(),
            mux: MpegTsMuxPlan::default(),
            connect_timeout: Duration::from_secs(10),
            read_idle_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SrtPullReport {
    pub local_addr: SocketAddr,
    pub peer_addr: SocketAddr,
    pub encrypted: bool,
    pub latency_ms: u16,
    pub stream_info: Option<MpegTsStreamInfo>,
    pub packets_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
    pub cc_discontinuities: u64,
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_recoverable_packet_error(err: &SrtProtoError) -> bool {
    matches!(
        err,
        SrtProtoError::Unsecure
            | SrtProtoError::BadSecret
            | SrtProtoError::Crypto(_)
            | SrtProtoError::Format(_)
            | SrtProtoError::Wire(_)
            | SrtProtoError::InvalidHandshake(_)
            | SrtProtoError::BufferFull { .. }
            | SrtProtoError::PayloadTooLarge { .. }
    )
}

async fn resolve_target(host: &str, port: u16) -> SrtClientResult<SocketAddr> {
    client_utils::resolve::datagram_peer(host, port)
        .await?
        .ok_or(SrtClientError::InvalidTarget(
            "hostname resolved to no addresses",
        ))
}

// Preserve the actual datagram for data and ordinary control packets. Only
// handshake and key material need a sanitized rendering before capture.
fn scrub_packet_for_tap(
    pkt: &SrtPacket,
    wire: Bytes,
    wants_keylog: bool,
) -> SrtClientResult<Bytes> {
    let SrtPacket::Control(ctrl) = pkt else {
        return Ok(wire);
    };
    if !matches!(ctrl.cif, SrtControlCif::Handshake(_))
        && (wants_keylog || !matches!(ctrl.cif, SrtControlCif::KmReq(_) | SrtControlCif::KmRsp(_)))
    {
        return Ok(wire);
    }
    let scrub_km = |km: &mut KmPayload| {
        if let KmPayload::Message(msg) = km {
            msg.salt = RedactedSalt([0u8; KM_SALT_LEN]);
            msg.wrapped_keys =
                RedactedWrappedKeys(Bytes::from(vec![0u8; msg.wrapped_keys.0.len()]));
        }
    };
    let mut ctrl_clone = ctrl.clone();
    match &mut ctrl_clone.cif {
        SrtControlCif::Handshake(hs) => {
            for ext in &mut hs.extensions {
                match ext {
                    HsExtension::KmReq(km) | HsExtension::KmRsp(km) if !wants_keylog => {
                        scrub_km(km);
                    }
                    HsExtension::StreamId(id) => {
                        // SRT pads the UTF-8 byte count to a whole word.
                        id.0 = "*".repeat(id.0.len());
                    }
                    _ => {}
                }
            }
        }
        SrtControlCif::KmReq(km) | SrtControlCif::KmRsp(km) if !wants_keylog => scrub_km(km),
        _ => return Ok(wire),
    }
    encode_packet(&SrtPacket::Control(ctrl_clone))
}

fn encode_packet(pkt: &SrtPacket) -> SrtClientResult<Bytes> {
    let mut buf = BytesMut::with_capacity(1400);
    pkt.encode(&mut ByteWriter::new(&mut buf))?;
    Ok(buf.freeze())
}

fn emit_srt_tap<T: WireTap>(
    tap: &mut T,
    seq: &mut TapSequencer,
    now: Instant,
    direction: TapDir,
    pkt: &SrtPacket,
    wire: Bytes,
) {
    let Ok(payload) = scrub_packet_for_tap(pkt, wire, tap.wants_keylog()) else {
        return;
    };
    let (is_control, seq_or_type) = match pkt {
        SrtPacket::Data(d) => (false, d.header.seq_number.get()),
        SrtPacket::Control(c) => (true, u32::from(c.header.control_type.to_wire())),
    };
    tap.on_event(
        now,
        TapEvent::TransportUnit {
            id: seq.next_unit_id(),
            direction,
            kind: TapTransportKind::SrtPacket {
                is_control,
                seq_or_type,
                timestamp_us: pkt.timestamp_us(),
                dst_socket_id: pkt.dst_socket_id(),
            },
            payload,
        },
    );
}

fn receive_packet<T: WireTap>(
    bytes: &[u8],
    tap: &mut T,
    seq: &mut TapSequencer,
    now: Instant,
) -> Option<SrtPacket> {
    let wire = Bytes::copy_from_slice(bytes);
    let captured = T::ENABLED.then(|| wire.clone());
    let pkt = SrtPacket::decode_exact(wire).ok()?;
    if let Some(wire) = captured {
        emit_srt_tap(tap, seq, now, TapDir::Rx, &pkt, wire);
    }
    Some(pkt)
}

async fn send_packet<T: WireTap>(
    socket: &UdpSocket,
    peer: SocketAddr,
    pkt: &SrtPacket,
    tap: &mut T,
    tap_seq: &mut TapSequencer,
) -> SrtClientResult<()> {
    let bytes = encode_packet(pkt)?;
    socket.send_to(&bytes, peer).await?;
    if T::ENABLED {
        emit_srt_tap(tap, tap_seq, Instant::now(), TapDir::Tx, pkt, bytes);
    }
    Ok(())
}

struct EstablishedSession {
    socket: UdpSocket,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    engine: SrtSessionEngine,
    info: SrtEstablishedInfo,
    initial_deliveries: Vec<SrtDelivery>,
}

fn queue_payload(ts: &mut DatagramTsDelivery, item: SrtDelivery) {
    if item.skipped_before != 0 {
        ts.notify_discontinuity();
    }
    ts.push(item.payload);
}

async fn establish_session<T: WireTap>(
    target: &SrtTargetUrl,
    config: &SrtClientConfig,
    tap: &mut T,
    tap_seq: &mut TapSequencer,
) -> SrtClientResult<EstablishedSession> {
    // One deadline covers DNS, bind, all handshake steps and any retries.
    for duration in [
        target.timeout,
        config.connect_timeout,
        config.read_idle_timeout,
    ] {
        media_core::delivery::validate_duration(duration)
            .map_err(|_| ClientUtilsError::InvalidTimeout)?;
    }
    let timeout = target.timeout.min(config.connect_timeout);
    let mut session = tokio::time::timeout(timeout, open_session(target, tap, tap_seq))
        .await
        .map_err(|_| SrtClientError::Proto(SrtProtoError::Timeout))??;
    session.engine.set_idle_timeout(config.read_idle_timeout);
    Ok(session)
}

async fn open_session<T: WireTap>(
    target: &SrtTargetUrl,
    tap: &mut T,
    tap_seq: &mut TapSequencer,
) -> SrtClientResult<EstablishedSession> {
    let resolved = resolve_target(&target.host, target.port).await?;
    let local_socket_id = csprng_socket_id()?;
    let initial_seq = csprng_initial_seq()?;
    let now = Instant::now();

    let (socket, peer_addr, mut engine) = match target.mode {
        SrtMode::Listener => {
            let socket = UdpSocket::bind(resolved).await?;
            let local_addr = socket.local_addr()?;
            let cookies = SynCookieGenerator::random();
            let mut buf = vec![0u8; 2048];
            let (peer_addr, engine, info) = loop {
                let (n, peer) = socket.recv_from(&mut buf).await?;
                let now = Instant::now();
                let Some(pkt) = receive_packet(&buf[..n], tap, tap_seq, now) else {
                    continue;
                };
                let SrtPacket::Control(ctrl) = pkt else {
                    continue;
                };
                let SrtControlCif::Handshake(hs) = ctrl.cif else {
                    continue;
                };
                match hs.handshake_type {
                    HandshakeType::Induction => {
                        let cookie = cookies.generate(peer, unix_secs());
                        let rsp = SrtSessionEngine::build_induction_response(
                            local_addr.ip(),
                            local_socket_id,
                            cookie,
                            hs.srt_socket_id,
                            hs.initial_packet_seq,
                            0,
                        );
                        send_packet(&socket, peer, &rsp, tap, tap_seq).await?;
                    }
                    HandshakeType::Conclusion => {
                        if !cookies.verify(peer, hs.syn_cookie, unix_secs()) {
                            continue;
                        }
                        let mut cfg =
                            SrtSessionConfig::listener(local_socket_id, local_addr.ip(), peer.ip());
                        cfg.passphrase = target.passphrase.clone();
                        cfg.require_encryption = target.passphrase.is_some();
                        cfg.key_len = target.key_len;
                        cfg.latency_ms = target.latency_ms;
                        cfg.tlpktdrop = target.tlpktdrop;
                        cfg.idle_timeout = target.timeout;
                        let mut eng = SrtSessionEngine::new(
                            cfg,
                            SeqNumber::from_masked(hs.initial_packet_seq),
                            now,
                        );
                        match eng.accept_conclusion(&hs, now) {
                            Ok(acts) => {
                                let mut established = None;
                                for act in acts {
                                    match act {
                                        SrtAction::SendPacket(p) => {
                                            send_packet(&socket, peer, &p, tap, tap_seq).await?;
                                        }
                                        SrtAction::Established(inf) => established = Some(inf),
                                        _ => {}
                                    }
                                }
                                let info = established.ok_or(SrtClientError::Closed)?;
                                break (peer, eng, info);
                            }
                            Err(reason) => {
                                let rej = SrtSessionEngine::build_rejection(
                                    local_socket_id,
                                    hs.srt_socket_id,
                                    reason,
                                    local_addr.ip(),
                                    0,
                                );
                                if let Err(err) =
                                    send_packet(&socket, peer, &rej, tap, tap_seq).await
                                {
                                    tracing::debug!(
                                        operation = "srt_client.send_rejection",
                                        code = err.reason_code_fallback(),
                                        "failed to send SRT rejection packet"
                                    );
                                }
                                return Err(SrtClientError::Rejected { reason });
                            }
                        }
                    }
                    _ => {}
                }
            };
            if T::ENABLED {
                tap.on_event(
                    Instant::now(),
                    TapEvent::Handshake(TapHandshakeEvent::SrtEstablished {
                        local_addr,
                        peer_addr,
                        socket_id: local_socket_id,
                        peer_socket_id: info.peer_socket_id,
                        latency_ms: info.negotiated_latency_ms,
                        encrypted: info.encrypted,
                    }),
                );
            }
            return Ok(EstablishedSession {
                socket,
                local_addr,
                peer_addr,
                engine,
                info,
                initial_deliveries: Vec::new(),
            });
        }
        SrtMode::Caller | SrtMode::Rendezvous => {
            let bind_ip = match resolved.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            };
            let socket = UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
            let local_addr = socket.local_addr()?;
            let mut cfg = SrtSessionConfig::caller(local_socket_id, local_addr.ip(), resolved.ip());
            cfg.mode = target.mode;
            cfg.stream_id = target.stream_id.clone();
            cfg.passphrase = target.passphrase.clone();
            cfg.require_encryption = target.passphrase.is_some();
            cfg.key_len = target.key_len;
            cfg.latency_ms = target.latency_ms;
            cfg.tlpktdrop = target.tlpktdrop;
            cfg.idle_timeout = target.timeout;
            let eng = SrtSessionEngine::new(cfg, initial_seq, now);
            (socket, resolved, eng)
        }
    };

    let local_addr = socket.local_addr()?;
    for act in engine.start(now)? {
        if let SrtAction::SendPacket(p) = act {
            send_packet(&socket, peer_addr, &p, tap, tap_seq).await?;
        }
    }

    let mut buf = vec![0u8; 2048];
    let info = loop {
        let step_deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
        tokio::select! {
            r = socket.recv_from(&mut buf) => {
                let (n, from) = r?;
                if from != peer_addr {
                    continue;
                }
                let now = Instant::now();
                let Some(pkt) = receive_packet(&buf[..n], tap, tap_seq, now) else { continue; };
                let mut established = None;
                let mut initial_deliveries = Vec::new();
                for act in engine.on_packet(pkt, now)? {
                    match act {
                        SrtAction::SendPacket(p) => {
                            send_packet(&socket, peer_addr, &p, tap, tap_seq).await?
                        }
                        SrtAction::Established(info) => established = Some(info),
                        SrtAction::Closed(Some(reason)) => {
                            return Err(SrtClientError::Rejected { reason })
                        }
                        SrtAction::Closed(None) => return Err(SrtClientError::Closed),
                        SrtAction::DeliverPayload(b) => initial_deliveries.push(b),
                    }
                }
                if let Some(info) = established {
                    if T::ENABLED {
                        tap.on_event(
                            now,
                            TapEvent::Handshake(TapHandshakeEvent::SrtEstablished {
                                local_addr,
                                peer_addr,
                                socket_id: local_socket_id,
                                peer_socket_id: info.peer_socket_id,
                                latency_ms: info.negotiated_latency_ms,
                                encrypted: info.encrypted,
                            }),
                        );
                    }
                    return Ok(EstablishedSession {
                        socket, local_addr, peer_addr, engine, info, initial_deliveries,
                    });
                }
            }
            _ = tokio::time::sleep_until(step_deadline) => {
                for act in engine.poll(Instant::now())? {
                    if let SrtAction::SendPacket(p) = act {
                        send_packet(&socket, peer_addr, &p, tap, tap_seq).await?;
                    }
                }
            }
        }
    };
    #[allow(unreachable_code)]
    Ok(EstablishedSession {
        socket,
        local_addr,
        peer_addr,
        engine,
        info,
        initial_deliveries: Vec::new(),
    })
}

pub struct SrtClient<T: WireTap = NoopTap> {
    config: SrtClientConfig,
    tap: T,
}

impl Default for SrtClient<NoopTap> {
    fn default() -> Self {
        Self::new(SrtClientConfig::default())
    }
}

impl SrtClient<NoopTap> {
    pub fn new(config: SrtClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
        }
    }
}

impl<T: WireTap> SrtClient<T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> SrtClient<T2> {
        SrtClient {
            config: self.config,
            tap,
        }
    }

    pub async fn pull<S: FrameSink>(
        self,
        url: &str,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> SrtClientResult<SrtPullReport> {
        let target = SrtTargetUrl::parse(url)?;
        self.pull_target(target, sink, control_rx).await
    }

    pub async fn pull_target<S: FrameSink>(
        mut self,
        target: SrtTargetUrl,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> SrtClientResult<SrtPullReport> {
        let session = self.config.session.clone();
        let mut tap_seq = TapSequencer::new();
        let EstablishedSession {
            socket,
            local_addr,
            peer_addr,
            mut engine,
            info,
            initial_deliveries,
        } = session
            .setup(
                &mut control_rx,
                establish_session(&target, &self.config, &mut self.tap, &mut tap_seq),
            )
            .await?;

        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
        let mut ts = DatagramTsDelivery::new(self.config.demux);
        for item in initial_deliveries {
            queue_payload(&mut ts, item);
        }
        let mut buf = vec![0u8; 2048];
        let mut packet_failures = FailureCount::default();
        let read_body = async {
            let ending: SrtClientResult<()> = 'session: loop {
                let accept_udp = ts.pump(&mut delivery, &mut tap_seq, &mut self.tap).await?;
                let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
                let actions = tokio::select! {
                    prog = delivery.progress() => {
                        if prog? == DeliveryProgress::ConsumerClosed {
                            return Ok(());
                        }
                        continue;
                    }
                    r = socket.recv_from(&mut buf), if accept_udp => {
                        let (n, from) = r?;
                        if from != peer_addr {
                            continue;
                        }
                        let now = Instant::now();
                        let Some(pkt) = receive_packet(&buf[..n], &mut self.tap, &mut tap_seq, now) else { continue; };
                        match engine.on_packet(pkt, now) {
                            Ok(acts) => acts,
                            Err(err) if is_recoverable_packet_error(&err) => {
                                if let Some(count) = packet_failures.record_at(now)
                                    && tracing::enabled!(tracing::Level::WARN)
                                {
                                    let report = DiagnosticReport::capture(&err).with_fallback(err.diagnostic_or("srt.invalid_packet"));
                                    tracing::warn!(
                                        operation = "srt_client.on_packet",
                                        count,
                                        code = report.code(),
                                        truncated = report.truncated(),
                                        error = %report,
                                        "dropped invalid SRT pull packet"
                                    );
                                }
                                continue;
                            }
                            Err(err) => break Err(err.into()),
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => match engine.poll(Instant::now()) {
                        Ok(acts) => acts,
                        Err(err) => break Err(err.into()),
                    }
                };
                for action in actions {
                    match action {
                        SrtAction::SendPacket(p) => {
                            send_packet(&socket, peer_addr, &p, &mut self.tap, &mut tap_seq).await?
                        }
                        SrtAction::DeliverPayload(item) => queue_payload(&mut ts, item),
                        SrtAction::Closed(Some(reason)) => {
                            break 'session Err(SrtClientError::Rejected { reason });
                        }
                        SrtAction::Closed(None) if engine.has_receive_gap() => {
                            break 'session Err(SrtClientError::Io(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "SRT shutdown with an unrecovered packet gap",
                            )));
                        }
                        SrtAction::Closed(None) => break 'session Ok(()),
                        SrtAction::Established(_) => {}
                    }
                }
            };
            let prefix = ts
                .finish(&mut delivery, &mut tap_seq, &mut self.tap, ending.is_ok())
                .await;
            ending?;
            prefix?;
            Ok(())
        };

        let upstream = session.until_stopped(&mut control_rx, read_body).await;
        if engine.state() != SrtState::Closed {
            for act in engine.close(Instant::now()) {
                if let SrtAction::SendPacket(p) = act
                    && let Err(err) =
                        send_packet(&socket, peer_addr, &p, &mut self.tap, &mut tap_seq).await
                {
                    tracing::debug!(
                        operation = "srt_client.close_send",
                        code = err.reason_code_fallback(),
                        "failed to send SRT shutdown packet"
                    );
                }
            }
        }
        if matches!(upstream, Ok(None)) {
            delivery.drain_ready()?;
        } else {
            let drained = session
                .until_stopped(&mut control_rx, delivery.drain(false))
                .await;
            match settle_delivery("srt.drain", upstream.map(drop), drained.map(drop)) {
                Err(SrtClientError::ClientUtils(ClientUtilsError::Cancelled))
                    if session.cancellation.is_cancelled() => {}
                result => result?,
            }
        }

        let demux = ts.demux();
        Ok(SrtPullReport {
            local_addr,
            peer_addr,
            encrypted: info.encrypted,
            latency_ms: info.negotiated_latency_ms,
            stream_info: demux.stream_info().cloned(),
            packets_received: demux.packets_received(),
            frames_emitted: demux.frames_emitted(),
            bytes_received: demux.bytes_received(),
            cc_discontinuities: demux.cc_discontinuities(),
        })
    }
}

/// Active SRT push session muxing `MediaFrame`s to MPEG-TS over SRT.
pub struct SrtPushSession<T: WireTap = NoopTap> {
    socket: UdpSocket,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    engine: SrtSessionEngine,
    muxer: MpegTsMuxer,
    ts_buf: BytesMut,
    recv_buf: Vec<u8>,
    tap: T,
    tap_seq: TapSequencer,
    packet_failures: FailureCount,
}

impl SrtPushSession {
    pub async fn connect(target: SrtTargetUrl, config: SrtClientConfig) -> SrtClientResult<Self> {
        Self::connect_with_tap(target, config, NoopTap).await
    }
}

impl<T: WireTap> SrtPushSession<T> {
    pub async fn connect_with_tap(
        target: SrtTargetUrl,
        config: SrtClientConfig,
        mut tap: T,
    ) -> SrtClientResult<Self> {
        let mut tap_seq = TapSequencer::new();
        let EstablishedSession {
            socket,
            local_addr,
            peer_addr,
            engine,
            ..
        } = config
            .session
            .until_cancelled(establish_session(&target, &config, &mut tap, &mut tap_seq))
            .await?;
        let muxer = config.mux.muxer();
        Ok(Self {
            socket,
            local_addr,
            peer_addr,
            engine,
            muxer,
            ts_buf: BytesMut::with_capacity(4096),
            recv_buf: vec![0u8; 2048],
            tap,
            tap_seq,
            packet_failures: FailureCount::default(),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_addr
    }

    pub fn is_encrypted(&self) -> bool {
        self.engine.is_encrypted()
    }

    pub async fn send_frame(&mut self, frame: &MediaFrame) -> SrtClientResult<()> {
        self.drain_incoming().await?;
        self.ts_buf.clear();
        if let Err(err) = self.muxer.push_frame(frame, &mut self.ts_buf) {
            self.ts_buf.clear();
            return Err(err.into());
        }
        if self.ts_buf.is_empty() {
            return Ok(());
        }
        let chunks_needed = self.ts_buf.len().div_ceil(SRT_MAX_LIVE_PAYLOAD);
        if self.engine.send_buffer_free() < chunks_needed {
            let capacity = self.engine.send_buffer_len() + self.engine.send_buffer_free();
            self.ts_buf.clear();
            return Err(SrtClientError::Proto(SrtProtoError::BufferFull {
                capacity,
            }));
        }
        let now = Instant::now();
        while !self.ts_buf.is_empty() {
            let take = self.ts_buf.len().min(SRT_MAX_LIVE_PAYLOAD);
            let chunk = self.ts_buf.split_to(take).freeze();
            let acts = match self.engine.send_payload(chunk, now) {
                Ok(acts) => acts,
                Err(err) => {
                    self.ts_buf.clear();
                    return Err(err.into());
                }
            };
            for act in acts {
                if let SrtAction::SendPacket(p) = act
                    && let Err(err) = send_packet(
                        &self.socket,
                        self.peer_addr,
                        &p,
                        &mut self.tap,
                        &mut self.tap_seq,
                    )
                    .await
                {
                    self.ts_buf.clear();
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Wait until the UDP socket becomes readable or the next engine timer deadline fires.
    /// Cancel-safe for use inside `tokio::select!` alongside an upstream frame receiver.
    pub async fn wait_io(&self) -> SrtClientResult<()> {
        let sleep_to = tokio::time::Instant::from_std(self.engine.next_deadline(Instant::now()));
        tokio::select! {
            r = self.socket.readable() => {
                r?;
            }
            _ = tokio::time::sleep_until(sleep_to) => {}
        }
        Ok(())
    }

    // Normal pumping and final ACK drainage share peer filtering, capture,
    // the receive timestamp and the lifetime of the failure counter.
    async fn receive_control(
        &mut self,
        n: usize,
        from: SocketAddr,
    ) -> SrtClientResult<ControlFlow<()>> {
        if from != self.peer_addr {
            return Ok(ControlFlow::Continue(()));
        }
        let now = Instant::now();
        let Some(pkt) = receive_packet(&self.recv_buf[..n], &mut self.tap, &mut self.tap_seq, now)
        else {
            return Ok(ControlFlow::Continue(()));
        };
        let actions = match self.engine.on_packet(pkt, now) {
            Ok(actions) => actions,
            Err(err) if is_recoverable_packet_error(&err) => {
                if let Some(count) = self.packet_failures.record_at(now)
                    && tracing::enabled!(tracing::Level::WARN)
                {
                    let report = DiagnosticReport::capture(&err)
                        .with_fallback(err.diagnostic_or("srt.invalid_packet"));
                    tracing::warn!(
                        operation = "srt_client.push_on_packet",
                        count,
                        code = report.code(),
                        truncated = report.truncated(),
                        error = %report,
                        "dropped invalid SRT push control packet"
                    );
                }
                return Ok(ControlFlow::Continue(()));
            }
            Err(err) => return Err(SrtClientError::Proto(err)),
        };
        for act in actions {
            match act {
                SrtAction::SendPacket(packet) => {
                    send_packet(
                        &self.socket,
                        self.peer_addr,
                        &packet,
                        &mut self.tap,
                        &mut self.tap_seq,
                    )
                    .await?;
                }
                SrtAction::Closed(_) => return Ok(ControlFlow::Break(())),
                _ => {}
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    pub async fn drain_incoming(&mut self) -> SrtClientResult<()> {
        for _ in 0..64 {
            match self.socket.try_recv_from(&mut self.recv_buf) {
                Ok((n, from)) => {
                    if self.receive_control(n, from).await?.is_break() {
                        return Err(SrtClientError::Closed);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(SrtClientError::Io(e)),
            }
        }
        for act in self.engine.poll(Instant::now())? {
            match act {
                SrtAction::SendPacket(p) => {
                    send_packet(
                        &self.socket,
                        self.peer_addr,
                        &p,
                        &mut self.tap,
                        &mut self.tap_seq,
                    )
                    .await?;
                }
                SrtAction::Closed(_) => return Err(SrtClientError::Closed),
                _ => {}
            }
        }
        Ok(())
    }

    /// Keep servicing ACKs/NAKs until send buffer drains or `max_wait` expires.
    pub async fn pump_until_acked(&mut self, max_wait: Duration) -> SrtClientResult<()> {
        let deadline = tokio::time::Instant::now() + max_wait;
        while self.engine.send_buffer_len() > 0 && tokio::time::Instant::now() < deadline {
            let sleep_to =
                tokio::time::Instant::from_std(self.engine.next_deadline(Instant::now()))
                    .min(deadline);
            tokio::select! {
                r = self.socket.recv_from(&mut self.recv_buf) => {
                    let (n, from) = r?;
                    if self.receive_control(n,from).await?.is_break() {
                        return Ok(());
                    }
                }
                _ = tokio::time::sleep_until(sleep_to) => {
                    for act in self.engine.poll(Instant::now())? {
                        if let SrtAction::SendPacket(p) = act {
                            send_packet(&self.socket, self.peer_addr, &p, &mut self.tap, &mut self.tap_seq).await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn finish(mut self) -> SrtClientResult<()> {
        if let Err(err) = self.pump_until_acked(Duration::from_millis(500)).await
            && tracing::enabled!(tracing::Level::DEBUG)
        {
            let report = DiagnosticReport::capture(&err)
                .with_fallback(err.diagnostic_or("srt_client.finish_drain"));
            tracing::debug!(
                operation = "srt_client.finish_drain",
                code = report.code(),
                error = %report,
                "SRT push drain ended with error"
            );
        }
        for act in self.engine.close(Instant::now()) {
            if let SrtAction::SendPacket(p) = act
                && let Err(err) = send_packet(
                    &self.socket,
                    self.peer_addr,
                    &p,
                    &mut self.tap,
                    &mut self.tap_seq,
                )
                .await
            {
                tracing::debug!(
                    operation = "srt_client.finish_close",
                    code = err.reason_code_fallback(),
                    "failed to send SRT shutdown packet"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use srt_formats::{
        ControlPacketHeader, ControlType, KM_SIGNATURE, KeySpec, KmAuth, KmCipher, KmKeyLen,
        KmMessage, RedactedStreamId, SrtControlPacket,
    };

    #[tokio::test]
    async fn caller_setup_obeys_its_own_deadline_records_packets_and_honors_cancellation() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = SrtTargetUrl::parse(&format!(
            "srt://{}?mode=caller&streamid=#!::r=live/timeout,m=publish&timeout=5000",
            peer.local_addr().unwrap()
        ))
        .unwrap();
        let cfg = SrtClientConfig {
            connect_timeout: Duration::from_millis(60),
            ..Default::default()
        };
        let tap = client_utils::tap::MemoryTap::new();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            SrtPushSession::connect_with_tap(target.clone(), cfg.clone(), tap.clone()),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(SrtClientError::Proto(SrtProtoError::Timeout))
        ));
        assert!(tap.snapshot().iter().any(|(_, event)| matches!(
            event,
            TapEvent::TransportUnit {
                direction: TapDir::Tx,
                kind: TapTransportKind::SrtPacket { .. },
                ..
            }
        )));
        cfg.session.cancellation.cancel();
        let result = SrtPushSession::connect(target, cfg).await;
        assert!(matches!(
            result,
            Err(SrtClientError::ClientUtils(ClientUtilsError::Cancelled))
        ));
    }

    #[test]
    fn scrub_packet_for_tap_redacts_runtime_kmreq_and_kmrsp() {
        let km = KmMessage {
            sign: KM_SIGNATURE,
            key_spec: KeySpec::Odd,
            keki: 0,
            cipher: KmCipher::AesCtr,
            auth: KmAuth::None,
            key_len: KmKeyLen::Aes128,
            salt: RedactedSalt([0xAB; KM_SALT_LEN]),
            wrapped_keys: RedactedWrappedKeys(Bytes::from(vec![0xCD; 24])),
        };
        for (subtype, cif) in [
            (3u16, SrtControlCif::KmReq(KmPayload::Message(km.clone()))),
            (4u16, SrtControlCif::KmRsp(KmPayload::Message(km))),
        ] {
            let pkt = SrtPacket::Control(SrtControlPacket {
                header: ControlPacketHeader {
                    control_type: ControlType::UserDefined,
                    subtype,
                    type_specific_info: 0,
                    timestamp_us: 1,
                    dst_socket_id: 2,
                },
                cif,
            });
            let wire = encode_packet(&pkt).unwrap();
            let encoded = scrub_packet_for_tap(&pkt, wire.clone(), false).unwrap();
            assert_eq!(encoded.len(), wire.len());
            assert!(!encoded.windows(4).any(|w| w == [0xAB; 4]));
            assert!(!encoded.windows(4).any(|w| w == [0xCD; 4]));
        }
    }

    #[test]
    fn scrub_packet_for_tap_always_redacts_stream_id_even_with_keylog() {
        use srt_formats::{HandshakeCif, HandshakeType, encode_hs_peer_ip, hs_ext_flags};
        let secret_stream_id = "#!::r=live/cam,m=publish,u=alice,s=SECRET_BEARER_TOKEN";
        let pkt = SrtPacket::Control(SrtControlPacket {
            header: ControlPacketHeader {
                control_type: ControlType::Handshake,
                subtype: 0,
                type_specific_info: 0,
                timestamp_us: 1,
                dst_socket_id: 2,
            },
            cif: SrtControlCif::Handshake(Box::new(HandshakeCif {
                version: 5,
                encryption_field: 0,
                extension_field: hs_ext_flags::CONFIG | hs_ext_flags::KMREQ,
                initial_packet_seq: 1,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: HandshakeType::Conclusion,
                srt_socket_id: 10,
                syn_cookie: 20,
                peer_ip_raw: encode_hs_peer_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                extensions: vec![
                    HsExtension::KmReq(KmPayload::Message(KmMessage {
                        sign: KM_SIGNATURE,
                        key_spec: KeySpec::Even,
                        keki: 0,
                        cipher: KmCipher::AesCtr,
                        auth: KmAuth::None,
                        key_len: KmKeyLen::Aes128,
                        salt: RedactedSalt([0xAB; KM_SALT_LEN]),
                        wrapped_keys: RedactedWrappedKeys(Bytes::from(vec![0xCD; 24])),
                    })),
                    HsExtension::StreamId(RedactedStreamId(secret_stream_id.to_owned())),
                ],
            })),
        });
        let wire = encode_packet(&pkt).unwrap();
        let encoded = scrub_packet_for_tap(&pkt, wire.clone(), true).unwrap();
        assert_eq!(encoded.len(), wire.len());
        let mut tap = client_utils::tap::MemoryTap::new();
        let mut seq = TapSequencer::new();
        let now = Instant::now();
        emit_srt_tap(&mut tap, &mut seq, now, TapDir::Tx, &pkt, wire.clone());
        receive_packet(&wire, &mut tap, &mut seq, now).unwrap();
        let events = tap.snapshot();
        assert_eq!(events.len(), 2);
        for ((_, event), dir) in events.iter().zip([TapDir::Tx, TapDir::Rx]) {
            let TapEvent::TransportUnit {
                payload, direction, ..
            } = event
            else {
                panic!("expected SRT capture")
            };
            assert_eq!(*direction, dir);
            assert_eq!(payload.len(), wire.len());
            let SrtPacket::Control(control) = SrtPacket::decode_exact(payload.clone()).unwrap()
            else {
                panic!("expected control");
            };
            let SrtControlCif::Handshake(hs) = control.cif else {
                panic!("expected handshake")
            };
            assert_eq!(hs.stream_id().unwrap(), "*".repeat(secret_stream_id.len()));
        }
        assert!(
            !encoded
                .windows(b"SECRET_BEARER_TOKEN".len())
                .any(|w| w == b"SECRET_BEARER_TOKEN")
        );
        assert!(!encoded.windows(b"alice".len()).any(|w| w == b"alice"));
        // Keylog preserves KM material when wants_keylog == true.
        assert!(encoded.windows(4).any(|w| w == [0xAB; 4]));
    }

    async fn nearly_full_push<T: WireTap>(tap: T) -> (SrtPushSession<T>, UdpSocket) {
        let srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = srv.local_addr().unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local_addr = sock.local_addr().unwrap();
        let now = Instant::now();
        let mut cfg = SrtSessionConfig::caller(1, local_addr.ip(), peer_addr.ip());
        cfg.flow_window_pkts = 64;
        let mut engine = SrtSessionEngine::new(cfg, SeqNumber::new(1).unwrap(), now);
        let _ = engine.start(now).unwrap();
        let ind = SrtSessionEngine::build_induction_response(peer_addr.ip(), 2, 0x99, 1, 1, 0);
        let SrtAction::SendPacket(SrtPacket::Control(ctrl)) =
            engine.on_packet(ind, now).unwrap().remove(0)
        else {
            panic!("expected conclusion");
        };
        let SrtControlCif::Handshake(hs) = ctrl.cif else {
            panic!("expected handshake");
        };
        let mut listener = SrtSessionEngine::new(
            SrtSessionConfig::listener(2, peer_addr.ip(), local_addr.ip()),
            SeqNumber::new(1).unwrap(),
            now,
        );
        let rsp = listener
            .accept_conclusion(&hs, now)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        engine.on_packet(rsp, now).unwrap();

        // Fill send buffer to leave only 1 free slot (capacity 64).
        for _ in 0..63 {
            let _ = engine
                .send_payload(Bytes::from_static(&[0x47; 188]), now)
                .unwrap();
        }
        assert_eq!(engine.send_buffer_free(), 1);

        let push = SrtPushSession {
            socket: sock,
            local_addr,
            peer_addr,
            engine,
            muxer: MpegTsMuxPlan::default().muxer(),
            ts_buf: BytesMut::new(),
            recv_buf: vec![0u8; 2048],
            tap,
            packet_failures: FailureCount::default(),
            tap_seq: TapSequencer::new(),
        };

        (push, srv)
    }

    #[tokio::test]
    async fn normal_and_final_drain_trace_acks_once_after_peer_and_frame_checks() {
        use srt_formats::{AckCif, ControlPacketHeader, ControlType, SrtControlPacket};
        let tap = client_utils::tap::MemoryTap::new();
        let (mut push, peer) = nearly_full_push(tap.clone()).await;
        let ack = |next| {
            encode_packet(&SrtPacket::Control(SrtControlPacket {
                header: ControlPacketHeader {
                    control_type: ControlType::Ack,
                    subtype: 0,
                    type_specific_info: 0,
                    timestamp_us: 0,
                    dst_socket_id: 1,
                },
                cif: SrtControlCif::Ack(AckCif::light(SeqNumber::new(next).unwrap())),
            }))
            .unwrap()
        };
        assert!(
            push.receive_control(0, peer.local_addr().unwrap())
                .await
                .unwrap()
                .is_continue()
        );
        let initial = ack(2);
        push.recv_buf[..initial.len()].copy_from_slice(&initial);
        assert!(
            push.receive_control(initial.len(), push.local_addr)
                .await
                .unwrap()
                .is_continue()
        );
        assert!(tap.is_empty());
        peer.send_to(&initial, push.local_addr).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), push.socket.readable())
            .await
            .unwrap()
            .unwrap();
        push.drain_incoming().await.unwrap();
        assert_eq!(push.engine.send_buffer_len(), 62);
        peer.send_to(&ack(64), push.local_addr).await.unwrap();
        push.pump_until_acked(Duration::from_secs(3)).await.unwrap();
        assert_eq!(push.engine.send_buffer_len(), 0);
        let acks: Vec<_> = tap
            .snapshot()
            .into_iter()
            .filter_map(|(_, event)| match event {
                TapEvent::TransportUnit {
                    direction: TapDir::Rx,
                    kind:
                        TapTransportKind::SrtPacket {
                            is_control: true,
                            seq_or_type,
                            ..
                        },
                    payload,
                    ..
                } if seq_or_type == u32::from(ControlType::Ack.to_wire()) => Some(payload),
                _ => None,
            })
            .collect();
        assert_eq!(acks, [initial, ack(64)]);
    }

    #[tokio::test]
    async fn push_send_frame_prechecks_buffer_and_clears_ts_buf_on_error() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_common::{
            FrameType,
            audio::{
                AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout,
                SampleFormat, SampleRate,
            },
        };

        let (mut push, _peer) = nearly_full_push(NoopTap).await;
        push.ts_buf.extend_from_slice(b"stale");
        let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
        let afmt = AudioFormat {
            sample_rate: SampleRate::Hz48000,
            sample_format: SampleFormat::S16,
            channels: ChannelLayout::Stereo,
        };
        push.send_frame(&MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(AudioConfig::AAC(Box::new(asc))),
        })
        .await
        .unwrap();

        let big_audio = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from(vec![0x21u8; 4000]),
        };
        let err = push.send_frame(&big_audio).await.unwrap_err();
        assert!(matches!(
            err,
            SrtClientError::Proto(SrtProtoError::BufferFull { .. })
        ));
        assert_eq!(
            push.engine.send_buffer_free(),
            1,
            "pre-check must reject whole frame without enqueueing partial chunks"
        );
        assert!(
            push.ts_buf.is_empty(),
            "ts_buf must be cleared on BufferFull error"
        );
    }

    #[tokio::test]
    async fn rendezvous_responder_delivers_first_data_payload_with_established() {
        let now = Instant::now();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let rdv_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rdv_addr = rdv_sock.local_addr().unwrap();
        let resp_target = SrtTargetUrl::parse(&format!(
            "srt://{rdv_addr}?mode=rendezvous&latency=0&timeout=2000"
        ))
        .unwrap();

        let pull_task = tokio::spawn(async move {
            let mut tap = NoopTap;
            let mut tap_seq = TapSequencer::new();
            let EstablishedSession {
                initial_deliveries: deliveries,
                ..
            } = establish_session(
                &resp_target,
                &SrtClientConfig::default(),
                &mut tap,
                &mut tap_seq,
            )
            .await
            .unwrap();
            deliveries
        });

        // Receive WaveAHand from responder.
        let mut buf = [0u8; 2048];
        let (n, resp_addr) = rdv_sock.recv_from(&mut buf).await.unwrap();
        let resp_wa = SrtPacket::decode_exact(Bytes::copy_from_slice(&buf[..n])).unwrap();
        let SrtPacket::Control(ref c) = resp_wa else {
            panic!("expected control");
        };
        let SrtControlCif::Handshake(ref hs) = c.cif else {
            panic!("expected hs");
        };
        // Ensure initiator has strictly higher socket ID so pull_task acts as Rendezvous responder.
        let init_id = hs.srt_socket_id.wrapping_add(1).max(1);
        let init_id = if init_id > hs.srt_socket_id {
            init_id
        } else {
            panic!("overflow in random test socket id")
        };
        let mut init_cfg = SrtSessionConfig::caller(init_id, ip, ip);
        init_cfg.mode = SrtMode::Rendezvous;
        init_cfg.latency_ms = 0;
        let mut init = SrtSessionEngine::new(init_cfg, SeqNumber::new(1).unwrap(), now);
        let _ = init.start(now).unwrap();
        let SrtAction::SendPacket(concl_req) = init.on_packet(resp_wa, now).unwrap().remove(0)
        else {
            panic!("expected Conclusion");
        };
        let raw_concl = encode_packet(&concl_req).unwrap();
        rdv_sock.send_to(&raw_concl, resp_addr).await.unwrap();

        // Receive responder's Conclusion response, finish initiator, then send Data directly (no Agreement).
        let (n2, _) = rdv_sock.recv_from(&mut buf).await.unwrap();
        let concl_rsp = SrtPacket::decode_exact(Bytes::copy_from_slice(&buf[..n2])).unwrap();
        let _ = init.on_packet(concl_rsp, now).unwrap();
        assert_eq!(init.state(), SrtState::Connected);
        let data_pkt = init
            .send_payload(Bytes::from_static(b"first-data"), now)
            .unwrap()
            .into_iter()
            .find_map(|a| match a {
                SrtAction::SendPacket(p) => Some(p),
                _ => None,
            })
            .unwrap();
        let raw_data = encode_packet(&data_pkt).unwrap();
        rdv_sock.send_to(&raw_data, resp_addr).await.unwrap();

        let deliveries = tokio::time::timeout(Duration::from_secs(2), pull_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            deliveries,
            [SrtDelivery {
                payload: Bytes::from_static(b"first-data"),
                skipped_before: 0,
            }]
        );
    }
}
