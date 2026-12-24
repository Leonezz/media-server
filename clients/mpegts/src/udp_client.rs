//! UDP raw MPEG-TS (unicast/multicast) and RFC 2250 `RTP/MP2T` pull client.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    time::{Duration, Instant},
};

use client_utils::{
    errors::ClientUtilsError,
    sink::{
        ClientControl, DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame,
        SessionOptions, settle_delivery,
    },
    tap::{NoopTap, RtpWireTransport, TapDir, TapEvent, TapSequencer, TapTransportKind, WireTap},
};
use mpegts_adapter::{CcDiscontinuityPolicy, MpegTsDemuxConfig, MpegTsStreamInfo};
use mpegts_formats::{TS_PACKET_LEN, TS_SYNC_BYTE};
use rtp_adapter::mp2t::RtpMp2tDemuxBridge;
use rtp_formats::{codec::mp2t::MP2T_STATIC_PT, packet::RtpTrivialPacket};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::{net::UdpSocket, sync::mpsc, time::timeout};
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::WireDecode;

use crate::{
    engine::MpegTsTapDemuxEngine,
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
        let mode = match (url.scheme(), self.config.mode) {
            ("rtp", _) => UdpTsMode::RtpMp2t,
            ("udp", m) => m,
            _ => {
                return Err(MpegTsClientError::InvalidUrl(
                    "expected udp:// or rtp:// URL",
                ));
            }
        };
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
        }
        let mut raw_demux = MpegTsTapDemuxEngine::new(demux_cfg);
        let mut rtp_bridge = RtpMp2tDemuxBridge::new(
            self.config.payload_type,
            self.config.rtp_reorder_capacity,
            self.config.rtp_gap_wait,
            demux_cfg,
        );
        let mut sequencer = TapSequencer::new();
        let mut active_mode = mode;
        let mut delivery = DeliveryDriver::new(sink, self.config.session.delivery, true)?;
        let mut buf = vec![0u8; 65_536];
        let mut batch = Vec::with_capacity(32);
        let mut media_frames = Vec::with_capacity(16);
        let mut datagrams_received = 0u64;
        let mut bytes_received = 0u64;
        let mut rtp_frames_emitted = 0u64;
        let mut video_announced = false;
        let idle = self.config.read_idle_timeout;
        let session = &self.config.session;

        let read_body = async {
            loop {
                let (len, peer) = {
                    let read = timeout(idle, socket.recv_from(&mut buf));
                    tokio::pin!(read);
                    loop {
                        tokio::select! {
                            result = delivery.progress() => {
                                if result? == DeliveryProgress::ConsumerClosed {
                                    return Ok(());
                                }
                            }
                            result = &mut read => {
                                break result.map_err(|_| MpegTsClientError::ReadIdleTimeout(idle))??;
                            }
                        }
                    }
                };
                if len == 0 {
                    continue;
                }
                datagrams_received += 1;
                bytes_received += len as u64;
                let data = &buf[..len];
                let now = Instant::now();

                if active_mode == UdpTsMode::Auto {
                    active_mode = detect_datagram_mode(data)?;
                }

                batch.clear();
                let decoded: MpegTsClientResult<()> = match active_mode {
                    UdpTsMode::RawTs => {
                        if !len.is_multiple_of(TS_PACKET_LEN) || data[0] != TS_SYNC_BYTE {
                            return Err(MpegTsClientError::InvalidDatagram(len));
                        }
                        raw_demux.push_bytes_with_sequencer(
                            data,
                            now,
                            &mut sequencer,
                            &mut self.tap,
                            &mut batch,
                        )
                    }
                    UdpTsMode::RtpMp2t => {
                        let raw_bytes = Bytes::copy_from_slice(data);
                        let pkt = RtpTrivialPacket::decode_exact(raw_bytes)?;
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
                        media_frames.clear();
                        let res = rtp_bridge
                            .push_packet(pkt, now, &mut media_frames)
                            .map_err(MpegTsClientError::from);
                        for frame in media_frames.drain(..) {
                            let frame_seq = sequencer.next_frame_seq();
                            rtp_frames_emitted += 1;
                            batch.push(SequencedMediaFrame {
                                frame_seq,
                                received_at: now,
                                frame,
                            });
                        }
                        res
                    }
                    UdpTsMode::Auto => unreachable!(),
                };

                if !video_announced {
                    let info = if active_mode == UdpTsMode::RtpMp2t {
                        rtp_bridge.demux().stream_info()
                    } else {
                        raw_demux.stream_info()
                    };
                    if let Some(info) = info {
                        video_announced = true;
                        delivery.set_video_track(info.video_codec.is_some());
                    }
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
                if !settle_delivery("udpts.prefix", decoded, offered)? {
                    return Ok(());
                }
            }
        };

        let upstream = session.until_stopped(&mut control_rx, read_body).await;
        if !matches!(upstream, Ok(None)) {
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
                    datagrams_received,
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

fn detect_datagram_mode(data: &[u8]) -> MpegTsClientResult<UdpTsMode> {
    if data.len() >= TS_PACKET_LEN
        && data.len().is_multiple_of(TS_PACKET_LEN)
        && data[0] == TS_SYNC_BYTE
    {
        return Ok(UdpTsMode::RawTs);
    }
    if data.len() >= 12 + TS_PACKET_LEN && (data[0] >> 6) == 2 {
        return Ok(UdpTsMode::RtpMp2t);
    }
    Err(MpegTsClientError::InvalidDatagram(data.len()))
}

fn bind_udp_socket(addr: IpAddr, port: u16) -> MpegTsClientResult<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    sock.set_reuse_address(true)?;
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
