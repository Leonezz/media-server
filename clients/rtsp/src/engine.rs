//! Pure Sans-I/O RTSP 1.0 client state machine (`RtspClientEngine`) supporting both
//! Pull (`OPTIONS -> DESCRIBE -> SETUP -> PLAY`) and Push (`OPTIONS -> ANNOUNCE -> SETUP -> RECORD`)
//! over TCP Interleaved (`$channel`) and UDP Unicast (`RTP/AVP`), with automatic `401 Unauthorized`
//! Basic/Digest retry, periodic RTCP `SR`/`RR` + RTSP session keepalive, and zero-cost [`WireTap`]
//! multi-packet [`client_utils::tap::TapQosEvent::FrameLineage`] correlation.

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use client_utils::{
    auth::ClientAuth,
    sink::{RtpPlayout, SequencedMediaFrame},
    tap::{TapDir, TapEvent, TapRtpNegotiationId, TapSequencer, TapSignalingEvent, WireTap},
};
use rtp_formats::codec::vvc::VvcSendMode;
use rtp_session::{
    clock::{ClockAnchor, SenderTimeline, local_cname},
    srtp::SrtpProfile,
};
use rtsp_formats::{
    RtspMessage, RtspMessageFramed, consts::methods::RtspMethod, response::RtspResponse,
};
use sdp_formats::session::SDPMediaType;
use tokio_util::{
    bytes::{Bytes, BytesMut},
    codec::Decoder,
};
use wire_codec::{WireEncode, WireFrame};

use crate::{
    errors::{RtspClientError, RtspClientResult},
    sdp::{RtspPresentationPlan, RtspPublishTracks, build_announce_presentation_with_vvc_mode},
    url::RtspTargetUrl,
};

mod dialog;
mod egress;
mod tracks;
mod transaction;

use tracks::{ClientTrackState, PendingSample};
use transaction::Transactions;

pub const DEFAULT_RTSP_CLIENT_USER_AGENT: &str = "yams-rtsp-client/0.1";
const DEFAULT_RTP_MTU: usize = 1400;
const DEFAULT_INGEST_REORDER_CAP: usize = 200;
const DEFAULT_INGEST_MAX_GAP_WAIT: Duration = Duration::from_millis(120);
const DEFAULT_SESSION_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtspTransportPreference {
    /// Multiplex RTP/RTCP over the RTSP TCP/TLS connection using `$channel + u16_be_len` framing.
    #[default]
    TcpInterleaved,
    /// Use unicast UDP. Negotiate RTCP-mux when offered, otherwise keep a per-track port pair.
    UdpUnicast,
    /// Try UDP unicast first; automatically fall back to TCP Interleaved on `461 Unsupported Transport`
    /// or UDP media arrival timeout.
    UdpWithTcpFallback,
    /// Join a server-assigned IPv4 multicast RTP/RTCP group (`PLAY` only).
    UdpMulticast,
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
    UdpMulticast {
        group_ip: IpAddr,
        rtp_port: u16,
        rtcp_port: u16,
        ttl: Option<u8>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtspSrtpPolicy {
    Disabled,
    #[default]
    PreferOnTls,
    Required,
}

#[derive(Debug, Clone)]
pub struct RtspClientEngineConfig {
    pub user_agent: String,
    pub transport: RtspTransportPreference,
    pub srtp: RtspSrtpPolicy,
    pub send_options: bool,
    pub rtp_mtu: usize,
    /// Local ANNOUNCE/RECORD preference. PLAY follows the remote SDP.
    pub vvc_send_mode: VvcSendMode,
    pub reorder_capacity: usize,
    pub max_gap_wait: Duration,
    /// A zero duration disables the peer inactivity timer.
    pub read_timeout: Duration,
    /// A zero duration disables write stalls, not the bounded shutdown budget.
    pub write_timeout: Duration,
    pub auth: Option<ClientAuth>,
    /// Deterministic base SSRC seed (`track_ssrc = base_ssrc.wrapping_add(track_idx as u32)`).
    pub base_local_ssrc: u32,
}

impl RtspClientEngineConfig {
    fn publish_profile(&self, tls: bool) -> RtspClientResult<Option<SrtpProfile>> {
        match (self.srtp, tls) {
            (RtspSrtpPolicy::Required, false) => Err(RtspClientError::UnsupportedTransport {
                method: "ANNOUNCE",
                detail: "SRTP SDES requires rtsps:// TLS control".to_owned(),
            }),
            (RtspSrtpPolicy::Disabled, _) | (_, false) => Ok(None),
            (_, true) => Ok(Some(crate::sdp::ANNOUNCE_PROFILE)),
        }
    }

    /// Exercise a video-only ANNOUNCE binding without opening a connection.
    /// Use the same send mode and media MTU as the live publication, including
    /// space for the protection tag on a TLS control connection.
    pub fn video_publish_egress(
        &self,
        video: &codec_common::video::VideoConfig,
        tls: bool,
    ) -> RtspClientResult<rtp_adapter::RtpEgressTrackEngine> {
        let mtu = self.media_mtu(self.publish_profile(tls)?);
        let params = rtp_adapter::sdp::RtpMediaParameters::from_video_config_with_vvc_mode(
            video,
            self.vvc_send_mode,
        )?;
        Ok(rtp_adapter::RtpEgressTrackEngine::from_sdp(
            self.base_local_ssrc,
            &params.rtpmap,
            params.fmtp.as_ref(),
            mtu,
        )?)
    }

    pub(crate) fn media_mtu(&self, profile: Option<SrtpProfile>) -> usize {
        self.rtp_mtu
            .saturating_sub(profile.map_or(0, |p| p.rtp_tag_len()))
    }
}

impl Default for RtspClientEngineConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_RTSP_CLIENT_USER_AGENT.to_owned(),
            transport: RtspTransportPreference::TcpInterleaved,
            srtp: RtspSrtpPolicy::PreferOnTls,
            send_options: true,
            rtp_mtu: DEFAULT_RTP_MTU,
            vvc_send_mode: VvcSendMode::IN_ORDER,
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
    WaitingUdpPorts {
        track_index: usize,
    },
    WaitingSetup {
        track_index: usize,
    },
    /// A muxed PLAY track must send its first compound RR on the agreed
    /// port before issuing another SETUP or PLAY.
    WaitingInitialRtcp {
        track_index: usize,
    },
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
        session_established: bool,
        tracks_count: usize,
    },
    /// Push (`RECORD`) dialog completed and media transmission is active.
    PublishStarted {
        session_established: bool,
        tracks_count: usize,
    },
    /// A matched keepalive failed without ending the dialog.
    KeepaliveRejected(crate::errors::KeepaliveRejection),
    /// A gap committed by this track's reorder window, before subsequent media.
    RtpDiscontinuity {
        track_index: usize,
        video: bool,
        cause: rtp_formats::errors::ReassemblyError,
    },
    /// A new primary video source needs its own decoder references. Its
    /// sequence space is independent, so this does not imply packet loss.
    VideoSourceChanged { track_index: usize },
    /// Assembled inbound [`SequencedMediaFrame`] ready for the consumer [`client_utils::sink::FrameSink`].
    MediaFrame(SequencedMediaFrame),
    /// Downstream RTSP server sent an RTCP `PLI` or `FIR` requesting an immediate video keyframe.
    KeyFrameRequested,
    /// Graceful `TEARDOWN` exchange completed.
    TeardownCompleted,
}

impl From<SequencedMediaFrame> for RtspClientEvent {
    fn from(frame: SequencedMediaFrame) -> Self {
        Self::MediaFrame(frame)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogRole {
    Play,
    Publish,
}

/// Receive progress on one negotiated track. Times use the same monotonic
/// origin as PLAY, after the control connection was established. A parsed
/// packet can still be rejected by the payload or reordering checks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtspTrackProgress {
    pub setup_ms: u64,
    pub first_datagram_ms: Option<u64>,
    pub udp_rtp_datagrams: u64,
    pub udp_rtcp_datagrams: u64,
    pub first_udp_rtcp_sent_ms: Option<u64>,
    pub udp_rtcp_sent: u64,
    pub first_rtcp_ms: Option<u64>,
    pub rtcp_packets_received: u64,
    pub first_rtp_ms: Option<u64>,
    pub rtp_packets_received: u64,
    pub unexpected_payload_type: u64,
    pub rtp_packets_accepted: u64,
    /// Permanent discontinuities, not packets merely received out of order.
    pub rtp_sequence_gaps: u64,
    /// First depacketized sample, excluding out-of-band configuration.
    pub first_sample_ms: Option<u64>,
    /// First compressed audio sample or random-access video sample.
    pub first_random_access_ms: Option<u64>,
    pub media_samples: u64,
}

#[derive(Debug, Clone)]
pub struct RtspTrackReport {
    /// Effective platform SO_RCVBUF on the RTP socket, if available.
    pub udp_receive_buffer_bytes: Option<usize>,
    pub transport: RtspNegotiatedTransport,
    pub media_type: SDPMediaType,
    pub payload_type: u8,
    pub progress: RtspTrackProgress,
}

#[derive(Clone, Copy)]
struct UdpOffer {
    rtp: SocketAddr,
    rtcp: SocketAddr,
    rtcp_mux: bool,
}

impl RtspNegotiatedTransport {
    pub fn rtcp_mux(&self) -> bool {
        matches!(self, Self::UdpUnicast { local_rtp, local_rtcp, .. } if local_rtp == local_rtcp)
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
    // Bytes following each track's last complete RTP frame in this read.
    // Prefix consumption preserves these offsets. Appending invalidates them.
    buffered_rtp_tails: Vec<Option<usize>>,
    out_buf: BytesMut,
    packets: egress::PacketQueue,
    sender_timeline: SenderTimeline,
    cname: String,
    events: VecDeque<RtspClientEvent>,
    playout: RtpPlayout,
    phase: RtspClientPhase,
    play_started: Option<Instant>,
    offer_udp: bool,
    transactions: Transactions,
    server_methods: Vec<RtspMethod>,
    presentation: Option<RtspPresentationPlan>,
    rtp_negotiation: Option<TapRtpNegotiationId>,
    staged_udp_ports: HashMap<usize, UdpOffer>,
    staged_srtp_requests: HashMap<usize, bool>,
    session_id: Option<String>,
    session_timeout: Duration,
    keepalive_deadline: Option<Instant>,
    tracks: Vec<ClientTrackState>,
    interleave:
        rtp_adapter::engine::RtpAvInterleave<Option<rtp_formats::packet::sequencer::PacketOrigins>>,
    paired: tracks::PairedPlayout,
    pending_sample: Option<PendingSample>,
    interleaved_channels: HashMap<u8, (usize, bool)>,
    unknown_channels: yams_diagnostics::FailureCount,
    tap_seq: TapSequencer,
    read_idle_since: Option<Instant>,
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
            .field("session_established", &self.session_established())
            .field("tracks", &self.tracks.len())
            .field("offer_udp", &self.offer_udp)
            .finish()
    }
}

fn millis_since(start: Instant, now: Instant) -> u64 {
    u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX)
}

impl RtspClientEngine {
    pub fn play_started_at(&self) -> Option<Instant> {
        self.play_started
    }

    pub fn play_started_ms(&self) -> Option<u64> {
        self.play_started
            .map(|at| millis_since(self.anchor.mono, at))
    }

    /// Construct a new Pull (`DESCRIBE -> SETUP -> PLAY`) Sans-I/O client engine.
    pub fn new_play(
        target: RtspTargetUrl,
        peer_ip: IpAddr,
        config: RtspClientEngineConfig,
        anchor: ClockAnchor,
        now: Instant,
    ) -> Self {
        Self::from_publish_plan(
            target,
            peer_ip,
            None,
            config,
            anchor,
            now,
            TapSequencer::new(),
        )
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
        let plan = Self::prepare_publish(&target, publish_tracks, &config)?;
        Ok(Self::from_publish_plan(
            target,
            peer_ip,
            Some(plan),
            config,
            anchor,
            now,
            TapSequencer::new(),
        ))
    }

    /// Resolve the advertised codecs and transport before opening a socket.
    pub(crate) fn prepare_publish(
        target: &RtspTargetUrl,
        publish_tracks: &RtspPublishTracks,
        config: &RtspClientEngineConfig,
    ) -> RtspClientResult<RtspPresentationPlan> {
        if config.transport == RtspTransportPreference::UdpMulticast {
            return Err(RtspClientError::UnsupportedTransport {
                method: "SETUP",
                detail: "RTSP multicast publishing is not supported".to_owned(),
            });
        }
        let use_savpf = config.publish_profile(target.is_tls)?.is_some();
        build_announce_presentation_with_vvc_mode(
            &target.request_uri,
            publish_tracks,
            use_savpf,
            config.vvc_send_mode,
        )
    }

    /// A transport retry keeps only the capture sequence. The old dialog,
    /// tracks and receive windows must not follow it onto the new connection.
    pub(crate) fn into_tap_sequencer(self) -> TapSequencer {
        self.tap_seq
    }

    /// A player has no presentation until DESCRIBE succeeds.
    pub(crate) fn from_publish_plan(
        mut target: RtspTargetUrl,
        peer_ip: IpAddr,
        presentation: Option<RtspPresentationPlan>,
        config: RtspClientEngineConfig,
        anchor: ClockAnchor,
        now: Instant,
        tap_seq: TapSequencer,
    ) -> Self {
        let role = if presentation.is_some() {
            DialogRole::Publish
        } else {
            DialogRole::Play
        };
        let credentials = target.url_credentials.take();
        let auth = config.auth.clone().or_else(|| {
            credentials
                .map(|(username, password)| ClientAuth::UsernamePassword { username, password })
        });
        let offer_udp = matches!(
            config.transport,
            RtspTransportPreference::UdpUnicast
                | RtspTransportPreference::UdpWithTcpFallback
                | RtspTransportPreference::UdpMulticast
        );
        Self {
            target,
            peer_ip,
            role,
            config,
            anchor,
            codec: RtspMessageFramed::default(),
            in_buf: BytesMut::with_capacity(16 * 1024),
            buffered_rtp_tails: Vec::new(),
            out_buf: BytesMut::with_capacity(16 * 1024),
            packets: egress::PacketQueue::default(),
            sender_timeline: SenderTimeline::default(),
            cname: local_cname(),
            events: VecDeque::new(),
            playout: RtpPlayout::default(),
            phase: RtspClientPhase::Init,
            play_started: None,
            offer_udp,
            transactions: Transactions::new(auth),
            server_methods: Vec::new(),
            presentation,
            rtp_negotiation: None,
            staged_udp_ports: HashMap::new(),
            staged_srtp_requests: HashMap::new(),
            session_id: None,
            session_timeout: Duration::from_secs(DEFAULT_SESSION_TIMEOUT_SECS),
            keepalive_deadline: None,
            tracks: Vec::new(),
            interleave: Default::default(),
            paired: Default::default(),
            pending_sample: None,
            interleaved_channels: HashMap::new(),
            unknown_channels: Default::default(),
            tap_seq,
            read_idle_since: Some(now),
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

    /// Waiting for sink capacity suspends peer inactivity and media expansion.
    /// RTCP, session keepalive and pending writes still have real deadlines.
    pub(crate) fn pause_read_idle(&mut self) {
        self.read_idle_since = None;
        self.index_buffered_rtp();
    }

    fn index_buffered_rtp(&mut self) {
        // An aggregate can stall on every AU. Index the buffered headers
        // only once per read and negotiated track set, without taking input.
        if !self.in_buf.is_empty()
            && !self.interleaved_channels.is_empty()
            && self.buffered_rtp_tails.len() != self.tracks.len()
        {
            self.buffered_rtp_tails.clear();
            self.buffered_rtp_tails.resize(self.tracks.len(), None);
            for (channel, end) in RtspMessageFramed::interleaved_frame_ends(&self.in_buf) {
                if let Some(&(idx, false)) = self.interleaved_channels.get(&channel) {
                    self.buffered_rtp_tails[idx] = Some(self.in_buf.len() - end);
                }
            }
        }
    }

    pub(crate) fn resume_read_idle(&mut self, now: Instant) {
        self.read_idle_since = Some(now);
    }

    fn read_idle_deadline(&self) -> Option<Instant> {
        if self.phase == RtspClientPhase::Recording || self.config.read_timeout.is_zero() {
            return None;
        }
        self.read_idle_since?.checked_add(self.config.read_timeout)
    }

    fn write_stall_deadline(&self) -> Option<Instant> {
        if self.config.write_timeout.is_zero() {
            return None;
        }
        self.pending_write_since?
            .checked_add(self.config.write_timeout)
    }

    fn is_closing(&self) -> bool {
        matches!(
            self.phase,
            RtspClientPhase::WaitingTeardown | RtspClientPhase::Closed
        )
    }

    #[inline]
    pub fn is_playing(&self) -> bool {
        self.phase == RtspClientPhase::Playing
    }

    #[inline]
    pub fn is_recording(&self) -> bool {
        self.phase == RtspClientPhase::Recording
    }

    /// UDP may still be in use on earlier tracks when a later SETUP
    /// switches subsequent offers to TCP after a 461 response.
    pub fn is_using_udp(&self) -> bool {
        self.offer_udp
            || self.tracks.iter().any(|track| {
                !matches!(
                    track.transport,
                    RtspNegotiatedTransport::TcpInterleaved { .. }
                )
            })
    }

    pub fn negotiated_srtp_suites(&self) -> Vec<Option<&'static str>> {
        self.tracks
            .iter()
            .map(|t| t.srtp_profile.map(|p| p.sdes_suite_name()))
            .collect()
    }

    #[inline]
    pub fn session_established(&self) -> bool {
        self.session_id.is_some()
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

    pub(crate) fn finish_play_input(&self) -> RtspClientResult<()> {
        if !self.is_playing() {
            return Err(RtspClientError::UnexpectedEof("play_negotiation"));
        }
        if !self.in_buf.is_empty() {
            return Err(RtspClientError::UnexpectedEof(
                "partial_message_or_interleaved_frame",
            ));
        }
        Ok(())
    }

    #[inline]
    pub fn feed_inbound(&mut self, now: Instant, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.resume_read_idle(now);
            self.total_rx_bytes = self.total_rx_bytes.saturating_add(bytes.len() as u64);
            self.buffered_rtp_tails.clear();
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
        if self.phase != (RtspClientPhase::WaitingUdpPorts { track_index })
            || local_addrs.0.port() == 0
            || local_addrs.1.port() == 0
            || local_addrs.0.port() == local_addrs.1.port()
        {
            return Err(RtspClientError::Protocol(
                "unexpected or invalid UDP port pair".to_owned(),
            ));
        }
        let rtcp_mux = self.role == DialogRole::Play
            && self
                .presentation
                .as_ref()
                .and_then(|p| p.tracks.get(track_index))
                .is_some_and(|track| track.rtcp_mux_offered);
        self.staged_udp_ports.insert(
            track_index,
            UdpOffer {
                rtp: local_addrs.0,
                rtcp: local_addrs.1,
                rtcp_mux,
            },
        );
        self.begin_track_setup(now, track_index, tap)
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

        if !self.is_closing() {
            for (idx, track) in self.tracks.iter().enumerate() {
                if let Some(at) = track.deadline(self.can_poll_ingest(idx)) {
                    consider(at);
                }
            }
            if self.read_idle_since.is_some()
                && let Some(deadline) = self.interleave.poll_timeout()
            {
                consider(deadline);
            }
            if let Some(deadline) = self.playout.deadline() {
                consider(deadline);
            }
            if let Some(ka) = self.keepalive_deadline {
                consider(ka);
            }
        }
        if let Some(deadline) = self.read_idle_deadline() {
            consider(deadline);
        }
        if let Some(deadline) = self.write_stall_deadline() {
            consider(deadline);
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

        if self
            .write_stall_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            return Ok(Some(RtspClientTimeout::WriteStall));
        }
        if self
            .read_idle_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            return Ok(Some(RtspClientTimeout::ReadIdle));
        }

        if self.is_closing() {
            return Ok(None);
        }
        self.release_playout(now, tap, |playout, events| playout.expire(now, events));
        self.poll_tracks(now, rtcp_jitter_factor, tap)?;

        if matches!(
            self.phase,
            RtspClientPhase::Playing | RtspClientPhase::Recording
        ) && let Some(ka_deadline) = self.keepalive_deadline
            && now >= ka_deadline
        {
            self.keepalive_deadline = now.checked_add(self.keepalive_interval());
            self.send_keepalive(now, tap)?;
        }

        Ok(None)
    }

    /// Gracefully tear down the RTSP session, sending RTCP `BYE` on all active tracks followed by
    /// RTSP `TEARDOWN`. Drain TCP output first so the final RTCP sender
    /// counters include every completed packet. No state changes on refusal.
    pub fn initiate_teardown<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        if self.is_closing() {
            return Ok(());
        }
        if self.has_pending_outbound() {
            return Err(RtspClientError::PendingTcpOutput);
        }

        self.cancel_pending_sample();
        // Explicit stop cancels held ingress. Clean EOF takes the separate
        // finish_ingest path and drains every pending sample first.
        self.interleave = Default::default();
        self.paired = Default::default();
        self.playout = Default::default();
        self.discard_udp(now);
        self.send_bye(now, tap);
        self.transactions.cancel();
        self.keepalive_deadline = None;
        if self.session_id.is_none() {
            self.phase = RtspClientPhase::Closed;
            return Ok(());
        }

        let teardown_uri = self.aggregate_url();
        self.phase = RtspClientPhase::WaitingTeardown;
        self.resume_read_idle(now);
        self.issue_request(
            now,
            RtspMethod::TearDown,
            teardown_uri,
            Vec::new(),
            None,
            tap,
        )
    }

    /// Stop at the first gap. An upstream failure must not resume parsing,
    /// flush an incomplete reassembly, or promote a suffix after a loss.
    pub(crate) fn take_playout_prefix<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> VecDeque<SequencedMediaFrame> {
        self.finish_playout(now, tap);
        self.events
            .drain(..)
            .take_while(|event| {
                !matches!(
                    event,
                    RtspClientEvent::RtpDiscontinuity { .. }
                        | RtspClientEvent::VideoSourceChanged { .. }
                )
            })
            .filter_map(|event| match event {
                RtspClientEvent::MediaFrame(item) => Some(item),
                _ => None,
            })
            .collect()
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

            if let RtspClientPhase::WaitingInitialRtcp { track_index } = self.phase {
                if self.tracks[track_index].report_pending {
                    return Ok(None);
                }
                self.begin_track_setup(now, track_index + 1, tap)?;
                continue;
            }

            if self.phase == RtspClientPhase::Closed || self.in_buf.is_empty() {
                return Ok(None);
            }

            // The immediate ingest deadline resumes one bounded batch.
            // A replacement SSRC may already be in this same TCP read.
            if self.in_buf[0] == b'$' && self.pending_ingest().is_some() {
                self.index_buffered_rtp();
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
                        if let Some(count) = self.unknown_channels.record() {
                            tracing::debug!(
                                operation = "rtsp.interleaved",
                                code = "rtsp.unknown_channel",
                                channel_id = interleaved.channel_id,
                                count,
                                "Discarding packet on an unmapped RTSP channel"
                            );
                        }
                        continue;
                    };
                    self.process_inbound_track_packet(
                        now,
                        track_index,
                        is_rtcp,
                        interleaved.into_payload(),
                        tap,
                    )?;
                }
                RtspMessage::Response(response) => {
                    if T::ENABLED {
                        let raw_bytes = match raw_control_slice {
                            Some(b) => b,
                            None => response.encode_to_bytes()?,
                        };
                        let summary = response_summary(&response);
                        let raw_bytes = dialog::redact_sdes_crypto_bytes(raw_bytes);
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
                        let raw_bytes = dialog::redact_sdes_crypto_bytes(raw_bytes);
                        tap.on_event(
                            now,
                            TapEvent::Signaling(TapSignalingEvent::RtspControl {
                                direction: TapDir::Rx,
                                summary: request.method().to_string(),
                                raw_bytes,
                            }),
                        );
                    }
                    self.reply_server_request(now, &request, tap)?;
                }
            }
        }
    }
}

fn response_summary(response: &RtspResponse) -> String {
    let code = u16::from(response.status());
    let cseq = response
        .headers()
        .cseq()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_owned());
    match response.default_reason_phrase() {
        Some(phrase) => format!("{code} {phrase} (CSeq={cseq})"),
        None => format!("{code} (CSeq={cseq})"),
    }
}

#[test]
fn received_status_summary_uses_only_a_versioned_static_phrase() {
    for (version, code, expected) in [
        ("1.0", 452, "452 Conference Not Found"),
        ("2.0", 452, "452 reserved"),
        ("1.0", 463, "463 Key Management Failure"),
        ("2.0", 463, "463 Destination Prohibited"),
        ("1.0", 464, "464"),
        ("2.1", 452, "452"),
    ] {
        let input = format!("RTSP/{version} {code} PRIVATE\r\nCSeq: 7\r\n\r\n");
        let response = RtspResponse::parse(&input).unwrap();
        assert_eq!(response_summary(&response), format!("{expected} (CSeq=7)"));
    }
    let missing_cseq = RtspResponse::parse("RTSP/1.0 200 PRIVATE\r\n\r\n").unwrap();
    assert_eq!(response_summary(&missing_cseq), "200 OK (CSeq=?)");
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{AAC_PLAY_SDP, aggregate_aac, recording_engine};
