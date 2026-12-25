//! UDP raw MPEG-TS (unicast/multicast) and RFC 2250 `RTP/MP2T` pull client.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::{Duration, Instant},
};

use client_utils::{
    errors::ClientUtilsError,
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions, settle_delivery,
    },
    tap::{
        NoopTap, RtpWireTransport, TapDir, TapEvent, TapSequencer, TapTransportKind, TapUnitId,
        WireTap,
    },
};
use mpegts_adapter::{CcDiscontinuityPolicy, MpegTsDemuxConfig, MpegTsStreamInfo};
use mpegts_formats::{TS_PACKET_LEN, TS_SYNC_BYTE};
use rtp_adapter::mp2t::RtpMp2tDemuxBridge;
use rtp_formats::{codec::mp2t::MP2T_STATIC_PT, packet::RtpTrivialPacket};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{net::UdpSocket, sync::mpsc, time::sleep_until};
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::WireDecode;

use crate::{
    engine::{MpegTsTapDemuxEngine, record_trace_event},
    errors::{MpegTsClientError, MpegTsClientResult},
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UdpTsMode {
    #[default]
    Auto,
    RawTs,
    RtpMp2t,
}

#[derive(Clone)]
pub struct UdpTsClientConfig {
    pub session: SessionOptions,
    pub mode: UdpTsMode,
    pub payload_type: u8,
    pub read_idle_timeout: Duration,
    pub rtp_gap_wait: Duration,
    pub rtp_reorder_capacity: usize,
    pub demux: MpegTsDemuxConfig,
}

impl Default for UdpTsClientConfig {
    fn default() -> Self {
        Self {
            session: SessionOptions::default(),
            mode: UdpTsMode::Auto,
            payload_type: MP2T_STATIC_PT,
            read_idle_timeout: Duration::from_secs(15),
            rtp_gap_wait: Duration::from_millis(40),
            rtp_reorder_capacity: 128,
            demux: MpegTsDemuxConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UdpTsPullReport {
    pub local_addr: SocketAddr,
    pub stream_info: Option<MpegTsStreamInfo>,
    pub datagrams_received: u64,
    pub packets_received: u64,
    pub frames_emitted: u64,
    pub bytes_received: u64,
    pub cc_discontinuities: u64,
}

pub struct UdpTsClient<T: WireTap = NoopTap> {
    config: UdpTsClientConfig,
    tap: T,
}

impl Default for UdpTsClient<NoopTap> {
    fn default() -> Self {
        Self::new(UdpTsClientConfig::default())
    }
}

impl UdpTsClient<NoopTap> {
    pub fn new(config: UdpTsClientConfig) -> Self {
        Self {
            config,
            tap: NoopTap,
        }
    }
}

impl<T: WireTap> UdpTsClient<T> {
    pub fn with_tap<T2: WireTap>(self, tap: T2) -> UdpTsClient<T2> {
        UdpTsClient {
            config: self.config,
            tap,
        }
    }

    pub async fn pull<S: FrameSink>(
        mut self,
        url: &Url,
        sink: &mut S,
        mut control_rx: Option<&mut mpsc::Receiver<ClientControl>>,
    ) -> MpegTsClientResult<UdpTsPullReport> {
        if self.config.payload_type > 127
            || self.config.rtp_reorder_capacity == 0
            || self.config.read_idle_timeout.is_zero()
            || self.config.demux.program_number == Some(0)
            || self.config.demux.max_pes_bytes == 0
            || self.config.demux.max_pes_packets == 0
            || self.config.demux.max_psi_section_bytes == 0
            || self.config.demux.max_total_buffered_bytes == 0
        {
            return Err(MpegTsClientError::InvalidConfig(
                "invalid UDP/RTP TS configuration (PT must be 0..=127, caps and timeout must be non-zero, program_number cannot be 0)",
            ));
        }
        let mode = match (url.scheme(), self.config.mode) {
            ("rtp", _) => UdpTsMode::RtpMp2t,
            ("udp", m) => m,
            _ => {
                return Err(MpegTsClientError::InvalidUrl(
                    "expected udp:// or rtp:// URL",
                ));
            }
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Err(MpegTsClientError::InvalidUrl(
                "UDP/RTP URL must not contain userinfo",
            ));
        }
        let host = url
            .host_str()
            .ok_or(MpegTsClientError::InvalidUrl("missing host"))?;
        let port = url
            .port()
            .ok_or(MpegTsClientError::InvalidUrl("missing port"))?;
        let bind_ip: IpAddr = host
            .trim_matches(|c| c == '[' || c == ']')
            .parse()
            .map_err(|_| {
                MpegTsClientError::InvalidUrl("UDP/RTP bind host must be an IP literal")
            })?;

        let socket = bind_udp_socket(bind_ip, port)?;
        let local_addr = socket.local_addr()?;

        let mut demux_cfg = self.config.demux;
        if matches!(
            self.config.session.delivery,
            media_core::delivery::DeliveryPolicy::Ordered { .. }
        ) {
            demux_cfg.cc_policy = CcDiscontinuityPolicy::Fail;
            demux_cfg.strict_eof = true;
        }
        let mut raw_demux = MpegTsTapDemuxEngine::new(demux_cfg);
        let mut rtp_bridge = RtpMp2tDemuxBridge::new(
            self.config.payload_type,
            self.config.rtp_reorder_capacity,
            self.config.rtp_gap_wait,
            demux_cfg,
        );
        let mut rtp_pkt_units: HashMap<u64, TapUnitId> = HashMap::new();
        let mut rtp_packets_seen = 0u64;
        let mut rtp_raw_inband: Vec<bool> = Vec::with_capacity(16);
        let mut rtp_raw_after_disc: Vec<bool> = Vec::with_capacity(16);
        let mut sequencer = TapSequencer::new();
        let mut active_mode = mode;
        let mut delivery = DeliveryDriver::new(sink, self.config.session.delivery, true)?;
        let mut buf = vec![0u8; 65_536];
        let mut batch = Vec::with_capacity(32);
        let mut datagrams_received = 0u64;
        let mut bytes_received = 0u64;
        let mut rtp_frames_emitted = 0u64;
        let mut last_video_track: Option<bool> = None;
        let idle = self.config.read_idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle;
        let session = &self.config.session;

        let read_body = async {
            loop {
                let maybe_rx = {
                    let recv = socket.recv_from(&mut buf);
                    tokio::pin!(recv);
                    let idle_sleep = sleep_until(idle_deadline);
                    tokio::pin!(idle_sleep);
                    let rtp_deadline = (active_mode == UdpTsMode::RtpMp2t)
                        .then(|| rtp_bridge.next_timeout())
                        .flatten()
                        .map(tokio::time::Instant::from_std);
                    loop {
                        tokio::select! {
                            result = delivery.progress() => {
                                if result? == DeliveryProgress::ConsumerClosed {
                                    return Ok(());
                                }
                            }
                            () = async {
                                match rtp_deadline {
                                    Some(deadline) => sleep_until(deadline).await,
                                    None => std::future::pending::<()>().await,
                                }
                            } => {
                                break None;
                            }
                            result = &mut recv => {
                                break Some(result?);
                            }
                            () = &mut idle_sleep => {
                                return Err(MpegTsClientError::ReadIdleTimeout(idle));
                            }
                        }
                    }
                };

                let now = Instant::now();
                batch.clear();

                let (decoded, after_disc_slice, pending_disc): (
                    MpegTsClientResult<()>,
                    &[bool],
                    bool,
                ) = match maybe_rx {
                    None => {
                        rtp_raw_inband.clear();
                        rtp_raw_after_disc.clear();
                        let res = bridge_err(rtp_bridge.poll_timeout_traced(now, |ev| {
                            record_trace_event(
                                ev,
                                now,
                                &mut sequencer,
                                &mut self.tap,
                                &mut rtp_pkt_units,
                                &mut rtp_packets_seen,
                                &mut rtp_frames_emitted,
                                &mut rtp_raw_inband,
                                &mut rtp_raw_after_disc,
                                &mut batch,
                            );
                        }));
                        if rtp_pkt_units.len() > 16_384 {
                            let cutoff = rtp_packets_seen.saturating_sub(8_192);
                            rtp_pkt_units.retain(|&seq, _| seq >= cutoff);
                        }
                        let disc = rtp_bridge.demux_mut().has_pending_discontinuity();
                        (res, &rtp_raw_after_disc, disc)
                    }
                    Some((len, peer)) => {
                        if len == 0 {
                            continue;
                        }
                        let data = &buf[..len];
                        if active_mode == UdpTsMode::Auto {
                            match detect_datagram_mode(data) {
                                Some(detected) => active_mode = detected,
                                None => continue,
                            }
                        }
                        match active_mode {
                            UdpTsMode::RawTs => {
                                if !len.is_multiple_of(TS_PACKET_LEN) || data[0] != TS_SYNC_BYTE {
                                    continue;
                                }
                                datagrams_received += 1;
                                bytes_received += len as u64;
                                idle_deadline = tokio::time::Instant::now() + idle;
                                let res = raw_demux.push_bytes_with_sequencer(
                                    data,
                                    now,
                                    &mut sequencer,
                                    &mut self.tap,
                                    &mut batch,
                                );
                                let disc = raw_demux.has_pending_discontinuity();
                                (res, raw_demux.last_batch_after_discontinuity(), disc)
                            }
                            UdpTsMode::RtpMp2t => {
                                // Ignore RTCP (PT 200..=206) and stray non-RTP datagrams without resetting idle timer.
                                if len < 12 || (data[0] >> 6) != 2 || (200..=206).contains(&data[1])
                                {
                                    continue;
                                }
                                let Ok(pkt) =
                                    RtpTrivialPacket::decode_exact(Bytes::copy_from_slice(data))
                                else {
                                    continue;
                                };
                                if pkt.header.payload_type() != self.config.payload_type {
                                    continue;
                                }
                                if let Some(locked) = rtp_bridge.locked_ssrc()
                                    && pkt.header.ssrc != locked
                                {
                                    continue;
                                }
                                datagrams_received += 1;
                                bytes_received += len as u64;
                                idle_deadline = tokio::time::Instant::now() + idle;
                                if T::ENABLED {
                                    let id = sequencer.next_unit_id();
                                    self.tap.on_event(
                                        now,
                                        TapEvent::TransportUnit {
                                            id,
                                            direction: TapDir::Rx,
                                            kind: TapTransportKind::Rtp {
                                                transport: RtpWireTransport::Udp {
                                                    local: local_addr,
                                                    remote: peer,
                                                },
                                                ssrc: pkt.header.ssrc,
                                                payload_type: pkt.header.payload_type(),
                                                seq: pkt.header.sequence_number,
                                                timestamp: pkt.header.timestamp,
                                                marker: pkt.header.marker,
                                                is_rtx: false,
                                            },
                                            payload: Bytes::copy_from_slice(data),
                                        },
                                    );
                                }
                                rtp_raw_inband.clear();
                                rtp_raw_after_disc.clear();
                                let res =
                                    bridge_err(rtp_bridge.push_packet_traced(pkt, now, |ev| {
                                        record_trace_event(
                                            ev,
                                            now,
                                            &mut sequencer,
                                            &mut self.tap,
                                            &mut rtp_pkt_units,
                                            &mut rtp_packets_seen,
                                            &mut rtp_frames_emitted,
                                            &mut rtp_raw_inband,
                                            &mut rtp_raw_after_disc,
                                            &mut batch,
                                        );
                                    }));
                                if rtp_pkt_units.len() > 16_384 {
                                    let cutoff = rtp_packets_seen.saturating_sub(8_192);
                                    rtp_pkt_units.retain(|&seq, _| seq >= cutoff);
                                }
                                let disc = rtp_bridge.demux_mut().has_pending_discontinuity();
                                (res, &rtp_raw_after_disc, disc)
                            }
                            UdpTsMode::Auto => unreachable!(),
                        }
                    }
                };

                let info = if active_mode == UdpTsMode::RtpMp2t {
                    rtp_bridge.demux().stream_info()
                } else {
                    raw_demux.stream_info()
                };
                if let Some(has_video) = info.map(|i| i.video_codec.is_some())
                    && last_video_track != Some(has_video)
                {
                    last_video_track = Some(has_video);
                    delivery.set_video_track(has_video);
                }

                let audio_only = last_video_track == Some(false);
                let offered = async {
                    for (idx, item) in batch.drain(..).enumerate() {
                        if !audio_only && after_disc_slice.get(idx).copied().unwrap_or(false) {
                            delivery.require_video_keyframe();
                        }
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
                if pending_disc && !audio_only {
                    delivery.require_video_keyframe();
                }
                if !settle_delivery("udpts.prefix", decoded, offered)? {
                    return Ok(());
                }
            }
        };

        let upstream = session.until_stopped(&mut control_rx, read_body).await;
        if matches!(upstream, Ok(None)) {
            let now = Instant::now();
            batch.clear();
            let eof_res: MpegTsClientResult<()> = if active_mode == UdpTsMode::RtpMp2t {
                rtp_raw_inband.clear();
                rtp_raw_after_disc.clear();
                rtp_bridge.finish_eof_traced(|ev| {
                    record_trace_event(
                        ev,
                        now,
                        &mut sequencer,
                        &mut self.tap,
                        &mut rtp_pkt_units,
                        &mut rtp_packets_seen,
                        &mut rtp_frames_emitted,
                        &mut rtp_raw_inband,
                        &mut rtp_raw_after_disc,
                        &mut batch,
                    );
                })?;
                Ok(())
            } else {
                raw_demux.finish_eof_with_sequencer(now, &mut sequencer, &mut self.tap, &mut batch)
            };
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
            let _ = settle_delivery("udpts.eof", eof_res, offered)?;
        } else {
            let drained = session
                .until_stopped(&mut control_rx, delivery.drain(false))
                .await;
            match settle_delivery("udpts.drain", upstream.map(drop), drained.map(drop)) {
                Err(MpegTsClientError::ClientUtils(ClientUtilsError::Cancelled))
                    if session.cancellation.is_cancelled() => {}
                result => result?,
            }
        }

        let (stream_info, packets_received, frames_emitted, cc_discontinuities) =
            if active_mode == UdpTsMode::RtpMp2t {
                (
                    rtp_bridge.demux().stream_info().cloned(),
                    rtp_bridge.ts_packets_received(),
                    rtp_frames_emitted,
                    rtp_bridge.demux().cc_discontinuities(),
                )
            } else {
                (
                    raw_demux.stream_info().cloned(),
                    raw_demux.packets_received(),
                    raw_demux.frames_emitted(),
                    raw_demux.cc_discontinuities(),
                )
            };

        Ok(UdpTsPullReport {
            local_addr,
            stream_info,
            datagrams_received,
            packets_received,
            frames_emitted,
            bytes_received,
            cc_discontinuities,
        })
    }
}

fn bridge_err(result: Result<(), rtp_adapter::mp2t::BridgeError>) -> MpegTsClientResult<()> {
    result?;
    Ok(())
}

fn detect_datagram_mode(data: &[u8]) -> Option<UdpTsMode> {
    if data.len() >= TS_PACKET_LEN
        && data.len().is_multiple_of(TS_PACKET_LEN)
        && data[0] == TS_SYNC_BYTE
    {
        return Some(UdpTsMode::RawTs);
    }
    if data.len() >= 12 + TS_PACKET_LEN && (data[0] >> 6) == 2 && !(200..=206).contains(&data[1]) {
        return Some(UdpTsMode::RtpMp2t);
    }
    None
}

fn bind_udp_socket(addr: IpAddr, port: u16) -> MpegTsClientResult<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_multicast() {
        sock.set_reuse_address(true)?;
    }
    let bind_addr = if addr.is_multicast() {
        match addr {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port),
        }
    } else {
        SocketAddr::new(addr, port)
    };
    sock.bind(&bind_addr.into())?;
    if addr.is_multicast() {
        match addr {
            IpAddr::V4(group) => sock.join_multicast_v4(&group, &Ipv4Addr::UNSPECIFIED)?,
            IpAddr::V6(group) => sock.join_multicast_v6(&group, 0)?,
        }
    }
    sock.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(sock.into())?)
}
