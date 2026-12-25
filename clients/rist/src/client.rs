//! RIST (VSF TR-06-1 Simple / TR-06-2 Main GRE) pull and push client with `WireTap` lineage.

use std::{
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
    RistAction, RistProfile, RistRole, RistSessionConfig, RistSessionEngine, RistTargetUrl,
};
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{receiver_report::RtcpReceiverReport, sdes::RtcpSourceDescriptionPacket},
};
use tokio::{
    net::{UdpSocket, lookup_host},
    sync::mpsc,
};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

use crate::errors::{RistClientError, RistClientResult};

const MAX_TS_CHUNK: usize = 7 * 188;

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
        let mut video_announced = false;
        let mut buf_rtp = vec![0u8; 2048];
        let mut buf_rtcp = vec![0u8; 2048];
        let mut ts_chunks = Vec::new();
        let mut closed = false;

        let read_body = async {
            while !closed {
                let deadline = tokio::time::Instant::from_std(engine.next_deadline(Instant::now()));
                let acts = tokio::select! {
                    r = rtp_or_gre.recv_from(&mut buf_rtp) => {
                        let (n, from) = r?;
                        peer_rtp.get_or_insert(from);
                        if target.profile == RistProfile::Simple && peer_rtcp.is_none() {
                            peer_rtcp = Some(SocketAddr::new(from.ip(), from.port().saturating_add(1)));
                        }
                        let now = Instant::now();
                        let raw = Bytes::copy_from_slice(&buf_rtp[..n]);
                        match target.profile {
                            RistProfile::Main => {
                                emit_gre_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, raw.clone());
                                engine.on_gre_datagram(raw, now).unwrap_or_default()
                            }
                            RistProfile::Simple => {
                                emit_rtp_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, local_addr, from, raw.clone());
                                engine.on_rtp_datagram(raw, now).unwrap_or_default()
                            }
                        }
                    }
                    r = async {
                        match &rtcp {
                            Some(s) => s.recv_from(&mut buf_rtcp).await,
                            None => std::future::pending().await,
                        }
                    } => {
                        let (n, from) = r?;
                        peer_rtcp = Some(from);
                        let now = Instant::now();
                        let raw = Bytes::copy_from_slice(&buf_rtcp[..n]);
                        if let Some(rl) = rtcp_local {
                            emit_rtcp_tap(&mut self.tap, &mut tap_seq, now, TapDir::Rx, rl, from, raw.clone());
                        }
                        engine.on_rtcp_datagram(raw, now).unwrap_or_default()
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        engine.poll(Instant::now())?
                    }
                };

                for act in acts {
                    match act {
                        RistAction::SendGre(b) => {
                            if let Some(peer) = peer_rtp {
                                let _ = rtp_or_gre.send_to(&b, peer).await;
                                emit_gre_tap(
                                    &mut self.tap,
                                    &mut tap_seq,
                                    Instant::now(),
                                    TapDir::Tx,
                                    b,
                                );
                            }
                        }
                        RistAction::SendRtp(b) => {
                            if let Some(peer) = peer_rtp {
                                let _ = rtp_or_gre.send_to(&b, peer).await;
                                emit_rtp_tap(
                                    &mut self.tap,
                                    &mut tap_seq,
                                    Instant::now(),
                                    TapDir::Tx,
                                    local_addr,
                                    peer,
                                    b,
                                );
                            }
                        }
                        RistAction::SendRtcp(b) => {
                            if let (Some(sock), Some(peer)) = (&rtcp, peer_rtcp) {
                                let _ = sock.send_to(&b, peer).await;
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
                        }
                        RistAction::DeliverTs(ts) => ts_chunks.push(ts),
                        RistAction::Closed => closed = true,
                    }
                }

                for chunk in ts_chunks.drain(..) {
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
                    let offered = async {
                        for item in batch.drain(..) {
                            while !delivery.can_accept(&item) {
                                if delivery.progress().await? == DeliveryProgress::ConsumerClosed {
                                    return Ok(false);
                                }
                            }
                            delivery.offer(item)?;
                        }
                        Ok(true)
                    }
                    .await;
                    if !settle_delivery("rist.prefix", decoded, offered)? {
                        return Ok(());
                    }
                }
            }
            Ok::<(), RistClientError>(())
        };

        let upstream = session.until_stopped(&mut control_rx, read_body).await;
        if !matches!(upstream, Ok(None)) {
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
    rtp_origin: Instant,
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
                let (_, peer) = s.recv_from(&mut buf).await?;
                (s, None, peer, None)
            }
            (RistProfile::Simple, RistRole::Listener) => {
                let (rtp, rtcp) = bind_simple_pair(resolved.ip(), resolved.port()).await?;
                let mut buf = vec![0u8; 2048];
                let (_, prtcp) = rtcp.recv_from(&mut buf).await?;
                let prtp = SocketAddr::new(prtcp.ip(), prtcp.port().saturating_sub(1));
                (rtp, Some(rtcp), prtp, Some(prtcp))
            }
        };
        let local_addr = rtp_or_gre.local_addr()?;
        let mut cfg = RistSessionConfig::new(target.profile, 0x7961_6D74);
        cfg.virt_dst_port = target.virt_dst_port;
        cfg.buffer_ms = target.buffer_ms;
        cfg.idle_timeout = config.read_idle_timeout;
        let engine = RistSessionEngine::new(cfg, 1, Instant::now());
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
            rtp_origin: Instant::now(),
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
        self.muxer.push_frame(frame, &mut self.ts_buf)?;
        let rtp_ts = (self.rtp_origin.elapsed().as_micros() as u64 * 90 / 1000) as u32;
        let now = Instant::now();
        while !self.ts_buf.is_empty() {
            let take = self.ts_buf.len().min(MAX_TS_CHUNK);
            let chunk = self.ts_buf.split_to(take).freeze();
            let acts = self.engine.send_ts_payload(chunk, rtp_ts, now)?;
            self.exec_send(acts).await?;
        }
        Ok(())
    }

    pub async fn drain_incoming(&mut self) -> RistClientResult<()> {
        for _ in 0..64 {
            match self.rtp_or_gre.try_recv_from(&mut self.recv_buf) {
                Ok((n, _)) => {
                    if self.engine.profile() == RistProfile::Main {
                        let b = Bytes::copy_from_slice(&self.recv_buf[..n]);
                        if let Ok(acts) = self.engine.on_gre_datagram(b, Instant::now()) {
                            self.exec_send(acts).await?;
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
                        self.peer_rtcp = Some(from);
                        let b = Bytes::copy_from_slice(&self.recv_buf[..n]);
                        if let Ok(acts) = self.engine.on_rtcp_datagram(b, Instant::now()) {
                            self.exec_send(acts).await?;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(RistClientError::Io(e)),
                }
            }
        }
        Ok(())
    }

    pub async fn pump(&mut self, duration: Duration) -> RistClientResult<()> {
        let deadline = tokio::time::Instant::now() + duration;
        let mut rtcp_buf = vec![0u8; 2048];
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                r = self.rtp_or_gre.recv_from(&mut self.recv_buf) => {
                    let (n, _) = r?;
                    if self.engine.profile() == RistProfile::Main {
                        let b = Bytes::copy_from_slice(&self.recv_buf[..n]);
                        if let Ok(acts) = self.engine.on_gre_datagram(b, Instant::now()) {
                            self.exec_send(acts).await?;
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
                    self.peer_rtcp = Some(from);
                    let b = Bytes::copy_from_slice(&rtcp_buf[..n]);
                    if let Ok(acts) = self.engine.on_rtcp_datagram(b, Instant::now()) {
                        self.exec_send(acts).await?;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
        Ok(())
    }

    pub async fn finish(self) -> RistClientResult<()> {
        Ok(())
    }
}
