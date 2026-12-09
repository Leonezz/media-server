//! Pure Sans-I/O RTSP 1.0 client state machine (`RtspClientEngine`) supporting both
//! Pull (`OPTIONS -> DESCRIBE -> SETUP -> PLAY`) and Push (`OPTIONS -> ANNOUNCE -> SETUP -> RECORD`)
//! over TCP Interleaved (`$channel`) and UDP Unicast (`RTP/AVP`), with automatic `401 Unauthorized`
//! Basic/Digest retry, periodic RTCP `SR`/`RR` + RTSP session keepalive, and zero-cost [`WireTap`]
//! multi-packet [`TapQosEvent::FrameLineage`] correlation.

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::{
    auth::{ClientAuth, WwwAuthenticateChallenge},
    sink::SequencedMediaFrame,
    tap::{
        RtpWireTransport, TapDir, TapEvent, TapQosEvent, TapSequencer, TapSignalingEvent,
        TapTransportKind, TapUnitId, WireTap,
    },
};
use iana_formats::media_types::MIME_APPLICATION_SDP;
use rtp_adapter::engine::{RtpEgressTrackEngine, RtpIngestOutput, RtpIngestTrackEngine};
use rtp_formats::{
    packet::RtpTrivialPacket,
    rtcp::{RtcpPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{clock::ClockAnchor, mux::RtpFeedbackEvent, track_engine::RtpTrackEngine};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed,
    consts::{methods::RtspMethod, status::RtspStatus, version::RtspVersion},
    header::{
        RtspHeader,
        transport::{TransportCast, TransportHeader, TransportMode, TransportProtocol},
    },
    interleaved::RtspInterleavedPacket,
    request::RtspRequest,
    response::RtspResponse,
};
use sdp_formats::session::SDPMediaType;
use smallvec::SmallVec;
use stream_center::gop::MediaFrame;
use tokio_util::{
    bytes::{Buf, Bytes, BytesMut},
    codec::{Decoder, Encoder},
};
use url::Url;
use wire_codec::{WireEncode, WireFrame};

use crate::{
    errors::{RtspClientError, RtspClientResult},
    sdp::{
        RtspPresentationPlan, RtspPublishTracks, RtspTrackDescriptor, build_announce_presentation,
        parse_describe_presentation,
    },
    url::RtspTargetUrl,
};

pub const DEFAULT_RTSP_CLIENT_USER_AGENT: &str = "yams-rtsp-client/0.1";
const DEFAULT_RTP_MTU: usize = 1400;
const DEFAULT_INGEST_REORDER_CAP: usize = 200;
const DEFAULT_INGEST_MAX_GAP_WAIT: Duration = Duration::from_millis(120);
const DEFAULT_SESSION_TIMEOUT_SECS: u64 = 60;
const MIN_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
const LINEAGE_TIMESTAMP_RING_CAP: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtspTransportPreference {
    /// Multiplex RTP/RTCP over the RTSP TCP/TLS connection using `$channel + u16_be_len` framing.
    #[default]
    TcpInterleaved,
    /// Use dedicated per-track even/odd UDP unicast RTP + RTCP socket pairs.
    UdpUnicast,
    /// Try UDP unicast first; automatically fall back to TCP Interleaved on `461 Unsupported Transport`
    /// or UDP media arrival timeout.
    UdpWithTcpFallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtspNegotiatedTransport {
    TcpInterleaved {
        rtp_channel: u8,
        rtcp_channel: u8,
    },
    UdpUnicast {
        local_rtp: SocketAddr,
        local_rtcp: SocketAddr,
        remote_rtp: SocketAddr,
        remote_rtcp: SocketAddr,
    },
}

#[derive(Debug, Clone)]
pub struct RtspClientEngineConfig {
    pub user_agent: String,
    pub transport: RtspTransportPreference,
    pub send_options: bool,
    pub rtp_mtu: usize,
    pub reorder_capacity: usize,
    pub max_gap_wait: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub auth: Option<ClientAuth>,
    /// Deterministic base SSRC seed (`track_ssrc = base_ssrc.wrapping_add(track_idx as u32)`).
    pub base_local_ssrc: u32,
}

impl Default for RtspClientEngineConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_RTSP_CLIENT_USER_AGENT.to_owned(),
            transport: RtspTransportPreference::TcpInterleaved,
            send_options: true,
            rtp_mtu: DEFAULT_RTP_MTU,
            reorder_capacity: DEFAULT_INGEST_REORDER_CAP,
            max_gap_wait: DEFAULT_INGEST_MAX_GAP_WAIT,
            read_timeout: Duration::from_secs(20),
            write_timeout: Duration::from_secs(15),
            auth: None,
            base_local_ssrc: 0x5941_4D53,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspClientPhase {
    Init,
    WaitingOptions,
    WaitingDescribe,
    WaitingAnnounce,
    WaitingUdpPorts { track_index: usize },
    WaitingSetup { track_index: usize },
    WaitingPlay,
    Playing,
    WaitingRecord,
    Recording,
    WaitingTeardown,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspClientTimeout {
    ReadIdle,
    WriteStall,
}

#[derive(Debug, Clone)]
pub struct RtspUdpOutbound {
    pub track_index: usize,
    pub is_rtcp: bool,
    pub remote_addr: SocketAddr,
    pub payload: Bytes,
}

#[derive(Debug)]
pub enum RtspClientEvent {
    /// Engine requires a bound local `(rtp_addr, rtcp_addr)` UDP socket pair before sending `SETUP`
    /// for `track_index`. Caller must invoke [`RtspClientEngine::provide_udp_ports`].
    NeedUdpPorts { track_index: usize },
    /// Server rejected UDP `SETUP` with `461 Unsupported Transport` under `UdpWithTcpFallback`;
    /// engine automatically switched to TCP Interleaved.
    UdpFallbackToTcp { track_index: usize },
    /// Track `SETUP` succeeded with the negotiated TCP interleaved or UDP unicast transport.
    TrackSetupCompleted {
        track_index: usize,
        media_type: SDPMediaType,
        encoding_name: String,
        transport: RtspNegotiatedTransport,
    },
    /// Pull (`PLAY`) dialog completed and media reception is active.
    PlayStarted {
        session_id: Option<String>,
        tracks_count: usize,
    },
    /// Push (`RECORD`) dialog completed and media transmission is active.
    PublishStarted {
        session_id: Option<String>,
        tracks_count: usize,
    },
    /// Assembled inbound [`SequencedMediaFrame`] ready for the consumer [`client_utils::sink::MediaSink`].
    MediaFrame(SequencedMediaFrame),
    /// Downstream RTSP server sent an RTCP `PLI` or `FIR` requesting an immediate video keyframe.
    KeyFrameRequested,
    /// Graceful `TEARDOWN` exchange completed.
    TeardownCompleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogRole {
    Play,
    Publish,
}

#[derive(Debug, Clone)]
struct PendingRequestSpec {
    cseq: u32,
    method: RtspMethod,
    uri: Url,
    extra_headers: Vec<(RtspHeader, String)>,
    body: Option<String>,
    auth_retried: bool,
}

enum ClientTrackPipeline {
    Ingest(Box<RtpIngestTrackEngine>),
    Egress(RtpEgressTrackEngine),
}

type LineagePackets = SmallVec<[(u16, TapUnitId); 4]>;

/// Bounded per-track FIFO ring mapping `rtp_timestamp -> [(seq, TapUnitId)]` when `WireTap::ENABLED`.
#[derive(Debug, Default)]
struct TrackLineageRing {
    entries: VecDeque<(u32, LineagePackets)>,
}

impl TrackLineageRing {
    fn record(&mut self, rtp_ts: u32, seq: u16, unit_id: TapUnitId) {
        if let Some((_, list)) = self.entries.iter_mut().find(|(ts, _)| *ts == rtp_ts) {
            if !list.iter().any(|(s, _)| *s == seq) {
                list.push((seq, unit_id));
            }
            return;
        }
        if self.entries.len() >= LINEAGE_TIMESTAMP_RING_CAP {
            self.entries.pop_front();
        }
        let mut list = SmallVec::new();
        list.push((seq, unit_id));
        self.entries.push_back((rtp_ts, list));
    }

    fn resolve(&self, rtp_ts: u32) -> (SmallVec<[TapUnitId; 4]>, u16) {
        let Some((_, raw_list)) = self.entries.iter().find(|(ts, _)| *ts == rtp_ts) else {
            return (SmallVec::new(), 0);
        };
        if raw_list.len() <= 1 {
            let units = raw_list.iter().map(|(_, id)| *id).collect();
            return (units, 0);
        }
        let mut sorted = raw_list.clone();
        let anchor_seq = sorted[0].0;
        sorted.sort_by_key(|(seq, _)| seq.wrapping_sub(anchor_seq) as i16);

        let mut missing_fragments = 0u16;
        for pair in sorted.windows(2) {
            let gap = pair[1].0.wrapping_sub(pair[0].0).saturating_sub(1);
            if gap < 0x8000 {
                missing_fragments = missing_fragments.saturating_add(gap);
            }
        }
        let units = sorted.into_iter().map(|(_, id)| id).collect();
        (units, missing_fragments)
    }
}

struct ClientTrackState {
    descriptor: RtspTrackDescriptor,
    transport: RtspNegotiatedTransport,
    rtp_engine: RtpTrackEngine,
    pipeline: ClientTrackPipeline,
    remote_ssrc: Option<u32>,
    highest_rx_seq: Option<u16>,
    lineage: TrackLineageRing,
}

impl ClientTrackState {
    fn wire_transport(&self, is_rtcp: bool) -> RtpWireTransport {
        match self.transport {
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            } => RtpWireTransport::TcpInterleaved {
                channel: if is_rtcp { rtcp_channel } else { rtp_channel },
            },
            RtspNegotiatedTransport::UdpUnicast {
                local_rtp,
                local_rtcp,
                remote_rtp,
                remote_rtcp,
            } => {
                if is_rtcp {
                    RtpWireTransport::Udp {
                        local: local_rtcp,
                        remote: remote_rtcp,
                    }
                } else {
                    RtpWireTransport::Udp {
                        local: local_rtp,
                        remote: remote_rtp,
                    }
                }
            }
        }
    }
}

pub struct RtspClientEngine {
    target: RtspTargetUrl,
    peer_ip: IpAddr,
    role: DialogRole,
    config: RtspClientEngineConfig,
    anchor: ClockAnchor,
    codec: RtspMessageFramed,
    in_buf: BytesMut,
    out_buf: BytesMut,
    udp_out: VecDeque<RtspUdpOutbound>,
    events: VecDeque<RtspClientEvent>,
    phase: RtspClientPhase,
    use_udp: bool,
    next_cseq: u32,
    in_flight: Option<PendingRequestSpec>,
    pending_keepalive: Option<PendingRequestSpec>,
    auth: Option<ClientAuth>,
    cached_challenge: Option<WwwAuthenticateChallenge>,
    digest_nc: u32,
    server_methods: Vec<RtspMethod>,
    presentation: Option<RtspPresentationPlan>,
    staged_udp_ports: HashMap<usize, (SocketAddr, SocketAddr)>,
    session_id: Option<String>,
    session_timeout: Duration,
    keepalive_deadline: Option<Instant>,
    tracks: Vec<ClientTrackState>,
    interleaved_channels: HashMap<u8, (usize, bool)>,
    tap_seq: TapSequencer,
    last_rx_at: Instant,
    pending_write_since: Option<Instant>,
    total_rx_bytes: u64,
    total_tx_bytes: u64,
    frames_received: u64,
    frames_published: u64,
    rtp_packets_received: u64,
    rtp_packets_sent: u64,
}

impl std::fmt::Debug for RtspClientEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspClientEngine")
            .field("phase", &self.phase)
            .field("role", &self.role)
            .field("session_id", &self.session_id)
            .field("tracks", &self.tracks.len())
            .field("use_udp", &self.use_udp)
            .finish()
    }
}

impl RtspClientEngine {
    /// Construct a new Pull (`DESCRIBE -> SETUP -> PLAY`) Sans-I/O client engine.
    pub fn new_play(
        target: RtspTargetUrl,
        peer_ip: IpAddr,
        config: RtspClientEngineConfig,
        anchor: ClockAnchor,
        now: Instant,
    ) -> Self {
        Self::new_inner(target, peer_ip, DialogRole::Play, None, config, anchor, now)
    }

    /// Construct a new Push (`ANNOUNCE -> SETUP;mode=RECORD -> RECORD`) Sans-I/O client engine.
    pub fn new_publish(
        target: RtspTargetUrl,
        peer_ip: IpAddr,
        publish_tracks: &RtspPublishTracks,
        config: RtspClientEngineConfig,
        anchor: ClockAnchor,
        now: Instant,
    ) -> RtspClientResult<Self> {
        let plan = build_announce_presentation(&target.request_uri, publish_tracks)?;
        Ok(Self::new_inner(
            target,
            peer_ip,
            DialogRole::Publish,
            Some(plan),
            config,
            anchor,
            now,
        ))
    }

    fn new_inner(
        target: RtspTargetUrl,
        peer_ip: IpAddr,
        role: DialogRole,
        presentation: Option<RtspPresentationPlan>,
        config: RtspClientEngineConfig,
        anchor: ClockAnchor,
        now: Instant,
    ) -> Self {
        let auth = config.auth.clone().or_else(|| {
            target
                .url_credentials
                .as_ref()
                .map(|(u, p)| ClientAuth::UsernamePassword {
                    username: u.clone(),
                    password: p.clone(),
                })
        });
        let use_udp = matches!(
            config.transport,
            RtspTransportPreference::UdpUnicast | RtspTransportPreference::UdpWithTcpFallback
        );
        Self {
            target,
            peer_ip,
            role,
            config,
            anchor,
            codec: RtspMessageFramed,
            in_buf: BytesMut::with_capacity(16 * 1024),
            out_buf: BytesMut::with_capacity(16 * 1024),
            udp_out: VecDeque::new(),
            events: VecDeque::new(),
            phase: RtspClientPhase::Init,
            use_udp,
            next_cseq: 1,
            in_flight: None,
            pending_keepalive: None,
            auth,
            cached_challenge: None,
            digest_nc: 0,
            server_methods: Vec::new(),
            presentation,
            staged_udp_ports: HashMap::new(),
            session_id: None,
            session_timeout: Duration::from_secs(DEFAULT_SESSION_TIMEOUT_SECS),
            keepalive_deadline: None,
            tracks: Vec::new(),
            interleaved_channels: HashMap::new(),
            tap_seq: TapSequencer::new(),
            last_rx_at: now,
            pending_write_since: None,
            total_rx_bytes: 0,
            total_tx_bytes: 0,
            frames_received: 0,
            frames_published: 0,
            rtp_packets_received: 0,
            rtp_packets_sent: 0,
        }
    }

    #[inline]
    pub fn phase(&self) -> RtspClientPhase {
        self.phase
    }

    #[inline]
    pub fn is_playing(&self) -> bool {
        self.phase == RtspClientPhase::Playing
    }

    #[inline]
    pub fn is_recording(&self) -> bool {
        self.phase == RtspClientPhase::Recording
    }

    #[inline]
    pub fn is_using_udp(&self) -> bool {
        self.use_udp
    }

    #[inline]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    #[inline]
    pub fn presentation(&self) -> Option<&RtspPresentationPlan> {
        self.presentation.as_ref()
    }

    #[inline]
    pub fn out_buf(&self) -> &[u8] {
        &self.out_buf
    }

    #[inline]
    pub fn has_pending_outbound(&self) -> bool {
        !self.out_buf.is_empty()
    }

    #[inline]
    pub fn on_outbound_written(&mut self, now: Instant, n: usize) {
        let consumed = n.min(self.out_buf.len());
        self.out_buf.advance(consumed);
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(consumed as u64);
        if self.out_buf.is_empty() {
            self.pending_write_since = None;
        } else {
            self.pending_write_since = Some(now);
        }
    }

    #[inline]
    pub fn pop_outbound_udp(&mut self) -> Option<RtspUdpOutbound> {
        let pkt = self.udp_out.pop_front()?;
        self.total_tx_bytes = self.total_tx_bytes.saturating_add(pkt.payload.len() as u64);
        Some(pkt)
    }

    #[inline]
    pub fn has_pending_udp(&self) -> bool {
        !self.udp_out.is_empty()
    }

    #[inline]
    pub fn feed_inbound(&mut self, now: Instant, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.last_rx_at = now;
            self.total_rx_bytes = self.total_rx_bytes.saturating_add(bytes.len() as u64);
            self.in_buf.extend_from_slice(bytes);
        }
    }

    #[inline]
    pub fn frames_received(&self) -> u64 {
        self.frames_received
    }

    #[inline]
    pub fn frames_published(&self) -> u64 {
        self.frames_published
    }

    #[inline]
    pub fn rtp_packets_received(&self) -> u64 {
        self.rtp_packets_received
    }

    #[inline]
    pub fn rtp_packets_sent(&self) -> u64 {
        self.rtp_packets_sent
    }

    #[inline]
    pub fn total_rx_bytes(&self) -> u64 {
        self.total_rx_bytes
    }

    #[inline]
    pub fn total_tx_bytes(&self) -> u64 {
        self.total_tx_bytes
    }

    /// Supply bound local `(rtp_addr, rtcp_addr)` sockets for `track_index` after receiving
    /// [`RtspClientEvent::NeedUdpPorts`], immediately issuing the `SETUP` request.
    pub fn provide_udp_ports<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        local_addrs: (SocketAddr, SocketAddr),
        tap: &mut T,
    ) -> RtspClientResult<()> {
        self.staged_udp_ports.insert(track_index, local_addrs);
        if self.phase == (RtspClientPhase::WaitingUdpPorts { track_index }) {
            self.begin_track_setup(now, track_index, tap)?;
        }
        Ok(())
    }

    /// Return the next monotonic timer deadline across RTCP `SR`/`RR`, ingest sequence-gap watchdogs,
    /// RTSP session keepalive, and read/write stall watchdogs.
    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.phase == RtspClientPhase::Closed {
            return None;
        }
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(t),
                None => t,
            });
        };

        for track in &self.tracks {
            consider(track.rtp_engine.poll_timeout());
            if let ClientTrackPipeline::Ingest(ref ingest) = track.pipeline
                && let Some(wd) = ingest.poll_timeout()
            {
                consider(wd);
            }
        }
        if let Some(ka) = self.keepalive_deadline {
            consider(ka);
        }
        if self.phase != RtspClientPhase::Recording {
            consider(self.last_rx_at + self.config.read_timeout);
        }
        if let Some(since) = self.pending_write_since {
            consider(since + self.config.write_timeout);
        }
        earliest
    }

    /// Advance all periodic RTCP, sequence-gap watchdog, session keepalive, and idle/stall timers due at `now`.
    pub fn handle_timeout<T: WireTap>(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
        tap: &mut T,
    ) -> RtspClientResult<Option<RtspClientTimeout>> {
        if self.phase == RtspClientPhase::Closed {
            return Ok(None);
        }

        if let Some(since) = self.pending_write_since
            && now.saturating_duration_since(since) >= self.config.write_timeout
        {
            return Ok(Some(RtspClientTimeout::WriteStall));
        }
        if self.phase != RtspClientPhase::Recording
            && now.saturating_duration_since(self.last_rx_at) >= self.config.read_timeout
        {
            return Ok(Some(RtspClientTimeout::ReadIdle));
        }

        for idx in 0..self.tracks.len() {
            if let Some(compound) = self.tracks[idx]
                .rtp_engine
                .poll_rtcp(now, rtcp_jitter_factor)?
            {
                let raw = compound.encode_to_bytes()?;
                self.enqueue_track_packet(now, idx, true, None, raw, tap)?;
            }

            let flushed = match self.tracks[idx].pipeline {
                ClientTrackPipeline::Ingest(ref mut ingest) => Some(ingest.poll_watchdog(now)?),
                ClientTrackPipeline::Egress(_) => None,
            };
            if let Some(out) = flushed
                && !out.frames.is_empty()
            {
                self.emit_ingested_frames(now, idx, out, tap);
            }
        }

        if matches!(
            self.phase,
            RtspClientPhase::Playing | RtspClientPhase::Recording
        ) && let Some(ka_deadline) = self.keepalive_deadline
            && now >= ka_deadline
        {
            self.keepalive_deadline = Some(now + self.keepalive_interval());
            if self.pending_keepalive.is_none() {
                self.send_keepalive(now, tap)?;
            }
        }

        Ok(None)
    }

    /// Process an inbound UDP RTP or RTCP datagram received on `track_index`.
    pub fn handle_udp_datagram<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        data: &[u8],
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        self.last_rx_at = now;
        self.total_rx_bytes = self.total_rx_bytes.saturating_add(data.len() as u64);
        let payload = Bytes::copy_from_slice(data);
        self.process_inbound_track_packet(now, track_index, is_rtcp, payload, tap)
    }

    /// Send an immediate RTCP `PLI` compound packet on all active inbound `Play` video tracks.
    pub fn request_keyframe<T: WireTap>(
        &mut self,
        now: Instant,
        rtcp_jitter_factor: f64,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        for idx in 0..self.tracks.len() {
            if !matches!(self.tracks[idx].pipeline, ClientTrackPipeline::Ingest(_))
                || !matches!(self.tracks[idx].descriptor.media_type, SDPMediaType::Video)
            {
                continue;
            }
            let Some(remote_ssrc) = self.tracks[idx].remote_ssrc else {
                continue;
            };
            let pli = self.tracks[idx].rtp_engine.build_pli(remote_ssrc);
            if T::ENABLED {
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::Feedback {
                        kind: "PLI",
                        direction: TapDir::Tx,
                        detail: format!("media_ssrc={remote_ssrc:#010x}"),
                    }),
                );
            }
            let compound = self.tracks[idx].rtp_engine.build_rtcp_report(
                now,
                rtcp_jitter_factor,
                vec![RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli))],
            )?;
            let raw = compound.encode_to_bytes()?;
            self.enqueue_track_packet(now, idx, true, None, raw, tap)?;
        }
        Ok(())
    }

    /// Packetize and queue an outbound [`MediaFrame`] in `Recording` mode, recording multi-packet
    /// [`TapQosEvent::FrameLineage`] when `T::ENABLED`.
    pub fn push_media_frame<T: WireTap>(
        &mut self,
        now: Instant,
        frame: MediaFrame,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.phase != RtspClientPhase::Recording {
            return Err(RtspClientError::Protocol(format!(
                "cannot push media frame while in phase {:?}",
                self.phase
            )));
        }

        let is_video = frame.is_video();
        let is_audio = frame.is_audio();
        if !is_video && !is_audio {
            return Ok(());
        }

        let Some(track_idx) = self.tracks.iter().position(|t| {
            matches!(t.pipeline, ClientTrackPipeline::Egress(_))
                && ((is_video && matches!(t.descriptor.media_type, SDPMediaType::Video))
                    || (is_audio && matches!(t.descriptor.media_type, SDPMediaType::Audio)))
        }) else {
            return Ok(());
        };

        let is_keyframe = frame.is_video_key_frame();
        let is_coded = matches!(&frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. });
        let packets = match self.tracks[track_idx].pipeline {
            ClientTrackPipeline::Egress(ref mut egress) => egress.packetize_frame(frame)?,
            ClientTrackPipeline::Ingest(_) => return Ok(()),
        };
        if packets.is_empty() {
            return Ok(());
        }

        let mut frame_units: SmallVec<[TapUnitId; 4]> = SmallVec::new();
        for pkt in packets {
            self.tracks[track_idx].rtp_engine.on_outbound_rtp(now, &pkt);
            let raw = pkt.encode_to_bytes()?;
            let unit_id =
                self.enqueue_track_packet(now, track_idx, false, Some(&pkt.header), raw, tap)?;
            if T::ENABLED
                && let Some(id) = unit_id
            {
                frame_units.push(id);
            }
            self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
        }

        if is_coded {
            self.frames_published = self.frames_published.saturating_add(1);
        }
        if T::ENABLED && !frame_units.is_empty() {
            let frame_seq = self.tap_seq.next_frame_seq();
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units: frame_units,
                    missing_fragments: 0,
                    is_keyframe,
                }),
            );
        }
        Ok(())
    }

    /// Gracefully tear down the RTSP session, sending RTCP `BYE` on all active tracks followed by
    /// RTSP `TEARDOWN`.
    pub fn initiate_teardown<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if matches!(
            self.phase,
            RtspClientPhase::WaitingTeardown | RtspClientPhase::Closed
        ) {
            return Ok(());
        }

        for idx in 0..self.tracks.len() {
            if let Ok(bye_compound) = self.tracks[idx]
                .rtp_engine
                .build_bye(now, Some("client teardown".to_owned()))
                && let Ok(raw) = bye_compound.encode_to_bytes()
            {
                let _ = self.enqueue_track_packet(now, idx, true, None, raw, tap);
            }
        }

        if self.session_id.is_none() {
            self.phase = RtspClientPhase::Closed;
            return Ok(());
        }

        let teardown_uri = self
            .presentation
            .as_ref()
            .map(|p| p.aggregate_url.clone())
            .unwrap_or_else(|| self.target.request_uri.clone());
        self.keepalive_deadline = None;
        self.pending_keepalive = None;
        self.phase = RtspClientPhase::WaitingTeardown;
        self.issue_request(
            now,
            RtspMethod::TearDown,
            teardown_uri,
            Vec::new(),
            None,
            false,
            tap,
        )
    }

    /// Step the Sans-I/O RTSP framing & state machine, returning the next ready [`RtspClientEvent`].
    pub fn step<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtspClientResult<Option<RtspClientEvent>> {
        loop {
            if let Some(ev) = self.events.pop_front() {
                return Ok(Some(ev));
            }

            if self.phase == RtspClientPhase::Init {
                self.start_dialog(now, tap)?;
                continue;
            }

            if self.phase == RtspClientPhase::Closed || self.in_buf.is_empty() {
                return Ok(None);
            }

            let raw_control_slice = if T::ENABLED && self.in_buf[0] != b'$' {
                match RtspMessage::peek_frame_len(&self.in_buf)? {
                    Some(frame_len) => Some(Bytes::copy_from_slice(&self.in_buf[..frame_len])),
                    None => return Ok(None),
                }
            } else {
                None
            };

            let Some(msg) = self.codec.decode(&mut self.in_buf)? else {
                return Ok(None);
            };

            match msg {
                RtspMessage::Interleaved(interleaved) => {
                    let Some(&(track_index, is_rtcp)) =
                        self.interleaved_channels.get(&interleaved.channel_id)
                    else {
                        tracing::debug!(
                            "ignoring interleaved packet on unmapped channel {}",
                            interleaved.channel_id
                        );
                        continue;
                    };
                    self.process_inbound_track_packet(
                        now,
                        track_index,
                        is_rtcp,
                        interleaved.payload,
                        tap,
                    )?;
                }
                RtspMessage::Response(response) => {
                    if T::ENABLED {
                        let raw_bytes = match raw_control_slice {
                            Some(b) => b,
                            None => response.encode_to_bytes()?,
                        };
                        let summary = format!(
                            "{} (CSeq={})",
                            response.status(),
                            response
                                .headers()
                                .cseq()
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| "?".to_owned())
                        );
                        tap.on_event(
                            now,
                            TapEvent::Signaling(TapSignalingEvent::RtspControl {
                                direction: TapDir::Rx,
                                summary,
                                raw_bytes,
                            }),
                        );
                    }
                    self.handle_response(now, response, tap)?;
                }
                RtspMessage::Request(request) => {
                    if T::ENABLED {
                        let raw_bytes = match raw_control_slice {
                            Some(b) => b,
                            None => request.encode_to_bytes()?,
                        };
                        tap.on_event(
                            now,
                            TapEvent::Signaling(TapSignalingEvent::RtspControl {
                                direction: TapDir::Rx,
                                summary: format!("{} {}", request.method(), request.uri()),
                                raw_bytes,
                            }),
                        );
                    }
                    self.reply_server_request(now, &request, tap)?;
                }
            }
        }
    }

    fn start_dialog<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        if self.config.send_options {
            self.phase = RtspClientPhase::WaitingOptions;
            let uri = self.target.request_uri.clone();
            return self.issue_request(now, RtspMethod::Options, uri, Vec::new(), None, false, tap);
        }
        self.advance_after_options(now, tap)
    }

    fn advance_after_options<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        match self.role {
            DialogRole::Play => {
                self.phase = RtspClientPhase::WaitingDescribe;
                let uri = self.target.request_uri.clone();
                self.issue_request(
                    now,
                    RtspMethod::Describe,
                    uri,
                    vec![(RtspHeader::Accept, MIME_APPLICATION_SDP.to_owned())],
                    None,
                    false,
                    tap,
                )
            }
            DialogRole::Publish => {
                let sdp_text = self
                    .presentation
                    .as_ref()
                    .ok_or(RtspClientError::NoSupportedMediaTracks)?
                    .sdp_text
                    .clone();
                if T::ENABLED {
                    tap.on_event(
                        now,
                        TapEvent::Signaling(TapSignalingEvent::Sdp {
                            kind: "announce",
                            direction: TapDir::Tx,
                            sdp_text: Arc::from(sdp_text.as_str()),
                        }),
                    );
                }
                self.phase = RtspClientPhase::WaitingAnnounce;
                let uri = self.target.request_uri.clone();
                self.issue_request(
                    now,
                    RtspMethod::Announce,
                    uri,
                    vec![(RtspHeader::ContentType, MIME_APPLICATION_SDP.to_owned())],
                    Some(sdp_text),
                    false,
                    tap,
                )
            }
        }
    }

    fn begin_track_setup<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let tracks_len = self
            .presentation
            .as_ref()
            .map(|p| p.tracks.len())
            .unwrap_or(0);
        if track_index >= tracks_len {
            return match self.role {
                DialogRole::Play => self.send_play(now, tap),
                DialogRole::Publish => self.send_record(now, tap),
            };
        }

        if self.use_udp && !self.staged_udp_ports.contains_key(&track_index) {
            self.phase = RtspClientPhase::WaitingUdpPorts { track_index };
            self.events
                .push_back(RtspClientEvent::NeedUdpPorts { track_index });
            return Ok(());
        }

        let setup_url = self.presentation.as_ref().unwrap().tracks[track_index]
            .setup_url
            .clone();
        let mut transport = TransportHeader {
            cast: Some(TransportCast::Unicast),
            ..Default::default()
        };
        if self.use_udp {
            let (local_rtp, local_rtcp) = self.staged_udp_ports[&track_index];
            transport.profile = Some(TransportProtocol::RtpAvpUdp);
            transport.client_port = Some((local_rtp.port(), local_rtcp.port()));
        } else {
            let rtp_ch = (track_index as u8).saturating_mul(2);
            let rtcp_ch = rtp_ch.saturating_add(1);
            transport.profile = Some(TransportProtocol::RtpAvpTcp);
            transport.interleaved = Some((rtp_ch, rtcp_ch));
        }
        if self.role == DialogRole::Publish {
            transport.mode.push(TransportMode::Record);
        }

        self.phase = RtspClientPhase::WaitingSetup { track_index };
        self.issue_request(
            now,
            RtspMethod::Setup,
            setup_url,
            vec![(RtspHeader::Transport, transport.to_string())],
            None,
            false,
            tap,
        )
    }

    fn send_play<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        let uri = self.aggregate_url();
        self.phase = RtspClientPhase::WaitingPlay;
        self.issue_request(
            now,
            RtspMethod::Play,
            uri,
            vec![(RtspHeader::Range, "npt=0.000-".to_owned())],
            None,
            false,
            tap,
        )
    }

    fn send_record<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        let uri = self.aggregate_url();
        self.phase = RtspClientPhase::WaitingRecord;
        self.issue_request(
            now,
            RtspMethod::Record,
            uri,
            vec![(RtspHeader::Range, "npt=0.000-".to_owned())],
            None,
            false,
            tap,
        )
    }

    fn send_keepalive<T: WireTap>(&mut self, now: Instant, tap: &mut T) -> RtspClientResult<()> {
        let method = if self.server_methods.is_empty()
            || self.server_methods.contains(&RtspMethod::GetParameter)
        {
            RtspMethod::GetParameter
        } else {
            RtspMethod::Options
        };
        let uri = self.aggregate_url();
        let spec = self.encode_and_queue_request(now, method, uri, Vec::new(), None, false, tap)?;
        self.pending_keepalive = Some(spec);
        Ok(())
    }

    fn handle_response<T: WireTap>(
        &mut self,
        now: Instant,
        response: RtspResponse,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let resp_cseq = response.headers().cseq();

        // Check if this response answers an asynchronous background keepalive request.
        if let Some(ref ka_spec) = self.pending_keepalive
            && (self.in_flight.is_none() || resp_cseq == Some(ka_spec.cseq))
        {
            let ka_spec = self.pending_keepalive.take().unwrap();
            if response.status() == RtspStatus::Unauthorized
                && let Some(retried) = self.try_build_auth_retry(now, &ka_spec, &response, tap)?
            {
                self.pending_keepalive = Some(retried);
            }
            return Ok(());
        }

        let Some(req_spec) = self.in_flight.take() else {
            tracing::debug!(
                "ignoring unsolicited RTSP response: {:?}",
                response.status()
            );
            return Ok(());
        };

        if response.status() == RtspStatus::Unauthorized {
            if let Some(retried) = self.try_build_auth_retry(now, &req_spec, &response, tap)? {
                self.in_flight = Some(retried);
                return Ok(());
            }
            let method_str: &'static str = (&req_spec.method).into();
            return Err(RtspClientError::AuthenticationFailed {
                method: method_str,
                detail: "server returned 401 Unauthorized and no usable credentials/challenge were available".to_owned(),
            });
        }

        // Automatic UDP -> TCP Interleaved fallback on `461 Unsupported Transport`.
        if response.status() == RtspStatus::UnsupportedTransport
            && let RtspClientPhase::WaitingSetup { track_index } = self.phase
        {
            if self.use_udp && self.config.transport == RtspTransportPreference::UdpWithTcpFallback
            {
                self.use_udp = false;
                self.events
                    .push_back(RtspClientEvent::UdpFallbackToTcp { track_index });
                return self.begin_track_setup(now, track_index, tap);
            }
            let method_str: &'static str = (&req_spec.method).into();
            return Err(RtspClientError::UnsupportedTransport {
                method: method_str,
                detail: format!("track {track_index} transport rejected by server"),
            });
        }

        // Some minimal RTSP servers return 405/501 on initial OPTIONS; gracefully proceed.
        if self.phase == RtspClientPhase::WaitingOptions
            && matches!(
                response.status(),
                RtspStatus::MethodNotAllowed | RtspStatus::NotImplemented
            )
        {
            return self.advance_after_options(now, tap);
        }

        if response.status() != RtspStatus::OK {
            let method_str: &'static str = (&req_spec.method).into();
            return Err(RtspClientError::UnexpectedStatus {
                method: method_str,
                status: response.status(),
                detail: response.body().clone().unwrap_or_default(),
            });
        }

        self.capture_session_header(&response);

        match self.phase {
            RtspClientPhase::WaitingOptions => {
                if let Some(public_hdr) = response.headers().get_unique(RtspHeader::Public) {
                    self.server_methods = public_hdr
                        .split(',')
                        .filter_map(|m| m.trim().parse::<RtspMethod>().ok())
                        .collect();
                }
                self.advance_after_options(now, tap)
            }
            RtspClientPhase::WaitingDescribe => {
                let sdp_text = response.body().clone().ok_or_else(|| {
                    RtspClientError::Protocol("DESCRIBE 200 OK missing SDP body".to_owned())
                })?;
                if T::ENABLED {
                    tap.on_event(
                        now,
                        TapEvent::Signaling(TapSignalingEvent::Sdp {
                            kind: "describe",
                            direction: TapDir::Rx,
                            sdp_text: Arc::from(sdp_text.as_str()),
                        }),
                    );
                }
                let base_url = extract_content_base(&response, &req_spec.uri);
                let plan = parse_describe_presentation(&sdp_text, &base_url)?;
                self.presentation = Some(plan);
                self.begin_track_setup(now, 0, tap)
            }
            RtspClientPhase::WaitingAnnounce => self.begin_track_setup(now, 0, tap),
            RtspClientPhase::WaitingSetup { track_index } => {
                self.commit_track_setup(now, track_index, &response)?;
                self.begin_track_setup(now, track_index + 1, tap)
            }
            RtspClientPhase::WaitingPlay => {
                self.phase = RtspClientPhase::Playing;
                self.keepalive_deadline = Some(now + self.keepalive_interval());
                self.events.push_back(RtspClientEvent::PlayStarted {
                    session_id: self.session_id.clone(),
                    tracks_count: self.tracks.len(),
                });
                Ok(())
            }
            RtspClientPhase::WaitingRecord => {
                self.phase = RtspClientPhase::Recording;
                self.keepalive_deadline = Some(now + self.keepalive_interval());
                self.events.push_back(RtspClientEvent::PublishStarted {
                    session_id: self.session_id.clone(),
                    tracks_count: self.tracks.len(),
                });
                Ok(())
            }
            RtspClientPhase::WaitingTeardown => {
                self.phase = RtspClientPhase::Closed;
                self.keepalive_deadline = None;
                self.events.push_back(RtspClientEvent::TeardownCompleted);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn commit_track_setup(
        &mut self,
        now: Instant,
        track_index: usize,
        response: &RtspResponse,
    ) -> RtspClientResult<()> {
        let descriptor = self
            .presentation
            .as_ref()
            .and_then(|p| p.tracks.get(track_index))
            .cloned()
            .ok_or_else(|| {
                RtspClientError::Protocol(format!("missing track descriptor {track_index}"))
            })?;

        let server_th = response.headers().transport().ok_or_else(|| {
            RtspClientError::Protocol("SETUP 200 OK missing valid Transport header".to_owned())
        })?;

        let negotiated_tcp = match server_th.profile {
            Some(p) => p.is_tcp(),
            None => !self.use_udp,
        };

        let negotiated_transport = if negotiated_tcp {
            let default_rtp = (track_index as u8).saturating_mul(2);
            let (rtp_ch, rtcp_ch) = server_th
                .interleaved
                .unwrap_or((default_rtp, default_rtp.saturating_add(1)));
            self.interleaved_channels
                .insert(rtp_ch, (self.tracks.len(), false));
            if rtcp_ch != rtp_ch {
                self.interleaved_channels
                    .insert(rtcp_ch, (self.tracks.len(), true));
            }
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel: rtp_ch,
                rtcp_channel: rtcp_ch,
            }
        } else {
            let (local_rtp, local_rtcp) = self
                .staged_udp_ports
                .get(&track_index)
                .copied()
                .unwrap_or_else(|| {
                    (
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                    )
                });
            let (srv_rtp_port, srv_rtcp_port) = server_th.server_port.ok_or_else(|| {
                RtspClientError::Protocol(
                    "UDP SETUP 200 OK missing server_port parameter in Transport header".to_owned(),
                )
            })?;
            let remote_ip = resolve_server_media_ip(&server_th, self.peer_ip);
            RtspNegotiatedTransport::UdpUnicast {
                local_rtp,
                local_rtcp,
                remote_rtp: SocketAddr::new(remote_ip, srv_rtp_port),
                remote_rtcp: SocketAddr::new(remote_ip, srv_rtcp_port),
            }
        };

        let local_ssrc = self.config.base_local_ssrc.wrapping_add(track_index as u32);
        let pipeline = match self.role {
            DialogRole::Play => {
                ClientTrackPipeline::Ingest(Box::new(RtpIngestTrackEngine::from_sdp(
                    descriptor.media_type.clone(),
                    &descriptor.rtpmap,
                    descriptor.fmtp.as_ref(),
                    self.config.reorder_capacity,
                    self.config.max_gap_wait,
                )?))
            }
            DialogRole::Publish => ClientTrackPipeline::Egress(RtpEgressTrackEngine::from_sdp(
                local_ssrc,
                &descriptor.rtpmap,
                descriptor.fmtp.as_ref(),
                self.config.rtp_mtu,
            )?),
        };

        let clock_rate = match &pipeline {
            ClientTrackPipeline::Ingest(i) => i.clock_rate(),
            ClientTrackPipeline::Egress(e) => e.clock_rate(),
        };
        let session_bw_bytes_per_sec = descriptor
            .bandwidth_kbps
            .map(|kbps| kbps.saturating_mul(125).max(1_000))
            .unwrap_or(10_000);
        let history_cap = match self.role {
            DialogRole::Play => 0,
            DialogRole::Publish => 512,
        };
        let rtp_engine = RtpTrackEngine::new_with_jitter(
            local_ssrc,
            clock_rate,
            session_bw_bytes_per_sec,
            Some(self.config.user_agent.clone()),
            history_cap,
            self.anchor.reanchor_at(now),
            1.0,
        )
        .with_codec(
            descriptor.rtpmap.payload_type,
            descriptor.rtpmap.encoding_name.clone(),
        );

        let remote_ssrc = server_th.ssrc_list.first().copied();
        let committed_idx = self.tracks.len();
        self.events.push_back(RtspClientEvent::TrackSetupCompleted {
            track_index: committed_idx,
            media_type: descriptor.media_type.clone(),
            encoding_name: descriptor.rtpmap.encoding_name.clone(),
            transport: negotiated_transport.clone(),
        });

        self.tracks.push(ClientTrackState {
            descriptor,
            transport: negotiated_transport,
            rtp_engine,
            pipeline,
            remote_ssrc,
            highest_rx_seq: None,
            lineage: TrackLineageRing::default(),
        });
        Ok(())
    }

    fn process_inbound_track_packet<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        payload: Bytes,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let Some(track) = self.tracks.get_mut(track_index) else {
            return Ok(());
        };
        let wire_transport = track.wire_transport(is_rtcp);

        if is_rtcp {
            if T::ENABLED {
                let unit_id = self.tap_seq.next_unit_id();
                tap.on_event(
                    now,
                    TapEvent::TransportUnit {
                        id: unit_id,
                        direction: TapDir::Rx,
                        kind: TapTransportKind::Rtcp {
                            transport: wire_transport,
                        },
                        payload: payload.clone(),
                    },
                );
            }

            let Ok((_, feedback_events)) = track.rtp_engine.on_inbound_rtcp_bytes(now, &payload)
            else {
                return Ok(());
            };
            let mut retransmit: Vec<RtpTrivialPacket> = Vec::new();
            let mut keyframe_requested = false;
            for fb in feedback_events {
                match fb {
                    RtpFeedbackEvent::Nack {
                        lost_seqs,
                        retransmit_packets,
                        ..
                    } => {
                        if T::ENABLED {
                            tap.on_event(
                                now,
                                TapEvent::Qos(TapQosEvent::Feedback {
                                    kind: "NACK",
                                    direction: TapDir::Rx,
                                    detail: format!(
                                        "lost={lost_seqs:?}, retransmitted={}",
                                        retransmit_packets.len()
                                    ),
                                }),
                            );
                        }
                        retransmit.extend(retransmit_packets);
                    }
                    RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                        if T::ENABLED {
                            tap.on_event(
                                now,
                                TapEvent::Qos(TapQosEvent::Feedback {
                                    kind: "PLI",
                                    direction: TapDir::Rx,
                                    detail: format!("media_ssrc={media_ssrc:#010x}"),
                                }),
                            );
                        }
                        keyframe_requested = true;
                    }
                    RtpFeedbackEvent::Fir {
                        media_ssrc, seq_nr, ..
                    } => {
                        if T::ENABLED {
                            tap.on_event(
                                now,
                                TapEvent::Qos(TapQosEvent::Feedback {
                                    kind: "FIR",
                                    direction: TapDir::Rx,
                                    detail: format!("media_ssrc={media_ssrc:#010x}, seq={seq_nr}"),
                                }),
                            );
                        }
                        keyframe_requested = true;
                    }
                }
            }
            for pkt in retransmit {
                let raw = pkt.encode_to_bytes()?;
                self.enqueue_track_packet(now, track_index, false, Some(&pkt.header), raw, tap)?;
                self.rtp_packets_sent = self.rtp_packets_sent.saturating_add(1);
            }
            if keyframe_requested {
                self.events.push_back(RtspClientEvent::KeyFrameRequested);
            }
            return Ok(());
        }

        // Dedicated RTP channel
        let Ok(pkt) = track.rtp_engine.on_inbound_rtp_bytes(now, &payload) else {
            return Ok(());
        };
        self.rtp_packets_received = self.rtp_packets_received.saturating_add(1);
        track.remote_ssrc = Some(pkt.header.ssrc);

        if T::ENABLED {
            let seq = pkt.header.sequence_number;
            if let Some(prev_max) = track.highest_rx_seq {
                let expected = prev_max.wrapping_add(1);
                let forward_delta = seq.wrapping_sub(expected);
                if forward_delta > 0 && forward_delta < 0x8000 {
                    tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::SequenceGap {
                            track_key: track_index as u64,
                            expected_seq: u64::from(expected),
                            actual_seq: u64::from(seq),
                        }),
                    );
                }
                if seq.wrapping_sub(prev_max) < 0x8000 {
                    track.highest_rx_seq = Some(seq);
                }
            } else {
                track.highest_rx_seq = Some(seq);
            }

            let unit_id = self.tap_seq.next_unit_id();
            track.lineage.record(pkt.header.timestamp, seq, unit_id);
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id: unit_id,
                    direction: TapDir::Rx,
                    kind: TapTransportKind::Rtp {
                        transport: wire_transport,
                        ssrc: pkt.header.ssrc,
                        payload_type: pkt.header.payload_type,
                        seq,
                        timestamp: pkt.header.timestamp,
                        marker: pkt.header.marker,
                        is_rtx: false,
                    },
                    payload,
                },
            );
        }

        let ingest_out = match track.pipeline {
            ClientTrackPipeline::Ingest(ref mut ingest) => Some(ingest.push_rtp(now, pkt)?),
            ClientTrackPipeline::Egress(_) => None,
        };
        if let Some(out) = ingest_out
            && !out.frames.is_empty()
        {
            self.emit_ingested_frames(now, track_index, out, tap);
        }
        Ok(())
    }

    fn emit_ingested_frames<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        out: RtpIngestOutput,
        tap: &mut T,
    ) {
        let mut ts_iter = out.frame_rtp_timestamps.into_iter();
        for frame in out.frames {
            let maybe_rtp_ts = ts_iter.next().flatten();
            let frame_seq = self.tap_seq.next_frame_seq();
            let is_keyframe = frame.is_video_key_frame();
            if T::ENABLED {
                let (units, missing_fragments) = match maybe_rtp_ts {
                    Some(rtp_ts) => self.tracks[track_index].lineage.resolve(rtp_ts),
                    None => (SmallVec::new(), 0),
                };
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq,
                        units,
                        missing_fragments,
                        is_keyframe,
                    }),
                );
            }
            self.frames_received = self.frames_received.saturating_add(1);
            self.events
                .push_back(RtspClientEvent::MediaFrame(SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame,
                }));
        }
    }

    fn enqueue_track_packet<T: WireTap>(
        &mut self,
        now: Instant,
        track_index: usize,
        is_rtcp: bool,
        rtp_hdr: Option<&rtp_formats::header::RtpHeader>,
        payload: Bytes,
        tap: &mut T,
    ) -> RtspClientResult<Option<TapUnitId>> {
        let Some(track) = self.tracks.get(track_index) else {
            return Ok(None);
        };
        let wire_transport = track.wire_transport(is_rtcp);
        let unit_id = if T::ENABLED {
            let id = self.tap_seq.next_unit_id();
            let kind = match (is_rtcp, rtp_hdr) {
                (false, Some(hdr)) => TapTransportKind::Rtp {
                    transport: wire_transport,
                    ssrc: hdr.ssrc,
                    payload_type: hdr.payload_type,
                    seq: hdr.sequence_number,
                    timestamp: hdr.timestamp,
                    marker: hdr.marker,
                    is_rtx: false,
                },
                _ => TapTransportKind::Rtcp {
                    transport: wire_transport,
                },
            };
            tap.on_event(
                now,
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind,
                    payload: payload.clone(),
                },
            );
            Some(id)
        } else {
            None
        };

        match track.transport {
            RtspNegotiatedTransport::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            } => {
                let channel_id = if is_rtcp { rtcp_channel } else { rtp_channel };
                let was_empty = self.out_buf.is_empty();
                self.codec.encode(
                    RtspMessage::Interleaved(RtspInterleavedPacket {
                        channel_id,
                        payload,
                    }),
                    &mut self.out_buf,
                )?;
                if was_empty && !self.out_buf.is_empty() {
                    self.pending_write_since = Some(now);
                }
            }
            RtspNegotiatedTransport::UdpUnicast {
                remote_rtp,
                remote_rtcp,
                ..
            } => {
                self.udp_out.push_back(RtspUdpOutbound {
                    track_index,
                    is_rtcp,
                    remote_addr: if is_rtcp { remote_rtcp } else { remote_rtp },
                    payload,
                });
            }
        }
        Ok(unit_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn issue_request<T: WireTap>(
        &mut self,
        now: Instant,
        method: RtspMethod,
        uri: Url,
        extra_headers: Vec<(RtspHeader, String)>,
        body: Option<String>,
        auth_retried: bool,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let spec = self.encode_and_queue_request(
            now,
            method,
            uri,
            extra_headers,
            body,
            auth_retried,
            tap,
        )?;
        self.in_flight = Some(spec);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_and_queue_request<T: WireTap>(
        &mut self,
        now: Instant,
        method: RtspMethod,
        uri: Url,
        extra_headers: Vec<(RtspHeader, String)>,
        body: Option<String>,
        auth_retried: bool,
        tap: &mut T,
    ) -> RtspClientResult<PendingRequestSpec> {
        let cseq = self.next_cseq;
        self.next_cseq = self.next_cseq.saturating_add(1);

        let mut builder = RtspRequest::builder()
            .method(method)
            .uri(uri.clone())
            .version(RtspVersion::V1)
            .header(RtspHeader::CSeq, cseq.to_string())
            .header(RtspHeader::UserAgent, self.config.user_agent.clone());

        if let Some(ref sid) = self.session_id
            && !matches!(method, RtspMethod::Describe | RtspMethod::Announce)
        {
            builder = builder.header(RtspHeader::Session, sid.clone());
        }

        if let Some(auth_hdr) = self.build_authorization_header(method, &uri) {
            builder = builder.header(RtspHeader::Authorization, auth_hdr);
        }

        for (k, v) in &extra_headers {
            builder = builder.header(*k, v.clone());
        }
        if let Some(ref body_str) = body {
            builder = builder.body(body_str.clone());
        }

        let req = builder.build()?;
        let start = self.out_buf.len();
        self.codec
            .encode(RtspMessage::Request(req), &mut self.out_buf)?;
        if start == 0 && !self.out_buf.is_empty() {
            self.pending_write_since = Some(now);
        }

        if T::ENABLED {
            let raw_bytes = Bytes::copy_from_slice(&self.out_buf[start..]);
            tap.on_event(
                now,
                TapEvent::Signaling(TapSignalingEvent::RtspControl {
                    direction: TapDir::Tx,
                    summary: format!("{method} {uri} (CSeq={cseq})"),
                    raw_bytes,
                }),
            );
        }

        Ok(PendingRequestSpec {
            cseq,
            method,
            uri,
            extra_headers,
            body,
            auth_retried,
        })
    }

    fn build_authorization_header(&mut self, method: RtspMethod, uri: &Url) -> Option<String> {
        let auth = self.auth.as_ref()?;
        if let Some(ref challenge) = self.cached_challenge
            && let Some((username, password)) = auth.credentials()
        {
            self.digest_nc = self.digest_nc.saturating_add(1);
            let method_str: &'static str = (&method).into();
            return Some(challenge.respond(
                method_str,
                uri.as_str(),
                username,
                password,
                self.digest_nc,
                None,
            ));
        }
        auth.preemptive_header()
    }

    fn try_build_auth_retry<T: WireTap>(
        &mut self,
        now: Instant,
        prev_spec: &PendingRequestSpec,
        response: &RtspResponse,
        tap: &mut T,
    ) -> RtspClientResult<Option<PendingRequestSpec>> {
        if prev_spec.auth_retried {
            let method_str: &'static str = (&prev_spec.method).into();
            return Err(RtspClientError::AuthenticationFailed {
                method: method_str,
                detail: "credentials rejected by server after challenge-response retry".to_owned(),
            });
        }
        let has_user_pass = self
            .auth
            .as_ref()
            .and_then(ClientAuth::credentials)
            .is_some();
        if !has_user_pass {
            return Ok(None);
        }

        let challenges: Vec<WwwAuthenticateChallenge> = response
            .headers()
            .get(RtspHeader::WWWAuthenticate)
            .into_iter()
            .filter_map(|hdr| WwwAuthenticateChallenge::parse(hdr).ok())
            .collect();
        if challenges.is_empty() {
            return Ok(None);
        }

        // Prefer Digest over Basic whenever both are offered.
        let chosen = challenges
            .iter()
            .find(|c| matches!(c, WwwAuthenticateChallenge::Digest { .. }))
            .cloned()
            .unwrap_or_else(|| challenges[0].clone());

        self.digest_nc = 0;
        self.cached_challenge = Some(chosen);
        let retried = self.encode_and_queue_request(
            now,
            prev_spec.method,
            prev_spec.uri.clone(),
            prev_spec.extra_headers.clone(),
            prev_spec.body.clone(),
            true,
            tap,
        )?;
        Ok(Some(retried))
    }

    fn reply_server_request<T: WireTap>(
        &mut self,
        now: Instant,
        request: &RtspRequest,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let status = match request.method() {
            RtspMethod::Options | RtspMethod::GetParameter | RtspMethod::PlayNotify => {
                RtspStatus::OK
            }
            _ => RtspStatus::MethodNotAllowed,
        };
        let mut builder = RtspResponse::builder()
            .version(request.version().clone())
            .status(status);
        if let Some(cseq) = request.headers().cseq() {
            builder = builder.header(RtspHeader::CSeq, cseq.to_string());
        }
        if let Some(ref sid) = self.session_id {
            builder = builder.header(RtspHeader::Session, sid.clone());
        }
        let resp = builder.build()?;
        let start = self.out_buf.len();
        self.codec
            .encode(RtspMessage::Response(resp), &mut self.out_buf)?;
        if start == 0 && !self.out_buf.is_empty() {
            self.pending_write_since = Some(now);
        }
        if T::ENABLED {
            let raw_bytes = Bytes::copy_from_slice(&self.out_buf[start..]);
            tap.on_event(
                now,
                TapEvent::Signaling(TapSignalingEvent::RtspControl {
                    direction: TapDir::Tx,
                    summary: format!("{status} (reply to {})", request.method()),
                    raw_bytes,
                }),
            );
        }
        Ok(())
    }

    fn capture_session_header(&mut self, response: &RtspResponse) {
        let Some(raw) = response.headers().get_unique(RtspHeader::Session) else {
            return;
        };
        let mut parts = raw.split(';');
        let sid = parts.next().unwrap_or_default().trim();
        if !sid.is_empty() && self.session_id.is_none() {
            self.session_id = Some(sid.to_owned());
        }
        for param in parts {
            if let Some((k, v)) = param.trim().split_once('=')
                && k.trim().eq_ignore_ascii_case("timeout")
                && let Ok(secs) = v.trim().parse::<u64>()
                && secs > 0
            {
                self.session_timeout = Duration::from_secs(secs);
            }
        }
    }

    fn keepalive_interval(&self) -> Duration {
        (self.session_timeout / 2).max(MIN_KEEPALIVE_INTERVAL)
    }

    fn aggregate_url(&self) -> Url {
        self.presentation
            .as_ref()
            .map(|p| p.aggregate_url.clone())
            .unwrap_or_else(|| self.target.request_uri.clone())
    }
}

fn extract_content_base(response: &RtspResponse, fallback: &Url) -> Url {
    if let Some(cb) = response.headers().get_unique(RtspHeader::ContentBase)
        && let Ok(parsed) = Url::parse(cb.trim())
    {
        return parsed;
    }
    if let Some(cl) = response.headers().get_unique(RtspHeader::ContentLocation)
        && let Ok(parsed) = Url::parse(cl.trim())
    {
        return parsed;
    }
    fallback.clone()
}

fn resolve_server_media_ip(th: &TransportHeader, fallback_peer_ip: IpAddr) -> IpAddr {
    for src in &th.src_addr {
        match src {
            rtsp_formats::header::transport::Addr::Host(h)
            | rtsp_formats::header::transport::Addr::HostPort((h, _)) => {
                if let Ok(ip) = h.parse::<IpAddr>()
                    && !ip.is_unspecified()
                {
                    return ip;
                }
            }
            rtsp_formats::header::transport::Addr::Port(_) => {}
        }
    }
    fallback_peer_ip
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use client_utils::tap::MemoryTap;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
    };
    use rtp_formats::rtcp::{
        RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpPliPacket,
    };
    use sdp_formats::attributes::rtpmap::RtpMap;

    use super::*;

    fn drain_client_messages(engine: &mut RtspClientEngine, now: Instant) -> Vec<RtspMessage> {
        let mut raw = BytesMut::from(engine.out_buf());
        engine.on_outbound_written(now, raw.len());
        let mut codec = RtspMessageFramed;
        let mut out = Vec::new();
        while let Some(msg) = codec.decode(&mut raw).unwrap() {
            out.push(msg);
        }
        assert!(raw.is_empty());
        out
    }

    fn encode_server_msg(msg: RtspMessage) -> BytesMut {
        let mut dst = BytesMut::new();
        RtspMessageFramed.encode(msg, &mut dst).unwrap();
        dst
    }

    #[test]
    fn sans_io_tcp_play_digest_auth_multifragment_frame_lineage_and_keepalive() {
        let t0 = Instant::now();
        let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
        let target =
            RtspTargetUrl::parse("rtsp://alice:secret123@127.0.0.1:8554/live/vp8").unwrap();
        let mut tap = MemoryTap::new();
        let mut engine = RtspClientEngine::new_play(
            target,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            RtspClientEngineConfig::default(),
            anchor,
            t0,
        );

        // 1. Engine emits OPTIONS (CSeq=1)
        assert!(engine.step(t0, &mut tap).unwrap().is_none());
        let msgs = drain_client_messages(&mut engine, t0);
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            RtspMessage::Request(r) => assert_eq!(r.method(), RtspMethod::Options),
            other => panic!("expected OPTIONS request, got {other:?}"),
        }

        let options_ok = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::CSeq, "1")
            .header(
                RtspHeader::Public,
                "OPTIONS,DESCRIBE,SETUP,PLAY,GET_PARAMETER,TEARDOWN",
            )
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(options_ok)));
        assert!(engine.step(t0, &mut tap).unwrap().is_none());

        // 2. Engine emits unauthenticated DESCRIBE (CSeq=2); server replies 401 Digest SHA-256
        let msgs = drain_client_messages(&mut engine, t0);
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            RtspMessage::Request(r) => {
                assert_eq!(r.method(), RtspMethod::Describe);
                assert!(!r.headers().contains(RtspHeader::Authorization));
            }
            other => panic!("expected DESCRIBE, got {other:?}"),
        }

        let chal_401 = RtspResponse::builder()
            .status(RtspStatus::Unauthorized)
            .header(RtspHeader::CSeq, "2")
            .header(
                RtspHeader::WWWAuthenticate,
                r#"Digest realm="yams", nonce="n12345", algorithm=SHA-256, qop="auth""#,
            )
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(chal_401)));
        assert!(engine.step(t0, &mut tap).unwrap().is_none());

        // Engine automatically retries DESCRIBE (CSeq=3) with RFC 7616 SHA-256 Digest Authorization!
        let msgs = drain_client_messages(&mut engine, t0);
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            RtspMessage::Request(r) => {
                assert_eq!(r.method(), RtspMethod::Describe);
                assert_eq!(r.headers().cseq(), Some(3));
                let auth = r
                    .headers()
                    .get_unique(RtspHeader::Authorization)
                    .expect("Digest Authorization header attached");
                assert!(auth.contains("algorithm=SHA-256"));
                assert!(auth.contains("nc=00000001"));
            }
            other => panic!("expected authenticated DESCRIBE retry, got {other:?}"),
        }

        let sdp_body = "v=0\r\n\
o=- 0 0 IN IP4 0.0.0.0\r\n\
s=live/vp8\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=control:control=video\r\n";
        let describe_ok = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::CSeq, "3")
            .header(RtspHeader::ContentType, MIME_APPLICATION_SDP)
            .header(RtspHeader::ContentBase, "rtsp://127.0.0.1:8554/live/vp8")
            .body(sdp_body.to_owned())
            .build()
            .unwrap();
        // Feed DESCRIBE 200 OK 1 byte at a time to prove split-byte framing invariance!
        for b in encode_server_msg(RtspMessage::Response(describe_ok)) {
            engine.feed_inbound(t0, &[b]);
            let _ = engine.step(t0, &mut tap).unwrap();
        }

        // 3. Engine emits SETUP (CSeq=4) on /live/vp8/control=video with cached Digest nc=00000002
        let msgs = drain_client_messages(&mut engine, t0);
        assert_eq!(msgs.len(), 1);
        match &msgs[0] {
            RtspMessage::Request(r) => {
                assert_eq!(r.method(), RtspMethod::Setup);
                assert_eq!(
                    r.uri().as_str(),
                    "rtsp://127.0.0.1:8554/live/vp8/control=video"
                );
                let auth = r.headers().get_unique(RtspHeader::Authorization).unwrap();
                assert!(auth.contains("nc=00000002"));
            }
            other => panic!("expected SETUP, got {other:?}"),
        }

        let setup_ok = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::CSeq, "4")
            .header(
                RtspHeader::Transport,
                "RTP/AVP/TCP; unicast; interleaved=0-1; ssrc=DEADBEEF",
            )
            .header(RtspHeader::Session, "sess-abc;timeout=10")
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(setup_ok)));
        let ev = engine.step(t0, &mut tap).unwrap();
        assert!(matches!(
            ev,
            Some(RtspClientEvent::TrackSetupCompleted { .. })
        ));
        assert!(engine.step(t0, &mut tap).unwrap().is_none());

        // 4. Engine emits PLAY (CSeq=5)
        let msgs = drain_client_messages(&mut engine, t0);
        assert_eq!(msgs.len(), 1);
        let play_ok = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::CSeq, "5")
            .header(RtspHeader::Session, "sess-abc")
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(play_ok)));
        let ev = engine.step(t0, &mut tap).unwrap();
        assert!(matches!(
            ev,
            Some(RtspClientEvent::PlayStarted {
                tracks_count: 1,
                ..
            })
        ));

        // 5. Packetize a 700-byte VP8 keyframe with MTU=300 into 3 RTP packets, deliver out-of-order
        //    (pkt 0, pkt 2 -> triggers SequenceGap, then pkt 1 -> reassembles 3-packet keyframe!)
        let rtpmap = RtpMap {
            payload_type: 96,
            encoding_name: "VP8".to_owned(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        let mut server_egress =
            RtpEgressTrackEngine::from_sdp(0xDEAD_BEEF, &rtpmap, None, 300).unwrap();
        let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        raw_vp8.resize(700, 0x42);
        let kf = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(33),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from(raw_vp8.clone()),
            },
        };
        let pkts = server_egress.packetize_frame(kf).unwrap();
        assert_eq!(pkts.len(), 3);

        for idx in [0usize, 2, 1] {
            let wire = encode_server_msg(RtspMessage::Interleaved(RtspInterleavedPacket {
                channel_id: 0,
                payload: pkts[idx].encode_to_bytes().unwrap(),
            }));
            engine.feed_inbound(t0 + Duration::from_millis(10), &wire);
        }

        let mut received_frames = Vec::new();
        while let Some(ev) = engine
            .step(t0 + Duration::from_millis(10), &mut tap)
            .unwrap()
        {
            if let RtspClientEvent::MediaFrame(item) = ev {
                received_frames.push(item);
            }
        }
        // In-band VideoConfig + coded VP8 KeyFrame
        assert_eq!(received_frames.len(), 2);
        assert!(received_frames[1].frame.is_video_key_frame());

        // Verify WireTap captured SequenceGap AND 3-packet FrameLineage in exact sequence order!
        let events = tap.snapshot();
        assert!(events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Qos(TapQosEvent::SequenceGap { track_key: 0, .. })
        )));
        let kf_lineage = events
            .iter()
            .find_map(|(_, e)| match e {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq,
                    units,
                    missing_fragments,
                    is_keyframe: true,
                }) if *frame_seq == received_frames[1].frame_seq => {
                    Some((units.clone(), *missing_fragments))
                }
                _ => None,
            })
            .expect("keyframe FrameLineage recorded");
        assert_eq!(kf_lineage.0.len(), 3);
        assert_eq!(kf_lineage.1, 0);

        // 6. At t0 + 5s (0.5 * timeout=10s), engine emits both RTCP RR (channel 1) and GET_PARAMETER keepalive!
        assert!(
            engine
                .handle_timeout(t0 + Duration::from_secs(5), 1.0, &mut tap)
                .unwrap()
                .is_none()
        );
        let due_msgs = drain_client_messages(&mut engine, t0 + Duration::from_secs(5));
        assert!(due_msgs.iter().any(|m| matches!(
            m,
            RtspMessage::Interleaved(RtspInterleavedPacket { channel_id: 1, .. })
        )));
        assert!(due_msgs.iter().any(|m| matches!(
            m,
            RtspMessage::Request(r) if r.method() == RtspMethod::GetParameter
        )));
    }

    #[test]
    fn sans_io_udp_with_tcp_fallback_and_publish_pli_feedback() {
        let t0 = Instant::now();
        let anchor = ClockAnchor::new(t0, SystemTime::now());
        let target = RtspTargetUrl::parse("rtsp://127.0.0.1:8554/live/pub").unwrap();
        let tracks =
            RtspPublishTracks::new(Some(VideoConfig::Vp8(Vp8VideoConfig::default())), None);
        let cfg = RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpWithTcpFallback,
            send_options: false,
            rtp_mtu: 300,
            ..Default::default()
        };
        let mut tap = MemoryTap::new();
        let mut engine = RtspClientEngine::new_publish(
            target,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            &tracks,
            cfg,
            anchor,
            t0,
        )
        .unwrap();

        // 1. ANNOUNCE
        assert!(engine.step(t0, &mut tap).unwrap().is_none());
        let _ = drain_client_messages(&mut engine, t0);
        let announce_ok = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::CSeq, "1")
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(announce_ok)));

        // 2. Engine asks for UDP ports -> provide ports -> server rejects UDP with 461 -> engine falls back to TCP!
        let ev = engine.step(t0, &mut tap).unwrap();
        assert!(matches!(
            ev,
            Some(RtspClientEvent::NeedUdpPorts { track_index: 0 })
        ));
        engine
            .provide_udp_ports(
                t0,
                0,
                (
                    "127.0.0.1:50000".parse().unwrap(),
                    "127.0.0.1:50001".parse().unwrap(),
                ),
                &mut tap,
            )
            .unwrap();
        let udp_setup = drain_client_messages(&mut engine, t0);
        match &udp_setup[0] {
            RtspMessage::Request(r) => {
                let th = r.headers().transport().unwrap();
                assert!(th.profile.unwrap().is_udp());
            }
            other => panic!("expected UDP SETUP, got {other:?}"),
        }

        let reject_461 = RtspResponse::builder()
            .status(RtspStatus::UnsupportedTransport)
            .header(RtspHeader::CSeq, "2")
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(reject_461)));
        let ev = engine.step(t0, &mut tap).unwrap();
        assert!(matches!(
            ev,
            Some(RtspClientEvent::UdpFallbackToTcp { track_index: 0 })
        ));

        let tcp_setup = drain_client_messages(&mut engine, t0);
        match &tcp_setup[0] {
            RtspMessage::Request(r) => {
                let th = r.headers().transport().unwrap();
                assert!(th.profile.unwrap().is_tcp());
                assert_eq!(th.interleaved, Some((0, 1)));
            }
            other => panic!("expected fallback TCP SETUP, got {other:?}"),
        }

        let setup_ok = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::CSeq, "3")
            .header(
                RtspHeader::Transport,
                "RTP/AVP/TCP;unicast;interleaved=0-1;mode=RECORD",
            )
            .header(RtspHeader::Session, "pub-sess")
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(setup_ok)));
        let _ = engine.step(t0, &mut tap).unwrap();
        let _ = drain_client_messages(&mut engine, t0); // RECORD

        let record_ok = RtspResponse::builder()
            .status(RtspStatus::OK)
            .header(RtspHeader::CSeq, "4")
            .header(RtspHeader::Session, "pub-sess")
            .build()
            .unwrap();
        engine.feed_inbound(t0, &encode_server_msg(RtspMessage::Response(record_ok)));
        let ev = engine.step(t0, &mut tap).unwrap();
        assert!(matches!(ev, Some(RtspClientEvent::PublishStarted { .. })));

        // 3. Push a 700B VP8 keyframe -> splits into 3 interleaved RTP packets + 3-unit FrameLineage
        let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        raw_vp8.resize(700, 0x77);
        engine
            .push_media_frame(
                t0,
                MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(40),
                    ),
                    payload: VideoFrameUnit::Vp8 {
                        frame: Bytes::from(raw_vp8),
                    },
                },
                &mut tap,
            )
            .unwrap();
        let rtp_msgs = drain_client_messages(&mut engine, t0);
        assert_eq!(rtp_msgs.len(), 3);

        // 4. Server sends RTCP PLI on channel 1 -> engine emits KeyFrameRequested!
        let pli = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(
                RtcpPliPacket::new(0x1111_2222, engine.config.base_local_ssrc),
            )))
            .build()
            .unwrap();
        let pli_msg = RtspMessage::Interleaved(RtspInterleavedPacket {
            channel_id: 1,
            payload: pli.encode_to_bytes().unwrap(),
        });
        engine.feed_inbound(t0, &encode_server_msg(pli_msg));
        let ev = engine.step(t0, &mut tap).unwrap();
        assert!(matches!(ev, Some(RtspClientEvent::KeyFrameRequested)));
    }
}
