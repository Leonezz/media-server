//! RIST (VSF TR-06-1 Simple / TR-06-2 Main GRE) pull and push client with `WireTap` lineage.

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use client_utils::{
    errors::ClientUtilsError,
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        SessionOptions, settle_delivery,
    },
    tap::{NoopTap, RtpWireTransport, TapDir, TapEvent, TapSequencer, TapTransportKind, WireTap},
};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsDemuxConfig, MpegTsMuxConfig, MpegTsMuxer, MpegTsStreamInfo};
use mpegts_client::MpegTsTapDemuxEngine;
use rist_formats::GrePacket;
use rist_proto::{
    MP2T_PAYLOAD_TYPE, RistAction, RistProfile, RistProtoError, RistRole, RistSessionConfig,
    RistSessionEngine, RistTargetUrl, rtp_timestamp_90khz,
};
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        receiver_report::RtcpReceiverReport,
        sdes::RtcpSourceDescriptionPacket,
    },
};
use tokio::{
    net::{UdpSocket, lookup_host},
    sync::mpsc,
};
use wire_codec::{ByteWriter, WireDecode, WireEncode};
use yams_diagnostics::{DiagnosticReport, FailureCount};

use crate::errors::{RistClientError, RistClientResult};

const MAX_TS_CHUNK: usize = 7 * 188;
const MAX_BACKPRESSURE_CHUNKS: usize = 64;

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
    pub mux: MpegTsMuxConfig,
    pub read_idle_timeout: Duration,
}

impl Default for RistClientConfig {
    fn default() -> Self {
        Self {
            session: SessionOptions::default(),
            demux: MpegTsDemuxConfig::default(),
            mux: MpegTsMuxConfig::default(),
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

async fn resolve_target(host: &str, port: u16) -> RistClientResult<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    lookup_host((host, port))
        .await?
        .next()
        .ok_or(RistClientError::InvalidTarget(
            "hostname resolved to no addresses",
        ))
}

async fn bind_simple_pair(ip: IpAddr, port: u16) -> std::io::Result<(UdpSocket, UdpSocket)> {
    if port != 0 {
        let rtp = UdpSocket::bind(SocketAddr::new(ip, port)).await?;
        let rtcp = UdpSocket::bind(SocketAddr::new(ip, port.saturating_add(1))).await?;
        return Ok((rtp, rtcp));
    }
    let mut last_err = None;
    for _ in 0..16 {
        let rtp = UdpSocket::bind(SocketAddr::new(ip, 0)).await?;
        let p = rtp.local_addr()?.port();
        if p == u16::MAX {
            continue;
        }
        match UdpSocket::bind(SocketAddr::new(ip, p + 1)).await {
            Ok(rtcp) => return Ok((rtp, rtcp)),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "failed to bind RTP/RTCP pair",
        )
    }))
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
        let resolved = resolve_target(&target.host, target.port).await?;
        let unspec = match resolved.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let (rtp_or_gre, rtcp, mut peer_rtp, mut peer_rtcp) = match (target.profile, target.role) {
            (RistProfile::Main, RistRole::Listener) => {
                let s = UdpSocket::bind(resolved).await?;
                (s, None, None, None)
            }
            (RistProfile::Main, RistRole::Caller) => {
                let s = UdpSocket::bind(SocketAddr::new(unspec, 0)).await?;
                (s, None, Some(resolved), None)
            }
            (RistProfile::Simple, RistRole::Listener) => {
                let (rtp, rtcp) = bind_simple_pair(resolved.ip(), resolved.port()).await?;
                (rtp, Some(rtcp), None, None)
            }
            (RistProfile::Simple, RistRole::Caller) => {
                let (rtp, rtcp) = bind_simple_pair(unspec, 0).await?;
                let prtcp = SocketAddr::new(resolved.ip(), resolved.port().saturating_add(1));
                (rtp, Some(rtcp), Some(resolved), Some(prtcp))
            }
        };
        let local_addr = rtp_or_gre.local_addr()?;
        let rtcp_local = rtcp.as_ref().and_then(|s| s.local_addr().ok());

        let mut cfg = RistSessionConfig::new(target.profile, 0x7961_6D72);
        cfg.virt_dst_port = target.virt_dst_port;
        cfg.buffer_ms = target.buffer_ms;
        cfg.idle_timeout = self.config.read_idle_timeout;
        let mut engine = RistSessionEngine::new(cfg, 0, Instant::now());
        let mut tap_seq = TapSequencer::new();

        // Announce ourselves to a remote Listener in Caller pull mode.
        let mut handshake_echo_sent = target.role != RistRole::Caller;
        if target.role == RistRole::Caller {
            match target.profile {
                RistProfile::Main => {
                    let mut buf = BytesMut::with_capacity(4);
                    GrePacket::keepalive(Bytes::from_static(rist_formats::DEFAULT_KEEPALIVE_BODY))
                        .encode(&mut ByteWriter::new(&mut buf))?;
                    let raw = buf.freeze();
                    rtp_or_gre.send_to(&raw, resolved).await?;
                    emit_gre_tap(&mut self.tap, &mut tap_seq, Instant::now(), TapDir::Tx, raw);
                }
                RistProfile::Simple => {
                    if let (Some(sock), Some(prtcp)) = (&rtcp, peer_rtcp) {
                        let rr = build_hello_rr(engine.sender_ssrc())?;
                        sock.send_to(&rr, prtcp).await?;
                        if let Some(rl) = rtcp_local {
                            emit_rtcp_tap(
                                &mut self.tap,
                                &mut tap_seq,
                                Instant::now(),
                                TapDir::Tx,
                                rl,
                                prtcp,
                                rr,
                            );
                        }
                    }
                }
            }
        }

        let mut delivery = DeliveryDriver::new(sink, session.delivery, false)?;
        let mut demux = MpegTsTapDemuxEngine::new(self.config.demux);
        let mut batch: Vec<SequencedMediaFrame> = Vec::with_capacity(16);
        let mut pending_items: VecDeque<SequencedMediaFrame> = VecDeque::new();
        let mut video_announced = false;
        let mut buf_rtp = vec![0u8; 2048];
        let mut buf_rtcp = vec![0u8; 2048];
        let mut ts_chunks = VecDeque::new();
        let mut closed = false;
        let mut deferred_err: Option<RistClientError> = None;
        let mut pkt_failures = FailureCount::default();
        let mut send_failures = FailureCount::default();

        let read_body = async {
            while !closed {
                while let Some(front) = pending_items.front() {
                    if !delivery.can_accept(front) {
                        break;
                    }
                    let item = pending_items.pop_front().expect("checked front");
                    delivery.offer(item)?;
                }
                if pending_items.is_empty()
                    && let Some(err) = deferred_err.take()
                {
                    return Err(err);
                }
                let backpressured = !pending_items.is_empty();
                let accept_udp = !backpressured || ts_chunks.len() < MAX_BACKPRESSURE_CHUNKS;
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
                        peer_rtp.get_or_insert(from);
                        if target.profile == RistProfile::Simple && peer_rtcp.is_none() {
                            peer_rtcp = Some(SocketAddr::new(from.ip(), from.port().saturating_add(1)));
                        }
                        let now = Instant::now();
                        let raw = Bytes::copy_from_slice(&buf_rtp[..n]);
                        let res = match target.profile {
                            RistProfile::Main => {
                                emit_gre_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, raw.clone());
                                if !handshake_echo_sent
                                    && let Ok(gre) = GrePacket::decode_exact(raw.clone())
                                    && (gre.is_keepalive()
                                        || gre.split_reduced_overhead().is_some_and(|(_, _, inner)| {
                                            inner.len() >= 2 && matches!(inner[1], 200..=207)
                                        }))
                                {
                                    handshake_echo_sent = true;
                                    let mut ka_buf = BytesMut::with_capacity(4);
                                    if GrePacket::keepalive(Bytes::from_static(
                                        rist_formats::DEFAULT_KEEPALIVE_BODY,
                                    ))
                                    .encode(&mut ByteWriter::new(&mut ka_buf))
                                    .is_ok()
                                    {
                                        let ka = ka_buf.freeze();
                                        if rtp_or_gre.send_to(&ka, from).await.is_ok() {
                                            emit_gre_tap(
                                                &mut self.tap,
                                                &mut tap_seq,
                                                Instant::now(),
                                                TapDir::Tx,
                                                ka,
                                            );
                                        }
                                    }
                                }
                                engine.on_gre_datagram(raw, now)
                            }
                            RistProfile::Simple => {
                                emit_rtp_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, local_addr, from, raw.clone());
                                engine.on_rtp_datagram(raw, now)
                            }
                        };
                        match res {
                            Ok(a) => a,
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
                        if let Some(locked) = peer_rtcp {
                            if from != locked {
                                continue;
                            }
                        } else {
                            peer_rtcp = Some(from);
                        }
                        let now = Instant::now();
                        let raw = Bytes::copy_from_slice(&buf_rtcp[..n]);
                        if let Some(rl) = rtcp_local {
                            emit_rtcp_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, rl, from, raw.clone());
                        }
                        match engine.on_rtcp_datagram(raw, now) {
                            Ok(a) => {
                                if !handshake_echo_sent
                                    && let (Some(sock), Ok(rr)) =
                                        (&rtcp, build_hello_rr(engine.sender_ssrc()))
                                {
                                    handshake_echo_sent = true;
                                    if sock.send_to(&rr, from).await.is_ok()
                                        && let Some(rl) = rtcp_local
                                    {
                                        emit_rtcp_tap(
                                            &mut self.tap,
                                            &mut tap_seq,
                                            Instant::now(),
                                            TapDir::Tx,
                                            rl,
                                            from,
                                            rr,
                                        );
                                    }
                                }
                                a
                            }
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
                                    Ok(_) => emit_gre_tap(
                                        &mut self.tap,
                                        &mut tap_seq,
                                        Instant::now(),
                                        TapDir::Tx,
                                        b,
                                    ),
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
                                    Ok(_) => emit_rtp_tap(
                                        &mut self.tap,
                                        &mut tap_seq,
                                        Instant::now(),
                                        TapDir::Tx,
                                        local_addr,
                                        peer,
                                        b,
                                    ),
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
                        RistAction::DeliverTs(ts) => ts_chunks.push_back(ts),
                        RistAction::Closed => closed = true,
                    }
                }

                if pending_items.is_empty() {
                    while let Some(chunk) = ts_chunks.pop_front() {
                        let decoded = demux
                            .push_bytes_with_sequencer(
                                &chunk,
                                Instant::now(),
                                &mut tap_seq,
                                &mut self.tap,
                                &mut batch,
                            )
                            .map_err(RistClientError::from);
                        if !video_announced && let Some(info) = demux.stream_info() {
                            video_announced = true;
                            delivery.set_video_track(info.video_codec.is_some());
                        }
                        if let Err(err) = decoded {
                            deferred_err = Some(err);
                        }
                        for item in batch.drain(..) {
                            if pending_items.is_empty() && delivery.can_accept(&item) {
                                delivery.offer(item)?;
                            } else {
                                pending_items.push_back(item);
                            }
                        }
                        if deferred_err.is_some() {
                            if pending_items.is_empty() {
                                return Err(deferred_err.take().expect("checked some"));
                            }
                            break;
                        }
                        if !pending_items.is_empty() {
                            break;
                        }
                    }
                }
            }
            while let Some(item) = pending_items.pop_front() {
                while !delivery.can_accept(&item) {
                    if delivery.progress().await? == DeliveryProgress::ConsumerClosed {
                        return Ok(());
                    }
                }
                delivery.offer(item)?;
            }
            if let Some(err) = deferred_err.take() {
                return Err(err);
            }
            Ok::<(), RistClientError>(())
        };

        let upstream = session.until_stopped(&mut control_rx, read_body).await;
        if matches!(upstream, Ok(None)) {
            delivery.flush_ready()?;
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
pub struct RistPushSession {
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
}

impl RistPushSession {
    pub async fn connect(
        target: RistTargetUrl,
        config: RistClientConfig,
    ) -> RistClientResult<Self> {
        let resolved = resolve_target(&target.host, target.port).await?;
        let unspec = match resolved.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        let connect_timeout = config.read_idle_timeout;
        let (rtp_or_gre, rtcp, peer_rtp, peer_rtcp) = match (target.profile, target.role) {
            (RistProfile::Main, RistRole::Caller) => {
                let s = UdpSocket::bind(SocketAddr::new(unspec, 0)).await?;
                (s, None, resolved, None)
            }
            (RistProfile::Simple, RistRole::Caller) => {
                let (rtp, rtcp) = bind_simple_pair(unspec, 0).await?;
                let prtcp = SocketAddr::new(resolved.ip(), resolved.port().saturating_add(1));
                (rtp, Some(rtcp), resolved, Some(prtcp))
            }
            (RistProfile::Main, RistRole::Listener) => {
                let s = UdpSocket::bind(resolved).await?;
                let mut buf = vec![0u8; 2048];
                let deadline = tokio::time::Instant::now() + connect_timeout;
                let peer = loop {
                    let (n, peer) = tokio::time::timeout_at(deadline, s.recv_from(&mut buf))
                        .await
                        .map_err(|_| RistClientError::Proto(RistProtoError::Timeout))??;
                    let raw = Bytes::copy_from_slice(&buf[..n]);
                    if is_valid_rist_handshake(RistProfile::Main, raw) {
                        break peer;
                    }
                };
                (s, None, peer, None)
            }
            (RistProfile::Simple, RistRole::Listener) => {
                let (rtp, rtcp) = bind_simple_pair(resolved.ip(), resolved.port()).await?;
                let mut buf = vec![0u8; 2048];
                let deadline = tokio::time::Instant::now() + connect_timeout;
                let prtcp = loop {
                    let (n, prtcp) = tokio::time::timeout_at(deadline, rtcp.recv_from(&mut buf))
                        .await
                        .map_err(|_| RistClientError::Proto(RistProtoError::Timeout))??;
                    let raw = Bytes::copy_from_slice(&buf[..n]);
                    if prtcp.port() > 0 && is_valid_rist_handshake(RistProfile::Simple, raw) {
                        break prtcp;
                    }
                };
                let prtp = SocketAddr::new(prtcp.ip(), prtcp.port() - 1);
                (rtp, Some(rtcp), prtp, Some(prtcp))
            }
        };
        let local_addr = rtp_or_gre.local_addr()?;
        let mut cfg = RistSessionConfig::new(target.profile, 0x7961_6D74);
        cfg.virt_dst_port = target.virt_dst_port;
        cfg.buffer_ms = target.buffer_ms;
        cfg.idle_timeout = config.read_idle_timeout;
        let initial_seq = (random_u32()? & 0xFFFF) as u16;
        let rtp_ts_offset = random_u32()?;
        let engine = RistSessionEngine::new(cfg, initial_seq, Instant::now());
        let muxer = MpegTsMuxer::new(config.mux)?;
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

    async fn exec_send(&self, acts: Vec<RistAction>) -> RistClientResult<()> {
        for act in acts {
            match act {
                RistAction::SendGre(b) | RistAction::SendRtp(b) => {
                    let _ = self.rtp_or_gre.send_to(&b, self.peer_rtp).await?;
                }
                RistAction::SendRtcp(b) => {
                    if let (Some(s), Some(p)) = (&self.rtcp, self.peer_rtcp) {
                        let _ = s.send_to(&b, p).await?;
                    }
                }
                RistAction::DeliverTs(_) | RistAction::Closed => {}
            }
        }
        Ok(())
    }

    pub async fn send_frame(&mut self, frame: &MediaFrame) -> RistClientResult<()> {
        self.drain_incoming().await?;
        if let Some(pts_ns) = frame_pts_ns(frame) {
            self.last_rtp_ts = rtp_timestamp_90khz(pts_ns, self.rtp_ts_offset);
        }
        self.ts_buf.clear();
        self.muxer.push_frame(frame, &mut self.ts_buf)?;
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
        if let Some(rtcp) = &self.rtcp {
            for _ in 0..64 {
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
            let closed = acts.iter().any(|a| matches!(a, RistAction::Closed));
            self.exec_send(acts).await?;
            if closed {
                return Err(RistClientError::Proto(RistProtoError::Timeout));
            }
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
    async fn push_listener_ignores_invalid_udp_datagrams_before_binding_peer() {
        // Main profile: garbage UDP must be ignored, valid GRE keepalive binds the real peer.
        let main_probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let main_port = main_probe.local_addr().unwrap().port();
        drop(main_probe);
        let main_target =
            RistTargetUrl::parse(&format!("rist://@127.0.0.1:{main_port}?profile=1")).unwrap();
        let cfg = RistClientConfig {
            read_idle_timeout: Duration::from_secs(2),
            ..Default::default()
        };
        let task = tokio::spawn(RistPushSession::connect(main_target, cfg));
        tokio::time::sleep(Duration::from_millis(40)).await;

        let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let dest: SocketAddr = format!("127.0.0.1:{main_port}").parse().unwrap();
        attacker.send_to(b"garbage-packet", dest).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        let real_peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let real_addr = real_peer.local_addr().unwrap();
        let mut ka_buf = BytesMut::new();
        GrePacket::keepalive(Bytes::from_static(rist_formats::DEFAULT_KEEPALIVE_BODY))
            .encode(&mut ByteWriter::new(&mut ka_buf))
            .unwrap();
        real_peer.send_to(&ka_buf, dest).await.unwrap();

        let session = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(session.peer_addr(), real_addr);

        // Simple profile: garbage RTCP must be ignored, valid compound RR+SDES binds real peer.
        let simple_rtp_probe = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut simple_port = simple_rtp_probe.local_addr().unwrap().port();
        if simple_port == u16::MAX {
            simple_port -= 2;
        }
        drop(simple_rtp_probe);
        let simple_target =
            RistTargetUrl::parse(&format!("rist://@127.0.0.1:{simple_port}?profile=0")).unwrap();
        let cfg2 = RistClientConfig {
            read_idle_timeout: Duration::from_secs(2),
            ..Default::default()
        };
        let task2 = tokio::spawn(RistPushSession::connect(simple_target, cfg2));
        tokio::time::sleep(Duration::from_millis(40)).await;

        let rtcp_dest: SocketAddr = format!("127.0.0.1:{}", simple_port + 1).parse().unwrap();
        attacker.send_to(b"not-rtcp", rtcp_dest).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        let real_rtcp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let real_rtcp_addr = real_rtcp.local_addr().unwrap();
        let hello = build_hello_rr(0x1234_5678).unwrap();
        real_rtcp.send_to(&hello, rtcp_dest).await.unwrap();

        let session2 = tokio::time::timeout(Duration::from_secs(2), task2)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            session2.peer_addr(),
            SocketAddr::new(real_rtcp_addr.ip(), real_rtcp_addr.port() - 1)
        );
    }
}
