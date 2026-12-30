//! RIST (VSF TR-06-1 Simple / TR-06-2 Main GRE) pull and push client with `WireTap` lineage.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use client_utils::{
    errors::ClientUtilsError,
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions, settle_delivery,
    },
    tap::{NoopTap, RtpWireTransport, TapDir, TapEvent, TapSequencer, TapTransportKind, WireTap},
};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsMuxPlan, MpegTsMuxer, MpegTsStreamInfo};
use mpegts_client::DatagramTsDelivery;
use rist_formats::GrePacket;
use rist_proto::{
    MP2T_PAYLOAD_TYPE, RistAction, RistProfile, RistProtoError, RistRole, RistSessionConfig,
    RistSessionEngine, RistTargetUrl, SimpleRtcpRoutes, SimpleSenderReport, rtp_timestamp_90khz,
    valid_initial_simple_media,
};
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        receiver_report::RtcpReceiverReport,
        sdes::RtcpSourceDescriptionPacket,
    },
};
use tokio::{net::UdpSocket, sync::mpsc};
use wire_codec::{ByteWriter, WireDecode, WireEncode};
use yams_diagnostics::{Diagnostic, DiagnosticReport, FailureCount, ResultExt, frame};

use crate::errors::{RistClientError, RistClientResult};

const MAX_TS_CHUNK: usize = 7 * 188;

fn random_u32() -> RistClientResult<u32> {
    let mut buf = [0u8; 4];
    let rng = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&rng, &mut buf)
        .map_err(|_| RistClientError::Proto(RistProtoError::InvalidPacket("CSPRNG failure")))?;
    Ok(u32::from_be_bytes(buf))
}

fn frame_pts_ns(frame: &MediaFrame) -> Option<i128> {
    match frame {
        MediaFrame::Video { frame_info, .. } => Some(i128::from(frame_info.timestamp.pts())),
        MediaFrame::Audio { frame_info, .. } => Some(i128::from(frame_info.timestamp_nano)),
        MediaFrame::VideoConfig { .. }
        | MediaFrame::AudioConfig { .. }
        | MediaFrame::Metadata { .. } => None,
    }
}

#[derive(Clone)]
pub struct RistClientConfig {
    pub session: SessionOptions,
    pub demux: MpegTsDemuxConfig,
    /// Checked MPEG-TS output layout for push sessions.
    pub mux: MpegTsMuxPlan,
    pub connect_timeout: Duration,
    pub read_idle_timeout: Duration,
}

impl Default for RistClientConfig {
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
pub struct RistPullReport {
    pub local_addr: SocketAddr,
    pub profile: RistProfile,
    pub stream_info: Option<MpegTsStreamInfo>,
    pub packets_received: u64,
    pub repaired_packets: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
    pub cc_discontinuities: u64,
}

async fn bind_simple_pair(ip: IpAddr, port: u16) -> RistClientResult<(UdpSocket, UdpSocket)> {
    match utils::net::bind_udp_pair(port, |p| UdpSocket::bind(SocketAddr::new(ip, p))).await {
        Ok(pair) => Ok(pair),
        Err(failure) => Err(failure.source).ctx(RistClientError::Bind, |error| {
            frame!(
                "rist_client.udp.bind",
                profile = "simple",
                rtcp = failure.failed_port != failure.first,
                port = failure.failed_port,
                attempt = failure.attempt,
                ipv6 = ip.is_ipv6()
            )
            .with_reason(error.diagnostic())
        }),
    }
}

#[derive(Clone, Copy)]
enum Transfer {
    Pull,
    Push,
}

async fn resolve_target(
    target: &RistTargetUrl,
    transfer: Transfer,
) -> RistClientResult<(SocketAddr, Option<SocketAddr>)> {
    use utils::net::UdpPairAlignment;

    // VSF TR-06-1:2020 §5.1.1: the receiver's destination pair must be even/odd.
    // A listener URL describes our local socket, a caller URL describes the peer.
    // In caller pull mode the URL addresses a sender offering an adjacent control
    // port. Do not apply receiver alignment to that sender's source ports.
    let control = if target.profile == RistProfile::Main
        || (target.role == RistRole::Listener && target.port == 0)
    {
        None
    } else {
        let alignment = match (transfer, target.role) {
            (Transfer::Pull, RistRole::Listener) | (Transfer::Push, RistRole::Caller) => {
                UdpPairAlignment::Even
            }
            (Transfer::Push, RistRole::Listener) | (Transfer::Pull, RistRole::Caller) => {
                UdpPairAlignment::Any
            }
        };
        let message = match alignment {
            UdpPairAlignment::Even => "Simple receiver needs an even RTP port in 2..=65534",
            UdpPairAlignment::Any => "Simple sender needs an adjacent RTCP port",
        };
        Some(
            alignment
                .second_port(target.port)
                .ok_or(RistClientError::InvalidTarget(message))?,
        )
    };
    let resolved = client_utils::resolve::datagram_peer(&target.host, target.port)
        .await?
        .ok_or(RistClientError::InvalidTarget(
            "hostname resolved to no addresses",
        ))?;
    Ok((
        resolved,
        control.map(|port| {
            let mut address = resolved;
            address.set_port(port);
            address
        }),
    ))
}

fn emit_gre_tap<T: WireTap>(
    tap: &mut T,
    seq: &mut TapSequencer,
    now: Instant,
    direction: TapDir,
    payload: Bytes,
) {
    if !T::ENABLED {
        return;
    }
    let (protocol_type, src_port, dst_port) = match GrePacket::decode_exact(payload.clone()) {
        Ok(gre) => {
            let ports = gre.split_reduced_overhead().map(|(s, d, _)| (s, d));
            (
                gre.protocol_type,
                ports.map(|(s, _)| s),
                ports.map(|(_, d)| d),
            )
        }
        Err(_) => (0, None, None),
    };
    tap.on_event(
        now,
        TapEvent::TransportUnit {
            id: seq.next_unit_id(),
            direction,
            kind: TapTransportKind::RistGre {
                protocol_type,
                src_port,
                dst_port,
            },
            payload,
        },
    );
}

fn emit_rtp_tap<T: WireTap>(
    tap: &mut T,
    seq: &mut TapSequencer,
    now: Instant,
    direction: TapDir,
    local: SocketAddr,
    remote: SocketAddr,
    payload: Bytes,
) {
    if !T::ENABLED {
        return;
    }
    if let Ok(pkt) = RtpTrivialPacket::decode_exact(payload.clone()) {
        tap.on_event(
            now,
            TapEvent::TransportUnit {
                id: seq.next_unit_id(),
                direction,
                kind: TapTransportKind::Rtp {
                    transport: RtpWireTransport::Udp { local, remote },
                    ssrc: pkt.header.ssrc,
                    payload_type: pkt.header.payload_type(),
                    seq: pkt.header.sequence_number,
                    timestamp: pkt.header.timestamp,
                    marker: pkt.header.marker,
                    is_rtx: (pkt.header.ssrc & 1) == 1,
                },
                payload,
            },
        );
    }
}

fn emit_rtcp_tap<T: WireTap>(
    tap: &mut T,
    seq: &mut TapSequencer,
    now: Instant,
    direction: TapDir,
    local: SocketAddr,
    remote: SocketAddr,
    payload: Bytes,
) {
    if !T::ENABLED {
        return;
    }
    tap.on_event(
        now,
        TapEvent::TransportUnit {
            id: seq.next_unit_id(),
            direction,
            kind: TapTransportKind::Rtcp {
                transport: RtpWireTransport::Udp { local, remote },
            },
            payload,
        },
    );
}

fn build_hello_rr(sender_ssrc: u32) -> RistClientResult<Bytes> {
    let mut buf = BytesMut::new();
    let mut w = ByteWriter::new(&mut buf);
    let mut rr = RtcpReceiverReport::default();
    rr.sender_ssrc = sender_ssrc;
    rr.encode(&mut w)?;
    if let Ok(sdes) = RtcpSourceDescriptionPacket::builder()
        .cname(sender_ssrc, "yams-rist-client".to_owned())
        .and_then(|b| b.build())
    {
        sdes.encode(&mut w)?;
    }
    Ok(buf.freeze())
}

fn is_valid_rist_handshake(profile: RistProfile, bytes: Bytes) -> bool {
    match profile {
        RistProfile::Main => {
            let Ok(gre) = GrePacket::decode_exact(bytes) else {
                return false;
            };
            if gre.is_keepalive() {
                return true;
            }
            let Some((_src, _dst, inner)) = gre.split_reduced_overhead() else {
                return false;
            };
            if inner.len() >= 2 && matches!(inner[1], 200..=207) {
                RtcpCompoundPacket::decode_exact_with_mode(inner, RtcpValidationMode::Compound)
                    .is_ok()
            } else {
                RtpTrivialPacket::decode_exact(inner)
                    .is_ok_and(|pkt| pkt.header.payload_type() == MP2T_PAYLOAD_TYPE)
            }
        }
        RistProfile::Simple => {
            RtcpCompoundPacket::decode_exact_with_mode(bytes, RtcpValidationMode::Compound).is_ok()
        }
    }
}

/// Both directions bind the same socket layout. A listener learns the peer
/// only from a valid first packet. A caller knows it before sending hello.
struct RistSockets {
    rtp_or_gre: UdpSocket,
    rtcp: Option<UdpSocket>,
    peer_rtp: Option<SocketAddr>,
    peer_rtcp: Option<SocketAddr>,
}

impl RistSockets {
    async fn bind(target: &RistTargetUrl, transfer: Transfer) -> RistClientResult<Self> {
        let (resolved, control) = resolve_target(target, transfer).await?;
        let peer_rtp = (target.role == RistRole::Caller).then_some(resolved);
        let local = if peer_rtp.is_some() {
            let ip = match resolved.ip() {
                IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            };
            SocketAddr::new(ip, 0)
        } else {
            resolved
        };
        match target.profile {
            RistProfile::Main => Ok(Self {
                rtp_or_gre: bind_main(local).await?,
                rtcp: None,
                peer_rtp,
                peer_rtcp: None,
            }),
            RistProfile::Simple => {
                let peer_rtcp = peer_rtp.and(control);
                let (rtp_or_gre, rtcp) = bind_simple_pair(local.ip(), local.port()).await?;
                Ok(Self {
                    rtp_or_gre,
                    rtcp: Some(rtcp),
                    peer_rtp,
                    peer_rtcp,
                })
            }
        }
    }

    async fn announce_pull<T: WireTap>(
        &self,
        engine: &RistSessionEngine,
        tap: &mut T,
        seq: &mut TapSequencer,
    ) -> RistClientResult<()> {
        let Some(peer) = self.peer_rtp else {
            return Ok(());
        };
        if let (Some(rtcp), Some(control)) = (&self.rtcp, self.peer_rtcp) {
            let rr = build_hello_rr(engine.sender_ssrc())?;
            rtcp.send_to(&rr, control).await?;
            if T::ENABLED {
                emit_rtcp_tap(
                    tap,
                    seq,
                    Instant::now(),
                    TapDir::Tx,
                    rtcp.local_addr()?,
                    control,
                    rr,
                );
            }
        } else {
            let mut buf = BytesMut::with_capacity(4);
            GrePacket::keepalive(Bytes::from_static(rist_formats::DEFAULT_KEEPALIVE_BODY))
                .encode(&mut ByteWriter::new(&mut buf))?;
            let raw = buf.freeze();
            self.rtp_or_gre.send_to(&raw, peer).await?;
            if T::ENABLED {
                emit_gre_tap(tap, seq, Instant::now(), TapDir::Tx, raw);
            }
        }
        Ok(())
    }

    async fn push_peer<T: WireTap>(
        &mut self,
        tap: &mut T,
        seq: &mut TapSequencer,
    ) -> RistClientResult<SocketAddr> {
        if let Some(peer) = self.peer_rtp {
            return Ok(peer);
        }
        let mut buf = [0u8; 2048];
        let (profile, socket) = match &self.rtcp {
            Some(socket) => (RistProfile::Simple, socket),
            None => (RistProfile::Main, &self.rtp_or_gre),
        };
        loop {
            let (n, peer) = socket.recv_from(&mut buf).await?;
            let raw = Bytes::copy_from_slice(&buf[..n]);
            let captured = T::ENABLED.then(|| raw.clone());
            if !is_valid_rist_handshake(profile, raw) {
                continue;
            }
            match profile {
                RistProfile::Main => {
                    if let Some(raw) = captured {
                        emit_gre_tap(tap, seq, Instant::now(), TapDir::Rx, raw);
                    }
                    return Ok(peer);
                }
                RistProfile::Simple => {
                    let Some(media) = rist_proto::simple_receiver_media(peer) else {
                        continue;
                    };
                    if let Some(raw) = captured {
                        emit_rtcp_tap(
                            tap,
                            seq,
                            Instant::now(),
                            TapDir::Rx,
                            socket.local_addr()?,
                            peer,
                            raw,
                        );
                    }
                    self.peer_rtcp = Some(peer);
                    return Ok(media);
                }
            }
        }
    }
}

impl RistClientConfig {
    fn validate_timeouts(&self) -> RistClientResult<()> {
        for duration in [self.connect_timeout, self.read_idle_timeout] {
            media_core::delivery::validate_duration(duration)
                .map_err(|_| ClientUtilsError::InvalidTimeout)?;
        }
        Ok(())
    }
}

pub struct RistClient<T: WireTap = NoopTap> {
    config: RistClientConfig,
    tap: T,
}

impl Default for RistClient<NoopTap> {
    fn default() -> Self {
        Self::new(RistClientConfig::default())
    }
}

impl RistClient<NoopTap> {
    pub fn new(config: RistClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
        }
    }
}

impl<T: WireTap> RistClient<T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> RistClient<T2> {
        RistClient {
            config: self.config,
            tap,
        }
    }

    pub async fn pull<S: FrameSink>(
        self,
        url: &str,
        sink: &mut S,
        control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RistClientResult<RistPullReport> {
        let target = RistTargetUrl::parse(url)?;
        self.pull_target(target, sink, control_rx).await
    }

    pub async fn pull_target<S: FrameSink>(
        mut self,
        target: RistTargetUrl,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> RistClientResult<RistPullReport> {
        let session = self.config.session.clone();
        self.config.validate_timeouts()?;
        let mut tap_seq = TapSequencer::new();
        let (sockets, mut engine) = session
            .setup(&mut control_rx, async {
                tokio::time::timeout(self.config.connect_timeout, async {
                    let sockets = RistSockets::bind(&target, Transfer::Pull).await?;
                    let mut cfg = RistSessionConfig::new(target.profile, 0x7961_6D72);
                    cfg.virt_dst_port = target.virt_dst_port;
                    cfg.buffer_ms = target.buffer_ms;
                    cfg.idle_timeout = self.config.read_idle_timeout;
                    let engine = RistSessionEngine::new(cfg, 0, Instant::now());
                    sockets
                        .announce_pull(&engine, &mut self.tap, &mut tap_seq)
                        .await?;
                    Ok::<_, RistClientError>((sockets, engine))
                })
                .await
                .map_err(|_| RistClientError::Proto(RistProtoError::Timeout))?
            })
            .await?;
        let RistSockets {
            rtp_or_gre,
            rtcp,
            mut peer_rtp,
            mut peer_rtcp,
        } = sockets;
        let local_addr = rtp_or_gre.local_addr()?;
        let rtcp_local = if T::ENABLED {
            rtcp.as_ref().map(UdpSocket::local_addr).transpose()?
        } else {
            None
        };

        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
        let mut ts = DatagramTsDelivery::new(self.config.demux);
        let mut simple_routes = SimpleRtcpRoutes::default();
        let mut buf_rtp = vec![0u8; 2048];
        let mut buf_rtcp = vec![0u8; 2048];
        let mut pkt_failures = FailureCount::default();
        let mut send_failures = FailureCount::default();

        let read_body = async {
            loop {
                let accept_udp = ts.pump(&mut delivery, &mut tap_seq, &mut self.tap).await?;
                let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
                let acts = tokio::select! {
                    prog = delivery.progress() => {
                        if prog? == DeliveryProgress::ConsumerClosed {
                            return Ok(());
                        }
                        Vec::new()
                    }
                    r = rtp_or_gre.recv_from(&mut buf_rtp), if accept_udp => {
                        let (n, from) = r?;
                        if let Some(expected) = peer_rtp
                            && from != expected
                        {
                            continue;
                        }
                        let now = Instant::now();
                        let raw = Bytes::copy_from_slice(&buf_rtp[..n]);
                        if peer_rtp.is_none() {
                            let valid_start = match target.profile {
                                RistProfile::Main => is_valid_rist_handshake(target.profile, raw.clone()),
                                RistProfile::Simple => valid_initial_simple_media(&raw),
                            };
                            if !valid_start {
                                continue;
                            }
                        }
                        let previous_ssrc = engine.media_ssrc();
                        let res = match target.profile {
                            RistProfile::Main => {
                                if T::ENABLED { emit_gre_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, raw.clone()); }
                                engine.on_gre_datagram(raw, now)
                            }
                            RistProfile::Simple => {
                                if T::ENABLED { emit_rtp_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, local_addr, from, raw.clone()); }
                                engine.on_rtp_datagram(raw, now)
                            }
                        };
                        match res {
                            Ok(a) => {
                                peer_rtp.get_or_insert(from);
                                if target.role == RistRole::Listener
                                    && target.profile == RistProfile::Simple
                                    && engine.media_ssrc() != previous_ssrc
                                    && let Some(ssrc) = engine.media_ssrc()
                                {
                                    peer_rtcp = simple_routes.on_media(from, ssrc, now);
                                }
                                a
                            }
                            Err(err) => {
                                if let Some(count) = pkt_failures.record()
                                    && tracing::enabled!(tracing::Level::DEBUG)
                                {
                                    let report = DiagnosticReport::capture(&err);
                                    tracing::debug!(
                                        operation = "rist_client.rx_packet",
                                        count,
                                        code = report.code(),
                                        error = %report,
                                        "dropped invalid RIST pull packet"
                                    );
                                }
                                Vec::new()
                            }
                        }
                    }
                    r = async {
                        match &rtcp {
                            Some(s) => s.recv_from(&mut buf_rtcp).await,
                            None => std::future::pending().await,
                        }
                    }, if accept_udp => {
                        let (n, from) = r?;
                        if let Some(expected_rtp) = peer_rtp
                            && from.ip() != expected_rtp.ip()
                        {
                            continue;
                        }
                        if target.role == RistRole::Caller && Some(from) != peer_rtcp {
                            continue;
                        }
                        let now = Instant::now();
                        let raw = Bytes::copy_from_slice(&buf_rtcp[..n]);
                        if let Some(rl) = rtcp_local {
                            emit_rtcp_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, rl, from, raw.clone());
                        }
                        if target.role == RistRole::Listener {
                            let Some(report) = SimpleSenderReport::parse(&raw) else { continue };
                            let Some((rtp, report)) = simple_routes.route(from, report, now) else { continue };
                            if Some(rtp) != peer_rtp || !simple_routes.accept(rtp, from, report) {
                                continue;
                            }
                            peer_rtcp = Some(from);
                        }
                        match engine.on_rtcp_datagram(raw, now) {
                            Ok(a) => a,
                            Err(err) => {
                                if let Some(count) = pkt_failures.record()
                                    && tracing::enabled!(tracing::Level::DEBUG)
                                {
                                    let report = DiagnosticReport::capture(&err);
                                    tracing::debug!(
                                        operation = "rist_client.rx_rtcp",
                                        count,
                                        code = report.code(),
                                        error = %report,
                                        "dropped invalid RIST RTCP packet"
                                    );
                                }
                                Vec::new()
                            }
                        }
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        engine.poll(Instant::now())?
                    }
                };

                for act in acts {
                    match act {
                        RistAction::SendGre(b) => {
                            if let Some(peer) = peer_rtp {
                                match rtp_or_gre.send_to(&b, peer).await {
                                    Ok(_) if T::ENABLED => emit_gre_tap(
                                        &mut self.tap,
                                        &mut tap_seq,
                                        Instant::now(),
                                        TapDir::Tx,
                                        b,
                                    ),
                                    Ok(_) => {}
                                    Err(err) => {
                                        if let Some(count) = send_failures.record() {
                                            tracing::debug!(
                                                operation = "rist_client.send_gre",
                                                count,
                                                kind = ?err.kind(),
                                                "failed to send RIST GRE packet"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        RistAction::SendRtp(b) => {
                            if let Some(peer) = peer_rtp {
                                match rtp_or_gre.send_to(&b, peer).await {
                                    Ok(_) if T::ENABLED => emit_rtp_tap(
                                        &mut self.tap,
                                        &mut tap_seq,
                                        Instant::now(),
                                        TapDir::Tx,
                                        local_addr,
                                        peer,
                                        b,
                                    ),
                                    Ok(_) => {}
                                    Err(err) => {
                                        if let Some(count) = send_failures.record() {
                                            tracing::debug!(
                                                operation = "rist_client.send_rtp",
                                                count,
                                                kind = ?err.kind(),
                                                "failed to send RIST RTP packet"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        RistAction::SendRtcp(b) => {
                            if let (Some(sock), Some(peer)) = (&rtcp, peer_rtcp) {
                                match sock.send_to(&b, peer).await {
                                    Ok(_) => {
                                        if let Some(rl) = rtcp_local {
                                            emit_rtcp_tap(
                                                &mut self.tap,
                                                &mut tap_seq,
                                                Instant::now(),
                                                TapDir::Tx,
                                                rl,
                                                peer,
                                                b,
                                            );
                                        }
                                    }
                                    Err(err) => {
                                        if let Some(count) = send_failures.record() {
                                            tracing::debug!(
                                                operation = "rist_client.send_rtcp",
                                                count,
                                                kind = ?err.kind(),
                                                "failed to send RIST RTCP packet"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        RistAction::DeliverTs(chunk) => ts.push(chunk),
                        RistAction::Closed => {
                            // RIST has no peer EOF. This action is emitted only by
                            // the idle watchdog, even if delivery also fails.
                            if let Err(error) = ts
                                .finish(&mut delivery, &mut tap_seq, &mut self.tap, false)
                                .await
                            {
                                tracing::warn!(operation = "rist.timeout_drain", error = %DiagnosticReport::capture(&error),
                                    "secondary failure draining RIST payloads after timeout");
                            }
                            return Err(RistClientError::Proto(RistProtoError::Timeout));
                        }
                    }
                }
            }
        };

        let upstream = session.until_stopped(&mut control_rx, read_body).await;
        if matches!(upstream, Ok(None)) {
            delivery.drain_ready()?;
        } else {
            let drained = session
                .until_stopped(&mut control_rx, delivery.drain(false))
                .await;
            match settle_delivery("rist.drain", upstream.map(drop), drained.map(drop)) {
                Err(RistClientError::ClientUtils(ClientUtilsError::Cancelled))
                    if session.cancellation.is_cancelled() => {}
                result => result?,
            }
        }

        let demux = ts.demux();
        Ok(RistPullReport {
            local_addr,
            profile: target.profile,
            stream_info: demux.stream_info().cloned(),
            packets_received: demux.packets_received(),
            repaired_packets: engine.repaired_packets,
            frames_emitted: demux.frames_emitted(),
            bytes_received: demux.bytes_received(),
            cc_discontinuities: demux.cc_discontinuities(),
        })
    }
}

/// Active RIST push session muxing `MediaFrame`s to MPEG-TS over RTP/GRE.
pub struct RistPushSession<T: WireTap = NoopTap> {
    rtp_or_gre: UdpSocket,
    rtcp: Option<UdpSocket>,
    local_addr: SocketAddr,
    peer_rtp: SocketAddr,
    peer_rtcp: Option<SocketAddr>,
    engine: RistSessionEngine,
    muxer: MpegTsMuxer,
    ts_buf: BytesMut,
    recv_buf: Vec<u8>,
    rtp_ts_offset: u32,
    last_rtp_ts: u32,
    pkt_failures: FailureCount,
    tap: T,
    tap_seq: TapSequencer,
}

async fn bind_main(address: SocketAddr) -> RistClientResult<UdpSocket> {
    UdpSocket::bind(address)
        .await
        .ctx(RistClientError::Bind, |error| {
            frame!(
                "rist_client.udp.bind",
                profile = "main",
                port = address.port(),
                ipv6 = address.is_ipv6()
            )
            .with_reason(error.diagnostic())
        })
}

impl RistPushSession {
    pub async fn connect(
        target: RistTargetUrl,
        config: RistClientConfig,
    ) -> RistClientResult<Self> {
        Self::connect_with_tap(target, config, NoopTap).await
    }
}

impl<T: WireTap> RistPushSession<T> {
    pub async fn connect_with_tap(
        target: RistTargetUrl,
        config: RistClientConfig,
        tap: T,
    ) -> RistClientResult<Self> {
        config.validate_timeouts()?;
        let session = config.session.clone();
        session
            .until_cancelled(async {
                tokio::time::timeout(config.connect_timeout, Self::open(target, config, tap))
                    .await
                    .map_err(|_| RistClientError::Proto(RistProtoError::Timeout))?
            })
            .await
    }

    async fn open(
        target: RistTargetUrl,
        config: RistClientConfig,
        mut tap: T,
    ) -> RistClientResult<Self> {
        let mut tap_seq = TapSequencer::new();
        let mut sockets = RistSockets::bind(&target, Transfer::Push).await?;
        let peer_rtp = sockets.push_peer(&mut tap, &mut tap_seq).await?;
        let RistSockets {
            rtp_or_gre,
            rtcp,
            peer_rtcp,
            ..
        } = sockets;
        let local_addr = rtp_or_gre.local_addr()?;
        let mut cfg = RistSessionConfig::new(target.profile, 0x7961_6D74);
        cfg.virt_dst_port = target.virt_dst_port;
        cfg.buffer_ms = target.buffer_ms;
        cfg.idle_timeout = config.read_idle_timeout;
        let initial_seq = (random_u32()? & 0xFFFF) as u16;
        let rtp_ts_offset = random_u32()?;
        let engine = RistSessionEngine::new(cfg, initial_seq, Instant::now());
        let muxer = config.mux.muxer();
        Ok(Self {
            rtp_or_gre,
            rtcp,
            local_addr,
            peer_rtp,
            peer_rtcp,
            engine,
            muxer,
            ts_buf: BytesMut::with_capacity(4096),
            recv_buf: vec![0u8; 2048],
            rtp_ts_offset,
            last_rtp_ts: rtp_ts_offset,
            pkt_failures: FailureCount::default(),
            tap,
            tap_seq,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.peer_rtp
    }

    pub fn rexmit_packets(&self) -> u64 {
        self.engine.rexmit_packets
    }

    async fn exec_send(&mut self, acts: Vec<RistAction>) -> RistClientResult<()> {
        for act in acts {
            match act {
                RistAction::SendGre(b) => {
                    self.rtp_or_gre.send_to(&b, self.peer_rtp).await?;
                    if T::ENABLED {
                        emit_gre_tap(
                            &mut self.tap,
                            &mut self.tap_seq,
                            Instant::now(),
                            TapDir::Tx,
                            b,
                        );
                    }
                }
                RistAction::SendRtp(b) => {
                    self.rtp_or_gre.send_to(&b, self.peer_rtp).await?;
                    if T::ENABLED {
                        emit_rtp_tap(
                            &mut self.tap,
                            &mut self.tap_seq,
                            Instant::now(),
                            TapDir::Tx,
                            self.local_addr,
                            self.peer_rtp,
                            b,
                        );
                    }
                }
                RistAction::SendRtcp(b) => {
                    if let (Some(s), Some(p)) = (&self.rtcp, self.peer_rtcp) {
                        s.send_to(&b, p).await?;
                        if T::ENABLED {
                            emit_rtcp_tap(
                                &mut self.tap,
                                &mut self.tap_seq,
                                Instant::now(),
                                TapDir::Tx,
                                s.local_addr()?,
                                p,
                                b,
                            );
                        }
                    }
                }
                RistAction::DeliverTs(_) => {}
                RistAction::Closed => return Err(RistClientError::Proto(RistProtoError::Timeout)),
            }
        }
        Ok(())
    }

    pub async fn send_frame(&mut self, frame: &MediaFrame) -> RistClientResult<()> {
        self.drain_incoming().await?;
        self.ts_buf.clear();
        self.muxer.push_frame(frame, &mut self.ts_buf)?;
        if let Some(pts_ns) = frame_pts_ns(frame) {
            self.last_rtp_ts = rtp_timestamp_90khz(pts_ns, self.rtp_ts_offset);
        }
        let now = Instant::now();
        while !self.ts_buf.is_empty() {
            let take = self.ts_buf.len().min(MAX_TS_CHUNK);
            let chunk = self.ts_buf.split_to(take).freeze();
            let acts = self.engine.send_ts_payload(chunk, self.last_rtp_ts, now)?;
            self.exec_send(acts).await?;
        }
        Ok(())
    }

    /// Wait until either UDP socket becomes readable or the next engine timer deadline fires.
    /// Cancel-safe for use inside `tokio::select!` alongside an upstream frame receiver.
    pub async fn wait_io(&self) -> RistClientResult<()> {
        let sleep_to = tokio::time::Instant::from_std(self.engine.next_deadline(Instant::now()));
        tokio::select! {
            r = self.rtp_or_gre.readable() => {
                r?;
            }
            r = async {
                match &self.rtcp {
                    Some(s) => s.readable().await,
                    None => std::future::pending().await,
                }
            } => {
                r?;
            }
            _ = tokio::time::sleep_until(sleep_to) => {}
        }
        Ok(())
    }

    pub async fn drain_incoming(&mut self) -> RistClientResult<()> {
        for _ in 0..64 {
            match self.rtp_or_gre.try_recv_from(&mut self.recv_buf) {
                Ok((n, from)) => {
                    if from != self.peer_rtp {
                        continue;
                    }
                    if self.engine.profile() == RistProfile::Main {
                        let b = Bytes::copy_from_slice(&self.recv_buf[..n]);
                        if T::ENABLED {
                            emit_gre_tap(
                                &mut self.tap,
                                &mut self.tap_seq,
                                Instant::now(),
                                TapDir::Rx,
                                b.clone(),
                            );
                        }
                        match self.engine.on_gre_datagram(b, Instant::now()) {
                            Ok(acts) => self.exec_send(acts).await?,
                            Err(err) => {
                                if let Some(count) = self.pkt_failures.record()
                                    && tracing::enabled!(tracing::Level::DEBUG)
                                {
                                    let report = DiagnosticReport::capture(&err);
                                    tracing::debug!(
                                        operation = "rist_client.push_rx_gre",
                                        count,
                                        code = report.code(),
                                        error = %report,
                                        "dropped invalid RIST GRE packet"
                                    );
                                }
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(RistClientError::Io(e)),
            }
        }
        {
            for _ in 0..64 {
                let Some(rtcp) = &self.rtcp else { break };
                match rtcp.try_recv_from(&mut self.recv_buf) {
                    Ok((n, from)) => {
                        if from.ip() != self.peer_rtp.ip() {
                            continue;
                        }
                        if let Some(locked) = self.peer_rtcp {
                            if from != locked {
                                continue;
                            }
                        } else {
                            self.peer_rtcp = Some(from);
                        }
                        let b = Bytes::copy_from_slice(&self.recv_buf[..n]);
                        if T::ENABLED
                            && let Some(socket) = &self.rtcp
                        {
                            emit_rtcp_tap(
                                &mut self.tap,
                                &mut self.tap_seq,
                                Instant::now(),
                                TapDir::Rx,
                                socket.local_addr()?,
                                from,
                                b.clone(),
                            );
                        }
                        match self.engine.on_rtcp_datagram(b, Instant::now()) {
                            Ok(acts) => self.exec_send(acts).await?,
                            Err(err) => {
                                if let Some(count) = self.pkt_failures.record()
                                    && tracing::enabled!(tracing::Level::DEBUG)
                                {
                                    let report = DiagnosticReport::capture(&err);
                                    tracing::debug!(
                                        operation = "rist_client.push_rx_rtcp",
                                        count,
                                        code = report.code(),
                                        error = %report,
                                        "dropped invalid RIST RTCP packet"
                                    );
                                }
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(RistClientError::Io(e)),
                }
            }
        }
        let now = Instant::now();
        if now >= self.engine.next_deadline(now) {
            let acts = self.engine.poll(now)?;
            self.exec_send(acts).await?;
        }
        Ok(())
    }

    pub async fn pump(&mut self, duration: Duration) -> RistClientResult<()> {
        let end = tokio::time::Instant::now() + duration;
        let mut rtcp_buf = vec![0u8; 2048];
        while tokio::time::Instant::now() < end {
            let sleep_to =
                tokio::time::Instant::from_std(self.engine.next_deadline(Instant::now())).min(end);
            tokio::select! {
                r = self.rtp_or_gre.recv_from(&mut self.recv_buf) => {
                    let (n, from) = r?;
                    if from != self.peer_rtp {
                        continue;
                    }
                    if self.engine.profile() == RistProfile::Main {
                        let b = Bytes::copy_from_slice(&self.recv_buf[..n]);
                        if T::ENABLED { emit_gre_tap(&mut self.tap, &mut self.tap_seq, Instant::now(), TapDir::Rx, b.clone()); }
                        match self.engine.on_gre_datagram(b, Instant::now()) {
                            Ok(acts) => self.exec_send(acts).await?,
                            Err(err) => {
                                if let Some(count) = self.pkt_failures.record()
                                    && tracing::enabled!(tracing::Level::DEBUG)
                                {
                                    let report = DiagnosticReport::capture(&err);
                                    tracing::debug!(
                                        operation = "rist_client.pump_rx_gre",
                                        count,
                                        code = report.code(),
                                        error = %report,
                                        "dropped invalid RIST GRE packet"
                                    );
                                }
                            }
                        }
                    }
                }
                r = async {
                    match &self.rtcp {
                        Some(s) => s.recv_from(&mut rtcp_buf).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let (n, from) = r?;
                    if from.ip() != self.peer_rtp.ip() {
                        continue;
                    }
                    if let Some(locked) = self.peer_rtcp {
                        if from != locked {
                            continue;
                        }
                    } else {
                        self.peer_rtcp = Some(from);
                    }
                    let b = Bytes::copy_from_slice(&rtcp_buf[..n]);
                    if T::ENABLED && let Some(socket) = &self.rtcp {
                            emit_rtcp_tap(&mut self.tap, &mut self.tap_seq, Instant::now(), TapDir::Rx, socket.local_addr()?, from, b.clone());
                        }
                        match self.engine.on_rtcp_datagram(b, Instant::now()) {
                        Ok(acts) => self.exec_send(acts).await?,
                        Err(err) => {
                            if let Some(count) = self.pkt_failures.record()
                                && tracing::enabled!(tracing::Level::DEBUG)
                            {
                                let report = DiagnosticReport::capture(&err);
                                tracing::debug!(
                                    operation = "rist_client.pump_rx_rtcp",
                                    count,
                                    code = report.code(),
                                    error = %report,
                                    "dropped invalid RIST RTCP packet"
                                );
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(sleep_to) => {
                    let acts = self.engine.poll(Instant::now())?;
                    self.exec_send(acts).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn finish(self) -> RistClientResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn silent_pull_is_an_idle_timeout_and_cancelled_push_skips_bind() {
        let cfg = RistClientConfig {
            read_idle_timeout: Duration::from_millis(40),
            ..Default::default()
        };
        assert!(matches!(
            cfg.demux.cc_policy,
            mpegts_adapter::CcDiscontinuityPolicy::DropPesAndRecover
        ));
        let target = RistTargetUrl::parse("rist://@127.0.0.1:0?profile=1").unwrap();
        let (mut sink, _rx) = client_utils::sink::frame_channel(4);
        let result = RistClient::new(cfg.clone())
            .pull_target(target.clone(), &mut sink, None)
            .await;
        assert!(matches!(
            result,
            Err(RistClientError::Proto(RistProtoError::Timeout))
        ));
        cfg.session.cancellation.cancel();
        let result = RistPushSession::connect(target, cfg).await;
        assert!(matches!(
            result,
            Err(RistClientError::ClientUtils(ClientUtilsError::Cancelled))
        ));
    }

    #[tokio::test]
    async fn push_records_actual_gre_packets() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target =
            RistTargetUrl::parse(&format!("rist://{}?profile=1", peer.local_addr().unwrap()))
                .unwrap();
        let tap = client_utils::tap::MemoryTap::new();
        let mut push =
            RistPushSession::connect_with_tap(target, RistClientConfig::default(), tap.clone())
                .await
                .unwrap();
        let actions = push
            .engine
            .send_ts_payload(Bytes::from(vec![0x47; 188]), 0, Instant::now())
            .unwrap();
        push.exec_send(actions).await.unwrap();
        let mut buf = [0; 2048];
        let (n, _) = tokio::time::timeout(Duration::from_secs(1), peer.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            tap.snapshot()
                .iter()
                .any(|(_, event)| matches!(event, TapEvent::TransportUnit {
            direction: TapDir::Tx, kind: TapTransportKind::RistGre { .. }, payload, ..
        } if payload.as_ref() == &buf[..n]))
        );
    }

    #[tokio::test]
    async fn simple_endpoint_validation_distinguishes_receivers_from_senders() {
        for (role, receiver, sender) in [
            (RistRole::Caller, Transfer::Push, Transfer::Pull),
            (RistRole::Listener, Transfer::Pull, Transfer::Push),
        ] {
            let mut target = RistTargetUrl::parse("rist://127.0.0.1:5001?profile=0").unwrap();
            target.role = role;
            assert!(matches!(
                resolve_target(&target, receiver).await,
                Err(RistClientError::InvalidTarget(_))
            ));
            let (_, control) = resolve_target(&target, sender).await.unwrap();
            assert_eq!(control.unwrap().port(), 5002);

            target.port = u16::MAX - 1;
            let (_, control) = resolve_target(&target, receiver).await.unwrap();
            assert_eq!(control.unwrap().port(), u16::MAX);
            for direction in [sender, receiver] {
                target.port = 0;
                assert_eq!(
                    resolve_target(&target, direction).await.is_ok(),
                    role == RistRole::Listener
                );
                target.port = u16::MAX;
                assert!(resolve_target(&target, direction).await.is_err());
                target.profile = RistProfile::Main;
                let (resolved, control) = resolve_target(&target, direction).await.unwrap();
                assert_eq!(resolved.port(), u16::MAX);
                assert!(control.is_none());
                target.profile = RistProfile::Simple;
            }
        }
    }

    #[tokio::test]
    async fn explicit_simple_bind_collision_reports_stage_and_preserves_source() {
        use yams_diagnostics::{Value, find_source};

        let (rtp, _rtcp) = bind_simple_pair(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
            .await
            .unwrap();
        let local = rtp.local_addr().unwrap();
        let target = RistTargetUrl::parse(&format!("rist://@{local}?profile=0")).unwrap();
        let Err(error) = RistPushSession::connect(target, RistClientConfig::default()).await else {
            panic!("an explicit listener bind must not silently pick another pair");
        };
        let source = find_source::<std::io::Error>(&error).unwrap();
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.reason(), source.diagnostic().as_ref());
        let frame = &report.frames()[0];
        assert_eq!(frame.operation(), "rist_client.udp.bind");
        let field = |key| frame.fields().iter().find(|f| f.key == key).unwrap().value;
        assert_eq!(field("profile"), Value::Label("simple"));
        assert_eq!(field("port"), Value::from(local.port()));
        assert_eq!(field("rtcp"), Value::Bool(false));
        assert_eq!(field("attempt"), Value::Unsigned(1));
    }

    #[tokio::test]
    async fn push_listener_ignores_invalid_udp_datagrams_before_binding_peer() {
        // Main profile: garbage UDP must be ignored, valid GRE keepalive binds the real peer.
        let main_target = RistTargetUrl::parse("rist://@127.0.0.1:0?profile=1").unwrap();
        let mut main = RistSockets::bind(&main_target, Transfer::Push)
            .await
            .unwrap();
        let dest = main.rtp_or_gre.local_addr().unwrap();
        let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        attacker.send_to(b"garbage-packet", dest).await.unwrap();
        let real_peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let real_addr = real_peer.local_addr().unwrap();
        let mut ka_buf = BytesMut::new();
        GrePacket::keepalive(Bytes::from_static(rist_formats::DEFAULT_KEEPALIVE_BODY))
            .encode(&mut ByteWriter::new(&mut ka_buf))
            .unwrap();
        real_peer.send_to(&ka_buf, dest).await.unwrap();

        let mut seq = TapSequencer::new();
        let main_peer = tokio::time::timeout(
            Duration::from_secs(2),
            main.push_peer(&mut NoopTap, &mut seq),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(main_peer, real_addr);

        // Simple profile: garbage RTCP must be ignored, valid compound RR+SDES binds real peer.
        // Hold both sockets through the exchange. No close/rebind window or
        // delay guessing when the listener may have become ready.
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let simple_target = RistTargetUrl::parse("rist://@127.0.0.1:0?profile=0").unwrap();
        let mut simple = RistSockets::bind(&simple_target, Transfer::Push)
            .await
            .unwrap();
        let rtcp_dest = simple.rtcp.as_ref().unwrap().local_addr().unwrap();
        attacker.send_to(b"not-rtcp", rtcp_dest).await.unwrap();

        let (real_rtp, real_rtcp) = bind_simple_pair(ip, 0).await.unwrap();
        let hello = build_hello_rr(0x1234_5678).unwrap();
        real_rtcp.send_to(&hello, rtcp_dest).await.unwrap();

        let peer_rtp = tokio::time::timeout(
            Duration::from_secs(2),
            simple.push_peer(&mut NoopTap, &mut seq),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(peer_rtp, real_rtp.local_addr().unwrap());
        assert_eq!(simple.peer_rtcp, Some(real_rtcp.local_addr().unwrap()));
    }
}
