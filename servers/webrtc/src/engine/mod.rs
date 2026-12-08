//! Pure Sans-I/O full-stack WebRTC peer state machine (`WebRtcPeerEngine`).
//!
//! Unifies `IceAgent` (`Lite` / `Full` + TURN Relay), `DtlsSession` (DTLS-SRTP 1.2),
//! `SrtpContextPair`, `RtpMuxedEngine`, `TwccReceiver`, Simulcast spatial-layer selection &
//! monotonic RTP timestamp rewriting, and multi-codec (`H.264`, `HEVC`, `VP8`, `VP9`, `AV1`,
//! `Opus`) RTP packetization/depacketization without any sockets, channels, or wall-clock syscalls.

use std::{
    collections::VecDeque,
    net::SocketAddr,
    time::{Duration, Instant, SystemTime},
};

use codec_common::{
    audio::{AudioConfig, AudioFormat, OpusConfig, SampleFormat},
    video::VideoCodecCommon,
};
use dimpl::DtlsCertificate;
use rtp_formats::{
    codec::{
        av1::{RtpAv1Packetizer, RtpAv1Sequencer},
        h264::{
            packet::{packetizer::RtpH264PacketPacketizer, sequencer::RtpH264Sequencer},
            paramters::packetization_mode::PacketizationMode,
        },
        hevc::{RtpHevcPacketizer, RtpHevcSequencer},
        opus::{OPUS_RTP_CLOCK_RATE, RtpOpusFmtp, RtpOpusPacketizer, RtpOpusSequencer},
        vp8::{RtpVp8Packetizer, RtpVp8Sequencer},
        vp9::{RtpVp9Packetizer, RtpVp9Sequencer},
    },
    header::{
        RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry, decode_transport_wide_cc,
        encode_abs_send_time, encode_transport_wide_cc,
    },
    packet::{
        RtpTrivialPacket,
        packetizer::{RtpPacketizerItem, RtpTrivialPacketPacketizer},
        sequencer::{RtpBufferedSequencer, RtpTrivialSequencer},
    },
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{
    clock::ClockAnchor,
    loss_detector::SequencerGapWatchdog,
    mux::{InboundRtxResult, MuxedPacketOutput, RtpFeedbackEvent, RtpMuxedEngine, is_rtcp_packet},
    twcc::TwccReceiver,
};
use server_utils::contracts::webrtc::{
    IceMode, WebRtcPatchPayload, WebRtcPatchSessionResponse, WebRtcSelectLayerResponse,
    WebRtcSignalingError,
};
use stream_center::{events::LayerSelectionResult, gop::MediaFrame};
use tokio_util::bytes::Bytes;
use utils::traits::buffer::GenericSequencer;
use webrtc_formats::sdp_extension::{rfc8122::SetupRole, rfc8840::TrickleIceSdpFrag};
use wire_codec::WireEncode;

use crate::{
    demux::{DemuxKind, demux_packet},
    dtls::{DtlsPollResult, DtlsSession},
    errors::{WebRtcServerError, WebRtcServerResult},
    ice::{IceAgent, IceEvent, IcePoll, SelectedPair},
    negotiate::{NegotiatedSession, SessionRole, apply_whep_answer},
    obs::{SimulcastLayerSample, WebRtcSessionObs},
    srtp::SrtpContextPair,
    transport::TransportId,
};

const WEBRTC_MTU: usize = 1200;
const MAINTENANCE_INTERVAL: Duration = Duration::from_millis(100);
const RTCP_REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Target maximum bitrate advertised via RTCP REMB to WHIP publishers (4 Mbps).
const DEFAULT_WHIP_REMB_BITRATE_BPS: u64 = 4_000_000;

/// Outgoing datagram produced by [`WebRtcPeerEngine`] for transmission by the I/O driver.
#[derive(Debug, Clone)]
pub struct PeerTransmit {
    pub transport_id: TransportId,
    pub dst: SocketAddr,
    pub is_media: bool,
    pub bytes: Bytes,
}

/// High-level protocol & media events emitted by [`WebRtcPeerEngine`].
#[derive(Debug)]
pub enum WebRtcPeerEvent {
    /// Depacketized `MediaFrame` (or initial Opus/in-band sequence config) ready for `StreamCenter`.
    IngressMediaFrame(MediaFrame),
    /// Downstream WHEP receiver requested an upstream keyframe (DTLS ready, RTCP PLI/FIR).
    RequestKeyFrame,
    /// Nominated UDP peer address bound or migrated (`SessionNotify::PeerAddrBound`).
    PeerAddrBound(SocketAddr),
    /// ICE Restart rotated the local `ice-ufrag` (`SessionNotify::UfragRotated`).
    UfragRotated(String),
    /// Previous `ice-ufrag` grace window expired (`SessionNotify::UfragRetired`).
    UfragRetired(String),
    /// Peer session terminated internally (ICE timeout, consent expiry, DTLS `close_notify` or mismatch).
    Closed(&'static str),
}

/// Final routing metadata returned when [`WebRtcPeerEngine::finish`] tears down the peer.
#[derive(Debug)]
pub struct WebRtcCloseSummary {
    pub session_tag: u32,
    pub ufrags: Vec<String>,
    pub bound_udp_peer: Option<SocketAddr>,
}

fn create_webrtc_video_sequencer(codec_name: &str) -> Box<dyn RtpBufferedSequencer + Send + Sync> {
    if codec_name.eq_ignore_ascii_case("H265") || codec_name.eq_ignore_ascii_case("HEVC") {
        Box::new(RtpHevcSequencer::new_passthru())
    } else if codec_name.eq_ignore_ascii_case("AV1") {
        Box::new(RtpAv1Sequencer::new_passthru())
    } else if codec_name.eq_ignore_ascii_case("VP8") {
        Box::new(RtpVp8Sequencer::new_passthru())
    } else if codec_name.eq_ignore_ascii_case("VP9") {
        Box::new(RtpVp9Sequencer::new_passthru())
    } else {
        Box::new(RtpH264Sequencer::new(
            PacketizationMode::NonInterleaved,
            Default::default(),
            None,
            None,
        ))
    }
}

fn create_webrtc_video_packetizer(
    codec_name: &str,
    ssrc: u32,
    payload_type: u8,
) -> Box<dyn RtpTrivialPacketPacketizer + Send + Sync> {
    if codec_name.eq_ignore_ascii_case("H265") || codec_name.eq_ignore_ascii_case("HEVC") {
        Box::new(RtpHevcPacketizer::new(WEBRTC_MTU, ssrc, payload_type))
    } else if codec_name.eq_ignore_ascii_case("AV1") {
        Box::new(RtpAv1Packetizer::new(WEBRTC_MTU, ssrc, payload_type))
    } else if codec_name.eq_ignore_ascii_case("VP8") {
        Box::new(RtpVp8Packetizer::new(WEBRTC_MTU, ssrc, payload_type))
    } else if codec_name.eq_ignore_ascii_case("VP9") {
        Box::new(RtpVp9Packetizer::new(WEBRTC_MTU, ssrc, payload_type))
    } else {
        let mut pkt =
            RtpH264PacketPacketizer::new(WEBRTC_MTU, PacketizationMode::NonInterleaved, ssrc);
        let mut hdr = pkt.rtp_header().clone();
        hdr.payload_type = payload_type;
        pkt.set_rtp_header(hdr);
        Box::new(pkt)
    }
}

fn negotiated_video_codec_common(codec_name: &str) -> VideoCodecCommon {
    if codec_name.eq_ignore_ascii_case("H265") || codec_name.eq_ignore_ascii_case("HEVC") {
        VideoCodecCommon::HEVC
    } else if codec_name.eq_ignore_ascii_case("AV1") {
        VideoCodecCommon::AV1
    } else if codec_name.eq_ignore_ascii_case("VP8") {
        VideoCodecCommon::VP8
    } else if codec_name.eq_ignore_ascii_case("VP9") {
        VideoCodecCommon::VP9
    } else {
        VideoCodecCommon::AVC
    }
}

struct InboundVideoLayer {
    layer_id: Option<String>,
    rid: String,
    paused: bool,
    local_rx_ssrc: u32,
    primary_ssrc: Option<u32>,
    rtx_ssrc: Option<u32>,
    pkt_sequencer: RtpTrivialSequencer,
    gap_watchdog: SequencerGapWatchdog,
    video_sequencer: Box<dyn RtpBufferedSequencer + Send + Sync>,
    ts_anchor: Option<(u32, u64)>,
    last_config_sig: Option<Vec<u8>>,
    width: Option<u32>,
    height: Option<u32>,
}

impl InboundVideoLayer {
    #[allow(clippy::too_many_arguments)]
    fn new(
        codec_name: &str,
        layer_id: Option<String>,
        rid: String,
        paused: bool,
        local_rx_ssrc: u32,
        primary_ssrc: Option<u32>,
        rtx_ssrc: Option<u32>,
        (width, height): (Option<u32>, Option<u32>),
    ) -> Self {
        Self {
            layer_id,
            rid,
            paused,
            local_rx_ssrc,
            primary_ssrc,
            rtx_ssrc,
            pkt_sequencer: RtpTrivialSequencer::new_realtime(128),
            gap_watchdog: SequencerGapWatchdog::new(Duration::from_millis(200)),
            video_sequencer: create_webrtc_video_sequencer(codec_name),
            ts_anchor: None,
            last_config_sig: None,
            width,
            height,
        }
    }
}

/// Pure Sans-I/O WebRTC WHIP / WHEP peer engine.
pub struct WebRtcPeerEngine {
    session_id: String,
    role: SessionRole,
    clock_anchor: ClockAnchor,
    ice: IceAgent,
    cert_for_reinit: DtlsCertificate,
    dtls: DtlsSession,
    srtp: Option<SrtpContextPair>,
    negotiated: NegotiatedSession,
    selected_pair: Option<SelectedPair>,
    bound_udp_peer: Option<SocketAddr>,

    mux_engine: RtpMuxedEngine,
    twcc_receiver: TwccReceiver,
    outbound_twcc_seq: u16,
    video_layers: Vec<InboundVideoLayer>,
    audio_sequencer: RtpOpusSequencer,
    session_media_epoch: Option<Instant>,
    audio_ts_anchor: Option<(u32, u64)>,
    remote_video_ssrc: Option<u32>,
    remote_audio_ssrc: Option<u32>,
    initial_remb_sent: bool,
    video_packetizer: Option<Box<dyn RtpTrivialPacketPacketizer + Send + Sync>>,
    audio_packetizer: Option<RtpOpusPacketizer>,
    whep_available_layers: Vec<String>,
    whep_active_layer: Option<String>,
    whep_target_layer: Option<String>,
    whep_layer_switches: u64,
    last_whep_video_ts_ms: Option<u64>,
    srtp_ready_notified: bool,
    dtls_fingerprint_verified: bool,
    closed: bool,
    next_maintenance_at: Instant,
    next_rtcp_report_at: Instant,
    obs: WebRtcSessionObs,
    transmits: VecDeque<PeerTransmit>,
    events: VecDeque<WebRtcPeerEvent>,
}

impl WebRtcPeerEngine {
    pub fn new(
        session_id: String,
        clock_anchor: ClockAnchor,
        ice: IceAgent,
        cert: DtlsCertificate,
        negotiated: NegotiatedSession,
        whep_initial_layers: (Vec<String>, Option<String>),
        obs: WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        let now = clock_anchor.mono;
        let dtls = match negotiated.dtls_setup {
            SetupRole::Active => DtlsSession::new_client(cert.clone(), now)?,
            _ => DtlsSession::new_server(cert.clone(), now)?,
        };
        let role = negotiated.role;

        let mut mux_engine = RtpMuxedEngine::with_clock_anchor(clock_anchor);
        let mut video_packetizer = None;
        let mut audio_packetizer = None;
        let mut video_layers = Vec::new();
        let mut events = VecDeque::new();
        let remote_video_ssrc = negotiated.video.as_ref().and_then(|v| v.remote_ssrc);
        let remote_audio_ssrc = negotiated.audio.as_ref().and_then(|a| a.remote_ssrc);

        if let Some(ref v) = negotiated.video {
            mux_engine.add_track(v.ssrc, 90_000, 2_000_000, Some("yams-video".into()), 512);
            mux_engine.set_track_codec(v.ssrc, v.payload_type, &v.codec_name);
            if role == SessionRole::WhipPublish {
                if v.simulcast_layers.is_empty() {
                    if let Some(rem_v) = v.remote_ssrc {
                        mux_engine.add_track(rem_v, 90_000, 2_000_000, None, 256);
                        mux_engine.set_track_codec(rem_v, v.payload_type, &v.codec_name);
                    }
                    if let Some(rtx) = v.rtx {
                        mux_engine.configure_inbound_rtx(v.ssrc, rtx.payload_type, rtx.remote_ssrc);
                    }
                    video_layers.push(InboundVideoLayer::new(
                        &v.codec_name,
                        None,
                        "main".to_owned(),
                        false,
                        v.ssrc,
                        v.remote_ssrc,
                        v.rtx.and_then(|r| r.remote_ssrc),
                        (None, None),
                    ));
                } else {
                    for (idx, sim_layer) in v.simulcast_layers.iter().enumerate() {
                        let local_rx_ssrc = v.ssrc.wrapping_add((idx as u32) * 2);
                        if idx > 0 {
                            mux_engine.add_track(
                                local_rx_ssrc,
                                90_000,
                                2_000_000,
                                Some(format!("yams-video-{}", sim_layer.rid)),
                                256,
                            );
                            mux_engine.set_track_codec(
                                local_rx_ssrc,
                                v.payload_type,
                                &v.codec_name,
                            );
                        }
                        if let Some(rem_v) = sim_layer.ssrc {
                            mux_engine.add_track(rem_v, 90_000, 2_000_000, None, 256);
                            mux_engine.set_track_codec(rem_v, v.payload_type, &v.codec_name);
                        }
                        if let Some(rtx) = v.rtx {
                            mux_engine.configure_inbound_rtx(
                                local_rx_ssrc,
                                rtx.payload_type,
                                sim_layer.rtx_ssrc,
                            );
                        }
                        video_layers.push(InboundVideoLayer::new(
                            &v.codec_name,
                            Some(sim_layer.rid.clone()),
                            sim_layer.rid.clone(),
                            sim_layer.paused,
                            local_rx_ssrc,
                            sim_layer.ssrc,
                            sim_layer.rtx_ssrc,
                            (sim_layer.max_width, sim_layer.max_height),
                        ));
                    }
                }
            } else if role == SessionRole::WhepPlay {
                if let Some(rtx) = v.rtx {
                    mux_engine.configure_outbound_rtx(
                        v.ssrc,
                        rtx.ssrc,
                        rtx.payload_type,
                        90_000,
                        Some("yams-video".into()),
                    );
                }
                video_packetizer = Some(create_webrtc_video_packetizer(
                    &v.codec_name,
                    v.ssrc,
                    v.payload_type,
                ));
            }
        }

        if let Some(ref a) = negotiated.audio {
            mux_engine.add_track(
                a.ssrc,
                OPUS_RTP_CLOCK_RATE,
                128_000,
                Some("yams-audio".into()),
                256,
            );
            mux_engine.set_track_codec(a.ssrc, a.payload_type, "opus");
            if role == SessionRole::WhepPlay {
                let hdr = RtpHeaderBuilder::new()
                    .version(2)
                    .payload_type(a.payload_type)
                    .ssrc(a.ssrc)
                    .build();
                audio_packetizer = Some(RtpOpusPacketizer::new(hdr));
            } else if role == SessionRole::WhipPublish {
                let opus_cfg = a
                    .fmtp
                    .as_deref()
                    .and_then(|s| s.parse::<RtpOpusFmtp>().ok())
                    .map_or_else(OpusConfig::default, |f| f.to_opus_config());
                events.push_back(WebRtcPeerEvent::IngressMediaFrame(
                    MediaFrame::AudioConfig {
                        timestamp_nano: 0,
                        audio_format: AudioFormat {
                            sample_rate: opus_cfg.sample_rate,
                            sample_format: SampleFormat::S16,
                            channels: opus_cfg.channels,
                        },
                        config: Box::new(AudioConfig::Opus(opus_cfg)),
                    },
                ));
            }
        }

        let (whep_available_layers, whep_initial_target) = whep_initial_layers;
        if role == SessionRole::WhepPlay && !whep_available_layers.is_empty() {
            obs.on_whep_layer_state(
                whep_available_layers.clone(),
                None,
                whep_initial_target.clone(),
                0,
                false,
            );
        }

        Ok(Self {
            session_id,
            role,
            clock_anchor,
            ice,
            cert_for_reinit: cert,
            dtls,
            srtp: None,
            negotiated,
            selected_pair: None,
            bound_udp_peer: None,
            mux_engine,
            twcc_receiver: TwccReceiver::new(),
            outbound_twcc_seq: 0,
            video_layers,
            audio_sequencer: RtpOpusSequencer::new(256, 1),
            session_media_epoch: None,
            audio_ts_anchor: None,
            remote_video_ssrc,
            remote_audio_ssrc,
            initial_remb_sent: false,
            video_packetizer,
            audio_packetizer,
            whep_available_layers,
            whep_active_layer: None,
            whep_target_layer: whep_initial_target,
            whep_layer_switches: 0,
            last_whep_video_ts_ms: None,
            srtp_ready_notified: false,
            dtls_fingerprint_verified: false,
            closed: false,
            next_maintenance_at: now + MAINTENANCE_INTERVAL,
            next_rtcp_report_at: now + RTCP_REPORT_INTERVAL,
            obs,
            transmits: VecDeque::new(),
            events,
        })
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[inline]
    pub fn role(&self) -> SessionRole {
        self.role
    }

    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    #[inline]
    pub fn is_srtp_ready(&self) -> bool {
        self.srtp.is_some()
    }

    #[inline]
    pub fn is_dtls_server(&self) -> bool {
        self.dtls.is_server()
    }

    #[inline]
    pub fn has_turn_servers(&self) -> bool {
        self.ice.has_turn_servers()
    }

    #[inline]
    pub fn is_turn_server(&self, addr: SocketAddr) -> bool {
        self.ice.is_turn_server(addr)
    }

    #[inline]
    pub fn pop_transmit(&mut self) -> Option<PeerTransmit> {
        self.transmits.pop_front()
    }

    #[inline]
    pub fn pop_event(&mut self) -> Option<WebRtcPeerEvent> {
        self.events.pop_front()
    }

    #[inline]
    pub fn on_tcp_media_dropped(&self) {
        self.obs.on_tcp_tx_dropped();
    }

    /// Kick off initial ICE candidate gathering and remote candidate checklist formation at `now`.
    pub fn start(&mut self, now: Instant) -> WebRtcServerResult<()> {
        self.obs.on_session_start();
        if self.closed {
            return Ok(());
        }
        let gather_poll = self.ice.start_gathering(now);
        self.process_ice_poll(now, gather_poll)?;

        if !self.negotiated.remote_candidates.is_empty() {
            let initial_cands = self.negotiated.remote_candidates.clone();
            let cand_poll = self.ice.add_remote_candidates(now, &initial_cands);
            self.process_ice_poll(now, cand_poll)?;
        }
        Ok(())
    }

    /// Return the earliest monotonic deadline across ICE, DTLS flight retransmission,
    /// WHIP sequence-gap watchdogs, NACK/TWCC maintenance, and periodic RTCP reporting.
    pub fn poll_timeout(&self) -> Option<Instant> {
        if self.closed {
            return None;
        }
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(t),
                None => t,
            });
        };

        if let Some(t) = self.ice.next_timeout() {
            consider(t);
        }
        if !self.dtls.is_connected()
            && self.selected_pair.is_some()
            && let Some(t) = self.dtls.next_timeout()
        {
            consider(t);
        }
        if self.role == SessionRole::WhipPublish {
            for layer in &self.video_layers {
                if let Some(t) = layer.gap_watchdog.next_timeout() {
                    consider(t);
                }
            }
        }
        if self.srtp.is_some() {
            consider(self.next_maintenance_at);
            consider(self.next_rtcp_report_at);
        }

        earliest
    }

    /// Advance all due protocol timers at `now`.
    pub fn handle_timeout(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if self.closed {
            return Ok(());
        }

        if self.ice.next_timeout().is_some_and(|d| now >= d) {
            let poll = self.ice.handle_timeout(now);
            self.process_ice_poll(now, poll)?;
            if self.closed {
                return Ok(());
            }
        }

        if !self.dtls.is_connected()
            && self.selected_pair.is_some()
            && self.dtls.next_timeout().is_some_and(|d| now >= d)
        {
            let poll = self.dtls.handle_timeout(now)?;
            self.process_dtls_poll(now, poll, self.ice.peer_addr())?;
            if self.closed {
                return Ok(());
            }
        }

        if self.role == SessionRole::WhipPublish {
            let layer_cnt = self.video_layers.len();
            for idx in 0..layer_cnt {
                let timed_out_pkts = {
                    let layer = &mut self.video_layers[idx];
                    layer
                        .gap_watchdog
                        .observe_and_poll(now, &mut layer.pkt_sequencer)
                };
                if !timed_out_pkts.is_empty() {
                    self.feed_layer_sequencer(now, idx, timed_out_pkts);
                }
            }
        }

        if self.srtp.is_some() && now >= self.next_maintenance_at {
            self.next_maintenance_at = now + MAINTENANCE_INTERVAL;
            if self.role == SessionRole::WhipPublish {
                self.maybe_send_all_video_nacks(now)?;
                self.maybe_send_twcc_feedback(now)?;
            }
            self.refresh_obs_tracks(now);
        }

        if self.srtp.is_some() && now >= self.next_rtcp_report_at {
            self.next_rtcp_report_at = now + RTCP_REPORT_INTERVAL;
            self.send_periodic_rtcp_reports(now)?;
            self.refresh_obs_tracks(now);
        }

        Ok(())
    }

    /// Process an inbound UDP, ICE-TCP, or TURN server packet at `now`.
    pub fn handle_packet(
        &mut self,
        now: Instant,
        transport_id: TransportId,
        src_addr: SocketAddr,
        data: &[u8],
    ) -> WebRtcServerResult<()> {
        if self.closed {
            return Ok(());
        }

        if self.ice.is_turn_server(src_addr) {
            let out = self.ice.handle_packet(now, transport_id, src_addr, data);
            self.obs.on_stun_rx(now, &self.ice);
            self.process_ice_poll(now, out.poll)?;
            for (_relay_idx, peer_addr, inner) in out.unwrapped_turn_packets {
                self.dispatch_non_stun_payload(now, &inner, Some(peer_addr))?;
            }
            return Ok(());
        }

        match demux_packet(data) {
            DemuxKind::Stun => {
                let out = self.ice.handle_packet(now, transport_id, src_addr, data);
                self.obs.on_stun_rx(now, &self.ice);
                self.process_ice_poll(now, out.poll)?;
                for (_relay_idx, peer_addr, inner) in out.unwrapped_turn_packets {
                    self.dispatch_non_stun_payload(now, &inner, Some(peer_addr))?;
                }
            }
            DemuxKind::Dtls | DemuxKind::RtpOrRtcp => {
                self.dispatch_non_stun_payload(now, data, Some(src_addr))?;
            }
            DemuxKind::Unknown => {}
        }
        Ok(())
    }

    /// Process a WHIP/WHEP HTTP `PATCH` payload (Trickle ICE, ICE Restart, or WHEP SDP Answer).
    pub fn handle_patch(
        &mut self,
        now: Instant,
        if_match: Option<String>,
        payload: WebRtcPatchPayload,
    ) -> Result<WebRtcPatchSessionResponse, WebRtcSignalingError> {
        let normalized_if_match = if_match
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s == "*" {
                    "*".to_owned()
                } else {
                    s.trim_matches('"').to_owned()
                }
            });

        match payload {
            WebRtcPatchPayload::TrickleIceSdpFrag(body) => {
                let frag =
                    TrickleIceSdpFrag::parse(&body).map_err(WebRtcSignalingError::BadRequest)?;

                let cur_rem_ufrag = self.negotiated.remote_ufrag.as_str();
                let cur_rem_pwd = self.negotiated.remote_pwd.as_str();

                let ufrag_changed = frag
                    .ice_ufrag
                    .as_deref()
                    .is_some_and(|u| !cur_rem_ufrag.is_empty() && u != cur_rem_ufrag);
                let pwd_changed = frag
                    .ice_pwd
                    .as_deref()
                    .is_some_and(|p| !cur_rem_pwd.is_empty() && p != cur_rem_pwd);

                if ufrag_changed != pwd_changed {
                    return Err(WebRtcSignalingError::BadRequest(
                        "ICE restart requires both updated ice-ufrag and ice-pwd".into(),
                    ));
                }

                if ufrag_changed && pwd_changed {
                    match normalized_if_match.as_deref() {
                        None => {
                            return Err(WebRtcSignalingError::PreconditionRequired(
                                "ICE restart requires If-Match header".into(),
                            ));
                        }
                        Some("*") => {
                            return Err(WebRtcSignalingError::PreconditionFailed(
                                "wildcard If-Match is not allowed for ICE restart".into(),
                            ));
                        }
                        Some(tag) if tag != self.ice.local_ufrag() => {
                            return Err(WebRtcSignalingError::PreconditionFailed(
                                "ETag mismatch".into(),
                            ));
                        }
                        Some(_) => {}
                    }

                    let new_rem_ufrag = frag.ice_ufrag.expect("checked Some");
                    let new_rem_pwd = frag.ice_pwd.expect("checked Some");
                    let old_local_ufrag = self.ice.local_ufrag().to_owned();

                    let (new_creds, poll) = self.ice.restart_ice(
                        now,
                        new_rem_ufrag.clone(),
                        new_rem_pwd.clone(),
                        &frag.candidates,
                    );
                    self.negotiated.remote_ufrag = new_rem_ufrag;
                    self.negotiated.remote_pwd = new_rem_pwd;

                    self.events
                        .push_back(WebRtcPeerEvent::UfragRotated(new_creds.ufrag.clone()));
                    self.obs.on_ice_restarted(
                        &old_local_ufrag,
                        &new_creds.ufrag,
                        &self.negotiated.remote_ufrag,
                    );
                    self.obs
                        .on_signaling_updated(&new_creds.ufrag, &self.negotiated);
                    let _ = self.process_ice_poll(now, poll);

                    let mid = self
                        .negotiated
                        .video
                        .as_ref()
                        .map(|v| v.mid.clone())
                        .or_else(|| self.negotiated.audio.as_ref().map(|a| a.mid.clone()))
                        .or(frag.mid)
                        .unwrap_or_else(|| "0".to_owned());
                    let resp_frag = TrickleIceSdpFrag {
                        ice_ufrag: Some(new_creds.ufrag.clone()),
                        ice_pwd: Some(new_creds.pwd),
                        mid: Some(mid),
                        candidates: self.ice.local_candidates().cloned().collect(),
                        end_of_candidates: self.ice.mode() == IceMode::Lite,
                    };

                    Ok(WebRtcPatchSessionResponse::IceRestart {
                        sdpfrag: resp_frag.to_sdpfrag_string(),
                        new_etag: new_creds.ufrag,
                    })
                } else {
                    if let Some(ref tag) = normalized_if_match
                        && tag != "*"
                        && tag != self.ice.local_ufrag()
                    {
                        return Err(WebRtcSignalingError::PreconditionFailed(
                            "ETag mismatch".into(),
                        ));
                    }

                    if !frag.candidates.is_empty() {
                        let poll = self.ice.add_remote_candidates(now, &frag.candidates);
                        let _ = self.process_ice_poll(now, poll);
                    }
                    Ok(WebRtcPatchSessionResponse::NoContent)
                }
            }
            WebRtcPatchPayload::AnswerSdp(answer_sdp) => {
                if self.role != SessionRole::WhepPlay || !self.negotiated.remote_ufrag.is_empty() {
                    return Err(WebRtcSignalingError::BadRequest(
                        "session does not expect an SDP answer".into(),
                    ));
                }
                if let Some(ref tag) = normalized_if_match
                    && tag != "*"
                    && tag != self.ice.local_ufrag()
                {
                    return Err(WebRtcSignalingError::PreconditionFailed(
                        "ETag mismatch".into(),
                    ));
                }

                apply_whep_answer(&mut self.negotiated, &answer_sdp)
                    .map_err(|e| WebRtcSignalingError::BadRequest(e.to_string()))?;

                self.ice.set_remote_credentials(
                    self.negotiated.remote_ufrag.clone(),
                    self.negotiated.remote_pwd.clone(),
                );
                if let Some(ref v) = self.negotiated.video {
                    if let Some(rtx) = v.rtx {
                        self.mux_engine.configure_outbound_rtx(
                            v.ssrc,
                            rtx.ssrc,
                            rtx.payload_type,
                            90_000,
                            Some("yams-video".into()),
                        );
                    } else {
                        self.mux_engine.clear_outbound_rtx(v.ssrc);
                    }
                } else {
                    self.video_packetizer = None;
                }
                if self.negotiated.audio.is_none() {
                    self.audio_packetizer = None;
                }
                if self.negotiated.dtls_setup == SetupRole::Active && self.dtls.is_server() {
                    self.dtls = DtlsSession::new_client(self.cert_for_reinit.clone(), now)
                        .map_err(|e| WebRtcSignalingError::Internal(e.to_string()))?;
                }
                self.obs
                    .on_signaling_updated(self.ice.local_ufrag(), &self.negotiated);

                if !self.negotiated.remote_candidates.is_empty() {
                    let cands = self.negotiated.remote_candidates.clone();
                    let poll = self.ice.add_remote_candidates(now, &cands);
                    let _ = self.process_ice_poll(now, poll);
                }
                if !self.dtls.is_server()
                    && !self.dtls.is_connected()
                    && self.selected_pair.is_some()
                    && let Ok(dtls_poll) = self.dtls.handle_timeout(now)
                {
                    let _ = self.process_dtls_poll(now, dtls_poll, self.ice.peer_addr());
                }

                Ok(WebRtcPatchSessionResponse::NoContent)
            }
        }
    }

    /// Apply a Simulcast layer-selection outcome reported by `StreamCenter`.
    pub fn apply_selected_layer_result(
        &mut self,
        res: &LayerSelectionResult,
    ) -> WebRtcSelectLayerResponse {
        self.whep_available_layers = res.available_layers.clone();
        if let Some(ref active) = res.active_layer {
            self.whep_active_layer = Some(active.clone());
        }
        self.whep_target_layer = res.target_layer.clone();
        self.obs.on_whep_layer_state(
            self.whep_available_layers.clone(),
            self.whep_active_layer.clone(),
            self.whep_target_layer.clone(),
            self.whep_layer_switches,
            false,
        );
        WebRtcSelectLayerResponse {
            active_layer: self.whep_active_layer.clone(),
            target_layer: self.whep_target_layer.clone(),
            available_layers: self.whep_available_layers.clone(),
            switch_count: self.whep_layer_switches,
        }
    }

    /// Send an encrypted RTCP `PLI` compound packet toward the WHIP publisher.
    pub fn request_publisher_keyframe(
        &mut self,
        now: Instant,
        target_layer: Option<&str>,
    ) -> WebRtcServerResult<()> {
        if self.srtp.is_none() {
            return Ok(());
        }
        let targets: Vec<(u32, u32)> = self
            .video_layers
            .iter()
            .filter(|l| target_layer.is_none_or(|rid| l.rid == rid))
            .filter_map(|l| l.primary_ssrc.map(|ms| (l.local_rx_ssrc, ms)))
            .collect();
        for (sender_ssrc, media_ssrc) in targets {
            self.mux_engine.record_pli_sent(sender_ssrc);
            self.obs.on_pli_tx(media_ssrc);
            let pli = RtpMuxedEngine::build_pli(sender_ssrc, media_ssrc);
            let compound = RtcpCompoundPacket::builder()
                .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)))
                .build()?;
            self.send_rtcp_compound(now, &compound)?;
        }
        Ok(())
    }

    /// Packetize, header-extend, SRTP-encrypt, and queue an outbound `MediaFrame` on WHEP egress.
    pub fn push_egress_frame(&mut self, now: Instant, frame: MediaFrame) -> WebRtcServerResult<()> {
        if let Some(rid) = frame.video_layer() {
            self.update_whep_active_layer(rid);
        }
        if matches!(frame, MediaFrame::VideoConfig { .. }) {
            if let Some(item) = rtp_adapter::media_frame_to_rtp_packetizer_item(frame)
                && let Some(ref mut pkt) = self.video_packetizer
            {
                let _ = pkt.packetize(item);
            }
            return Ok(());
        }
        if self.srtp.is_none() {
            return Ok(());
        }

        if let MediaFrame::Audio { frame_info, .. } = &frame
            && frame_info.codec_id != codec_common::audio::AudioCodecCommon::OPUS
        {
            return Ok(());
        }
        if let MediaFrame::Video { frame_info, .. } = &frame
            && let Some(ref v) = self.negotiated.video
            && frame_info.codec_id != negotiated_video_codec_common(&v.codec_name)
        {
            return Ok(());
        }

        let ingested_at = frame.ingested_at();
        let is_video = frame.is_video() && !frame.is_sequence_header();
        let is_keyframe = frame.is_video_key_frame();

        let mut ts_ms = match &frame {
            MediaFrame::Video { frame_info, .. } => frame_info.timestamp.pts_ms(),
            MediaFrame::Audio { frame_info, .. } => frame_info.timestamp_nano / 1_000_000,
            MediaFrame::VideoConfig { timestamp_nano, .. } => timestamp_nano / 1_000_000,
            _ => return Ok(()),
        };
        if is_video {
            if let Some(prev) = self.last_whep_video_ts_ms
                && ts_ms <= prev
            {
                ts_ms = prev + 1;
            }
            self.last_whep_video_ts_ms = Some(ts_ms);
        }

        let Some(item) = rtp_adapter::media_frame_to_rtp_packetizer_item(frame) else {
            return Ok(());
        };

        let mut packets = Vec::new();
        match item {
            RtpPacketizerItem::Video(_) => {
                if let Some(ref mut pkt) = self.video_packetizer {
                    pkt.set_frame_timestamp(ts_ms);
                    if pkt.packetize(item).is_ok()
                        && let Ok(built) = pkt.build()
                    {
                        packets.extend(built);
                    }
                }
            }
            RtpPacketizerItem::Audio(_) => {
                if let Some(ref mut pkt) = self.audio_packetizer {
                    pkt.set_frame_timestamp(ts_ms);
                    if pkt.packetize(item).is_ok()
                        && let Ok(built) = pkt.build()
                    {
                        packets.extend(built);
                    }
                }
            }
        }

        if packets.is_empty() {
            return Ok(());
        }

        let wall_now = self.clock_anchor.wall_at(now);
        for mut rtp in packets {
            self.attach_rtp_header_extensions(&mut rtp, wall_now);
            self.send_rtp_packet(now, &rtp, true)?;
        }

        self.obs.on_egress_frame_sent(
            now,
            ingested_at,
            is_video,
            is_keyframe,
            &self.mux_engine,
            &self.negotiated,
        );
        Ok(())
    }

    /// Finalize observability metrics and extract routing keys to clean up on session exit.
    pub fn finish(
        &mut self,
        now: Instant,
        reason_override: Option<&'static str>,
    ) -> WebRtcCloseSummary {
        if let Some(reason) = reason_override {
            self.obs.close_reason = reason;
        }
        self.closed = true;
        let samples = self.build_simulcast_obs_samples();
        self.obs.close(
            now,
            &self.mux_engine,
            &self.negotiated,
            self.remote_video_ssrc,
            self.remote_audio_ssrc,
            &samples,
        );
        WebRtcCloseSummary {
            session_tag: self.ice.session_tag(),
            ufrags: self.ice.active_local_ufrags(),
            bound_udp_peer: self.bound_udp_peer,
        }
    }

    fn dispatch_non_stun_payload(
        &mut self,
        now: Instant,
        data: &[u8],
        fallback_peer_addr: Option<SocketAddr>,
    ) -> WebRtcServerResult<()> {
        match demux_packet(data) {
            DemuxKind::Dtls => {
                self.obs.on_dtls_packet_rx(now);
                let poll = self.dtls.handle_packet(now, data)?;
                self.process_dtls_poll(now, poll, fallback_peer_addr)?;
            }
            DemuxKind::RtpOrRtcp => {
                if self.srtp.is_none() {
                    return Ok(());
                }
                self.handle_srtp_or_srtcp(now, data)?;
            }
            DemuxKind::Stun | DemuxKind::Unknown => {}
        }
        Ok(())
    }

    fn process_ice_poll(&mut self, now: Instant, poll: IcePoll) -> WebRtcServerResult<()> {
        if !poll.transmits.is_empty() {
            self.obs.on_stun_tx(poll.transmits.len());
            for tx in poll.transmits {
                self.transmits.push_back(PeerTransmit {
                    transport_id: tx.transport_id,
                    dst: tx.dst,
                    is_media: false,
                    bytes: tx.bytes,
                });
            }
        }

        self.obs.on_ice_events(now, &self.ice, &poll.events);

        let mut newly_bound_first_time = false;
        for ev in poll.events {
            match ev {
                IceEvent::SelectedPairUpdated { prev, current } => {
                    if prev.is_none() {
                        newly_bound_first_time = true;
                    }
                    if matches!(
                        current.transport_id,
                        TransportId::UdpV4 | TransportId::UdpV6
                    ) && self.bound_udp_peer != Some(current.peer_addr)
                    {
                        self.bound_udp_peer = Some(current.peer_addr);
                        self.events
                            .push_back(WebRtcPeerEvent::PeerAddrBound(current.peer_addr));
                    }
                    self.selected_pair = Some(current);
                }
                IceEvent::PreviousUfragRetired(old_ufrag) => {
                    self.events
                        .push_back(WebRtcPeerEvent::UfragRetired(old_ufrag));
                }
                IceEvent::EstablishTimedOut => {
                    tracing::info!(
                        session_id = %self.session_id,
                        "ICE connectivity establishment timed out"
                    );
                    self.mark_closed("ice_connect_timeout");
                }
                IceEvent::ConsentExpired => {
                    tracing::info!(
                        session_id = %self.session_id,
                        "ICE RFC 7675 consent freshness expired"
                    );
                    self.mark_closed("ice_consent_expired");
                }
                _ => {}
            }
        }

        if !self.closed
            && newly_bound_first_time
            && !self.dtls.is_server()
            && !self.dtls.is_connected()
        {
            let dtls_poll = self.dtls.handle_timeout(now)?;
            self.process_dtls_poll(now, dtls_poll, self.ice.peer_addr())?;
        }

        Ok(())
    }

    fn process_dtls_poll(
        &mut self,
        now: Instant,
        poll: DtlsPollResult,
        fallback_peer_addr: Option<SocketAddr>,
    ) -> WebRtcServerResult<()> {
        if let Some(ref peer_fp) = poll.peer_fingerprint {
            self.verify_peer_fingerprint(peer_fp)?;
        }
        for out in poll.outgoing_packets {
            self.queue_peer_packet(now, Bytes::from(out), false, fallback_peer_addr);
        }
        if poll.closed {
            tracing::info!(
                session_id = %self.session_id,
                "DTLS close_notify received, terminating session"
            );
            self.obs.on_dtls_closed();
            self.mark_closed("dtls_close_notify");
            return Ok(());
        }
        if let Some((km, profile)) = poll.srtp_keys {
            if !self.dtls_fingerprint_verified {
                tracing::error!(
                    session_id = %self.session_id,
                    "DTLS-SRTP keying material exported without verified peer certificate fingerprint, aborting session"
                );
                self.mark_closed("dtls_fingerprint_mismatch");
                return Err(WebRtcServerError::Dtls(
                    "peer certificate fingerprint not verified".into(),
                ));
            }
            self.obs.on_dtls_connected(
                now,
                profile,
                self.dtls.peer_fingerprint(),
                self.negotiated.remote_fingerprint.as_deref(),
            );
            tracing::info!(
                session_id = %self.session_id,
                profile = %profile,
                is_dtls_server = self.dtls.is_server(),
                "DTLS-SRTP keying material exported"
            );
            self.srtp = Some(SrtpContextPair::from_dtls_keying_material(
                &km,
                profile,
                self.dtls.is_server(),
            )?);
            self.next_maintenance_at = now + MAINTENANCE_INTERVAL;
            self.next_rtcp_report_at = now + RTCP_REPORT_INTERVAL;

            if self.role == SessionRole::WhepPlay && !self.srtp_ready_notified {
                self.srtp_ready_notified = true;
                self.events.push_back(WebRtcPeerEvent::RequestKeyFrame);
            }
        }
        Ok(())
    }

    fn verify_peer_fingerprint(&mut self, actual_fp: &str) -> WebRtcServerResult<()> {
        match self.negotiated.remote_fingerprint.as_deref() {
            Some(expected) if expected.eq_ignore_ascii_case(actual_fp) => {
                self.dtls_fingerprint_verified = true;
                tracing::debug!(
                    session_id = %self.session_id,
                    fingerprint = %actual_fp,
                    "DTLS peer certificate fingerprint verified"
                );
                Ok(())
            }
            Some(expected) => {
                let err_msg = format!(
                    "DTLS peer fingerprint mismatch: expected {}, got {}",
                    expected, actual_fp
                );
                tracing::error!(
                    session_id = %self.session_id,
                    expected = %expected,
                    actual = %actual_fp,
                    "DTLS peer certificate fingerprint mismatch, aborting session"
                );
                self.mark_closed("dtls_fingerprint_mismatch");
                Err(WebRtcServerError::Dtls(err_msg))
            }
            None => {
                tracing::error!(
                    session_id = %self.session_id,
                    actual = %actual_fp,
                    "SDP offer missing a=fingerprint, cannot verify DTLS peer certificate"
                );
                self.mark_closed("dtls_fingerprint_missing");
                Err(WebRtcServerError::Dtls(
                    "missing expected remote fingerprint in SDP offer".into(),
                ))
            }
        }
    }

    fn mark_closed(&mut self, reason: &'static str) {
        if !self.closed {
            self.obs.close_reason = reason;
            self.closed = true;
            self.events.push_back(WebRtcPeerEvent::Closed(reason));
        }
    }

    fn queue_peer_packet(
        &mut self,
        now: Instant,
        payload: Bytes,
        is_media: bool,
        fallback_peer_addr: Option<SocketAddr>,
    ) {
        if let Some((sel_tid, sel_peer_addr)) = self
            .selected_pair
            .as_ref()
            .map(|s| (s.transport_id, s.peer_addr))
        {
            match sel_tid {
                TransportId::TurnRelay(relay_index) => {
                    if let Some((_tid, turn_server_addr, pkts)) =
                        self.ice
                            .wrap_turn_payload(now, relay_index, sel_peer_addr, &payload)
                    {
                        for pkt in pkts {
                            self.transmits.push_back(PeerTransmit {
                                transport_id: TransportId::TurnRelay(relay_index),
                                dst: turn_server_addr,
                                is_media,
                                bytes: pkt,
                            });
                        }
                    }
                }
                other_tid => {
                    self.transmits.push_back(PeerTransmit {
                        transport_id: other_tid,
                        dst: sel_peer_addr,
                        is_media,
                        bytes: payload,
                    });
                }
            }
        } else if !is_media && let Some(addr) = fallback_peer_addr {
            let tid = if addr.is_ipv4() {
                TransportId::UdpV4
            } else {
                TransportId::UdpV6
            };
            self.transmits.push_back(PeerTransmit {
                transport_id: tid,
                dst: addr,
                is_media: false,
                bytes: payload,
            });
        }
    }

    fn maybe_send_twcc_feedback(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if self.role != SessionRole::WhipPublish
            || self.srtp.is_none()
            || !self.negotiated.transport_cc
        {
            return Ok(());
        }
        let Some(media_ssrc) = self
            .video_layers
            .iter()
            .find_map(|l| l.primary_ssrc)
            .or(self.remote_video_ssrc)
            .or(self.remote_audio_ssrc)
        else {
            return Ok(());
        };
        let sender_ssrc = self
            .negotiated
            .video
            .as_ref()
            .or(self.negotiated.audio.as_ref())
            .map(|t| t.ssrc)
            .unwrap_or(1);
        if let Some(twcc) = self.twcc_receiver.build_feedback(sender_ssrc, media_ssrc) {
            self.obs.on_twcc_feedback_tx();
            let compound = RtcpCompoundPacket::builder()
                .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Twcc(
                    twcc,
                )))
                .build()?;
            self.send_rtcp_compound(now, &compound)?;
        }
        Ok(())
    }

    fn maybe_send_all_video_nacks(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if self.role != SessionRole::WhipPublish || self.srtp.is_none() {
            return Ok(());
        }
        let layer_cnt = self.video_layers.len();
        for idx in 0..layer_cnt {
            self.maybe_send_layer_nack(now, idx)?;
        }
        Ok(())
    }

    fn maybe_send_layer_nack(&mut self, now: Instant, layer_idx: usize) -> WebRtcServerResult<()> {
        if self.role != SessionRole::WhipPublish || self.srtp.is_none() {
            return Ok(());
        }
        let Some((local_rx_ssrc, media_ssrc)) = self
            .video_layers
            .get(layer_idx)
            .and_then(|l| l.primary_ssrc.map(|ms| (l.local_rx_ssrc, ms)))
        else {
            return Ok(());
        };
        let (maybe_nack, abandoned) = self.mux_engine.poll_nack_at(local_rx_ssrc, media_ssrc, now);
        if !abandoned.is_empty() {
            let released = {
                let layer = &mut self.video_layers[layer_idx];
                let mut out = layer.pkt_sequencer.mark_abandoned(&abandoned);
                out.extend(
                    layer
                        .gap_watchdog
                        .observe_and_poll(now, &mut layer.pkt_sequencer),
                );
                out
            };
            self.feed_layer_sequencer(now, layer_idx, released);
        }
        if let Some(nack) = maybe_nack {
            self.obs.on_nack_tx();
            let compound = RtcpCompoundPacket::builder()
                .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(
                    nack,
                )))
                .build()?;
            self.send_rtcp_compound(now, &compound)?;
        }
        Ok(())
    }

    fn send_periodic_rtcp_reports(&mut self, now: Instant) -> WebRtcServerResult<()> {
        match self.role {
            SessionRole::WhipPublish => {
                if let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) {
                    let active_media_ssrcs: Vec<u32> = self
                        .video_layers
                        .iter()
                        .filter_map(|l| l.primary_ssrc)
                        .collect();
                    let mut extra = Vec::new();
                    if !active_media_ssrcs.is_empty() {
                        let remb = RtpMuxedEngine::build_remb(
                            local_v_ssrc,
                            DEFAULT_WHIP_REMB_BITRATE_BPS,
                            active_media_ssrcs,
                        );
                        extra.push(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)));
                    }
                    if let Some(compound) =
                        self.mux_engine
                            .build_rtcp_report(local_v_ssrc, now, extra)?
                    {
                        self.send_rtcp_compound(now, &compound)?;
                    }
                    let extra_rx_ssrcs: Vec<u32> = self
                        .video_layers
                        .iter()
                        .skip(1)
                        .filter(|l| l.primary_ssrc.is_some())
                        .map(|l| l.local_rx_ssrc)
                        .collect();
                    for rx_ssrc in extra_rx_ssrcs {
                        if let Some(compound) =
                            self.mux_engine
                                .build_rtcp_report(rx_ssrc, now, Vec::new())?
                        {
                            self.send_rtcp_compound(now, &compound)?;
                        }
                    }
                }
                if let Some(ref local_a) = self.negotiated.audio
                    && let Some(compound) =
                        self.mux_engine
                            .build_rtcp_report(local_a.ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(now, &compound)?;
                }
            }
            SessionRole::WhepPlay => {
                if let Some((v_ssrc, v_rtx)) =
                    self.negotiated.video.as_ref().map(|v| (v.ssrc, v.rtx))
                {
                    if let Some(compound) =
                        self.mux_engine.build_rtcp_report(v_ssrc, now, Vec::new())?
                    {
                        self.send_rtcp_compound(now, &compound)?;
                    }
                    if let Some(rtx) = v_rtx
                        && self.mux_engine.has_sent_rtp(rtx.ssrc)
                        && let Some(rtx_compound) =
                            self.mux_engine
                                .build_rtcp_report(rtx.ssrc, now, Vec::new())?
                    {
                        self.send_rtcp_compound(now, &rtx_compound)?;
                    }
                }
                if let Some(ref local_a) = self.negotiated.audio
                    && let Some(compound) =
                        self.mux_engine
                            .build_rtcp_report(local_a.ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(now, &compound)?;
                }
            }
        }
        Ok(())
    }

    fn handle_srtp_or_srtcp(&mut self, now: Instant, raw: &[u8]) -> WebRtcServerResult<()> {
        let is_rtcp = is_rtcp_packet(raw);
        let decrypt_res = {
            let srtp = self.srtp.as_mut().expect("checked srtp.is_some()");
            if is_rtcp {
                srtp.inbound.unprotect_rtcp(raw)
            } else {
                srtp.inbound.unprotect_rtp(raw)
            }
        };

        let plaintext = match decrypt_res {
            Ok(pt) => {
                self.obs.on_srtp_unprotect_ok(is_rtcp, raw.len());
                pt
            }
            Err(err) => {
                self.obs.on_srtp_unprotect_err(is_rtcp);
                return Err(err);
            }
        };

        let out = self.mux_engine.on_incoming_packet(&plaintext, now)?;

        match out {
            MuxedPacketOutput::Rtp(rtp_pkt) => {
                if self.role == SessionRole::WhipPublish {
                    self.handle_incoming_whip_rtp(now, rtp_pkt);
                    self.refresh_obs_tracks(now);
                }
            }
            MuxedPacketOutput::Rtcp {
                feedback_events, ..
            } => {
                for ev in feedback_events {
                    self.handle_rtcp_feedback(now, ev)?;
                }
                self.refresh_obs_tracks(now);
            }
            MuxedPacketOutput::Incomplete => {}
        }
        Ok(())
    }

    fn resolve_rtx_layer_index(
        &mut self,
        ssrc: u32,
        repaired_rid: Option<&str>,
        rtx_pt: u8,
    ) -> Option<usize> {
        if let Some(idx) = self
            .video_layers
            .iter()
            .position(|l| l.rtx_ssrc == Some(ssrc))
        {
            return Some(idx);
        }
        if let Some(rid) = repaired_rid
            && let Some(idx) = self.video_layers.iter().position(|l| l.rid == rid)
        {
            let local_rx_ssrc = self.video_layers[idx].local_rx_ssrc;
            self.video_layers[idx].rtx_ssrc = Some(ssrc);
            self.mux_engine
                .configure_inbound_rtx(local_rx_ssrc, rtx_pt, Some(ssrc));
            return Some(idx);
        }
        if self.video_layers.len() == 1 && self.video_layers[0].layer_id.is_none() {
            let local_rx_ssrc = self.video_layers[0].local_rx_ssrc;
            self.video_layers[0].rtx_ssrc = Some(ssrc);
            self.mux_engine
                .configure_inbound_rtx(local_rx_ssrc, rtx_pt, Some(ssrc));
            return Some(0);
        }
        None
    }

    fn resolve_primary_layer_index(&mut self, ssrc: u32, rid_ext: Option<&str>) -> Option<usize> {
        if let Some(idx) = self
            .video_layers
            .iter()
            .position(|l| l.primary_ssrc == Some(ssrc))
        {
            return Some(idx);
        }
        if let Some(rid) = rid_ext {
            if let Some(idx) = self.video_layers.iter().position(|l| l.rid == rid) {
                self.video_layers[idx].primary_ssrc = Some(ssrc);
                self.video_layers[idx].paused = false;
                return Some(idx);
            }
            if let Some(ref v) = self.negotiated.video {
                let new_idx = self.video_layers.len();
                let local_rx_ssrc = v.ssrc.wrapping_add((new_idx as u32) * 2);
                self.mux_engine.add_track(
                    local_rx_ssrc,
                    90_000,
                    2_000_000,
                    Some(format!("yams-video-{}", rid)),
                    256,
                );
                self.mux_engine
                    .set_track_codec(local_rx_ssrc, v.payload_type, &v.codec_name);
                if let Some(rtx) = v.rtx {
                    self.mux_engine
                        .configure_inbound_rtx(local_rx_ssrc, rtx.payload_type, None);
                }
                self.video_layers.push(InboundVideoLayer::new(
                    &v.codec_name,
                    Some(rid.to_owned()),
                    rid.to_owned(),
                    false,
                    local_rx_ssrc,
                    Some(ssrc),
                    None,
                    (None, None),
                ));
                return Some(new_idx);
            }
        }
        if self.video_layers.len() == 1 && self.video_layers[0].layer_id.is_none() {
            self.video_layers[0].primary_ssrc = Some(ssrc);
            return Some(0);
        }
        let unbound_active: Vec<usize> = self
            .video_layers
            .iter()
            .enumerate()
            .filter_map(|(i, l)| (l.primary_ssrc.is_none() && !l.paused).then_some(i))
            .collect();
        if unbound_active.len() == 1 {
            let idx = unbound_active[0];
            self.video_layers[idx].primary_ssrc = Some(ssrc);
            return Some(idx);
        }
        None
    }

    fn handle_incoming_whip_rtp(&mut self, now: Instant, pkt: RtpTrivialPacket) {
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc
            && let Some(payload) = pkt.header.get_extension_payload(twcc_id)
            && let Some(twcc_seq) = decode_transport_wide_cc(&payload)
        {
            self.obs.on_twcc_pkt_rx();
            self.twcc_receiver.on_packet(twcc_seq, now);
        }

        let header_mid = self
            .negotiated
            .extmap
            .mid
            .and_then(|mid_id| pkt.header.get_extension_payload(mid_id))
            .and_then(|bytes| std::str::from_utf8(&bytes).ok().map(str::to_owned));
        let header_rid = self
            .negotiated
            .extmap
            .rtp_stream_id
            .and_then(|id| pkt.header.get_extension_payload(id))
            .and_then(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()
                    .map(|s| s.trim_end_matches('\0').to_owned())
            })
            .filter(|s| !s.is_empty());
        let header_repaired_rid = self
            .negotiated
            .extmap
            .repaired_rtp_stream_id
            .and_then(|id| pkt.header.get_extension_payload(id))
            .and_then(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()
                    .map(|s| s.trim_end_matches('\0').to_owned())
            })
            .filter(|s| !s.is_empty());

        let pt = pkt.header.payload_type;
        let ssrc = pkt.header.ssrc;
        let ts = pkt.header.timestamp;

        if let Some((video_pt, rtx)) = self
            .negotiated
            .video
            .as_ref()
            .and_then(|v| v.rtx.map(|r| (v.payload_type, r)))
            && (pt == rtx.payload_type
                || header_repaired_rid.is_some()
                || self.video_layers.iter().any(|l| l.rtx_ssrc == Some(ssrc)))
        {
            if let Some(layer_idx) =
                self.resolve_rtx_layer_index(ssrc, header_repaired_rid.as_deref(), rtx.payload_type)
            {
                let local_rx_ssrc = self.video_layers[layer_idx].local_rx_ssrc;
                let primary_ssrc = self.video_layers[layer_idx].primary_ssrc;
                match self.mux_engine.process_inbound_rtx(
                    local_rx_ssrc,
                    primary_ssrc,
                    video_pt,
                    &pkt,
                    now,
                ) {
                    InboundRtxResult::PaddingProbe => {
                        self.obs.on_rtx_rx(true);
                    }
                    InboundRtxResult::Malformed => {}
                    InboundRtxResult::Recovered {
                        packet: recovered_pkt,
                        ..
                    } => {
                        self.obs.on_rtx_rx(false);
                        self.ensure_layer_ts_anchor(now, layer_idx, recovered_pkt.header.timestamp);
                        self.push_layer_rtp_packet(now, layer_idx, recovered_pkt);
                    }
                }
            }
            return;
        }

        let is_video = self.negotiated.video.as_ref().is_some_and(|v| {
            v.payload_type == pt && header_mid.as_deref().is_none_or(|m| m == v.mid)
        });
        let is_audio = !is_video
            && self.negotiated.audio.as_ref().is_some_and(|a| {
                a.payload_type == pt && header_mid.as_deref().is_none_or(|m| m == a.mid)
            });

        if is_video && let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) {
            let Some(layer_idx) = self.resolve_primary_layer_index(ssrc, header_rid.as_deref())
            else {
                return;
            };
            let local_rx_ssrc = self.video_layers[layer_idx].local_rx_ssrc;
            if self.remote_video_ssrc.is_none() || layer_idx == 0 {
                self.remote_video_ssrc = Some(ssrc);
            }
            self.mux_engine
                .record_remote_rtp_for_receiver(local_rx_ssrc, &pkt, now);
            if !self.mux_engine.has_track(ssrc) {
                let codec_label = self
                    .negotiated
                    .video
                    .as_ref()
                    .map_or("H264", |v| v.codec_name.as_str())
                    .to_owned();
                self.mux_engine
                    .add_track(ssrc, 90_000, 2_000_000, None, 256);
                self.mux_engine.set_track_codec(ssrc, pt, &codec_label);
                if let Ok(b) = pkt.encode_to_bytes() {
                    let _ = self.mux_engine.on_incoming_packet(&b, now);
                }
            }
            if !self.initial_remb_sent {
                self.initial_remb_sent = true;
                self.mux_engine
                    .record_remb_sent(local_v_ssrc, DEFAULT_WHIP_REMB_BITRATE_BPS);
                let active_ssrcs: Vec<u32> = self
                    .video_layers
                    .iter()
                    .filter_map(|l| l.primary_ssrc)
                    .collect();
                let remb = RtpMuxedEngine::build_remb(
                    local_v_ssrc,
                    DEFAULT_WHIP_REMB_BITRATE_BPS,
                    active_ssrcs,
                );
                if let Ok(compound) = RtcpCompoundPacket::builder()
                    .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)))
                    .build()
                {
                    let _ = self.send_rtcp_compound(now, &compound);
                }
            }
            self.ensure_layer_ts_anchor(now, layer_idx, ts);
            if self.mux_engine.has_pending_loss(ssrc) {
                let _ = self.maybe_send_layer_nack(now, layer_idx);
            }
            self.push_layer_rtp_packet(now, layer_idx, pkt);
        } else if is_audio
            && let Some(local_a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc)
        {
            if self.remote_audio_ssrc != Some(ssrc) {
                self.remote_audio_ssrc = Some(ssrc);
            }
            self.mux_engine
                .record_remote_rtp_for_receiver(local_a_ssrc, &pkt, now);
            let epoch = *self.session_media_epoch.get_or_insert(now);
            let (base, anchor_offset_ns) = *self.audio_ts_anchor.get_or_insert_with(|| {
                (ts, now.saturating_duration_since(epoch).as_nanos() as u64)
            });
            if let Ok(()) = self.audio_sequencer.enqueue(pkt) {
                for item in self.audio_sequencer.try_dump() {
                    let mut frame = rtp_adapter::rtp_buffer_item_to_media_frame(
                        item,
                        base,
                        OPUS_RTP_CLOCK_RATE,
                    );
                    if anchor_offset_ns > 0 {
                        let shifted = frame.get_presentation_timestamp_ns() + anchor_offset_ns;
                        frame.set_presentation_timestamp_ns(shifted);
                    }
                    self.events
                        .push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
                }
            }
        }
    }

    fn ensure_layer_ts_anchor(
        &mut self,
        now: Instant,
        layer_idx: usize,
        rtp_ts: u32,
    ) -> (u32, u64) {
        let epoch = *self.session_media_epoch.get_or_insert(now);
        let offset_ns = now.saturating_duration_since(epoch).as_nanos() as u64;
        *self.video_layers[layer_idx]
            .ts_anchor
            .get_or_insert((rtp_ts, offset_ns))
    }

    fn push_layer_rtp_packet(&mut self, now: Instant, layer_idx: usize, pkt: RtpTrivialPacket) {
        let ordered = {
            let layer = &mut self.video_layers[layer_idx];
            let _ = layer.pkt_sequencer.enqueue(pkt);
            let mut out = layer.pkt_sequencer.try_dump();
            out.extend(
                layer
                    .gap_watchdog
                    .observe_and_poll(now, &mut layer.pkt_sequencer),
            );
            out
        };
        self.feed_layer_sequencer(now, layer_idx, ordered);
    }

    fn feed_layer_sequencer(
        &mut self,
        now: Instant,
        layer_idx: usize,
        packets: Vec<RtpTrivialPacket>,
    ) {
        for pkt in packets {
            let (base, anchor_offset_ns) =
                self.ensure_layer_ts_anchor(now, layer_idx, pkt.header.timestamp);
            let layer_tag = self.video_layers[layer_idx].layer_id.clone();
            let items = {
                let layer = &mut self.video_layers[layer_idx];
                if layer.video_sequencer.enqueue(pkt).is_ok() {
                    layer.video_sequencer.try_dump()
                } else {
                    Vec::new()
                }
            };
            for item in items {
                if let Some((sig, config_frame)) = rtp_adapter::extract_inband_video_config(&item) {
                    if let MediaFrame::VideoConfig { ref config, .. } = config_frame
                        && let Some((w, h)) = config.dimensions()
                    {
                        self.video_layers[layer_idx].width = Some(w);
                        self.video_layers[layer_idx].height = Some(h);
                    }
                    let changed = self.video_layers[layer_idx]
                        .last_config_sig
                        .as_ref()
                        .is_none_or(|prev| prev.as_slice() != sig.as_slice());
                    if changed {
                        self.video_layers[layer_idx].last_config_sig = Some(sig);
                        self.obs.on_sps_pps_updated();
                        self.events.push_back(WebRtcPeerEvent::IngressMediaFrame(
                            config_frame.with_video_layer(layer_tag.clone()),
                        ));
                    }
                }
                let mut frame = rtp_adapter::rtp_buffer_item_to_media_frame(item, base, 90_000)
                    .with_video_layer(layer_tag.clone());
                if anchor_offset_ns > 0 {
                    let shifted_pts = frame.get_presentation_timestamp_ns() + anchor_offset_ns;
                    let shifted_dts = frame.get_decode_timestamp_ns() + anchor_offset_ns;
                    frame.set_presentation_timestamp_ns(shifted_pts);
                    frame.set_decode_timestamp_ns(shifted_dts);
                }
                self.events
                    .push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
            }
        }
    }

    fn handle_rtcp_feedback(
        &mut self,
        now: Instant,
        ev: RtpFeedbackEvent,
    ) -> WebRtcServerResult<()> {
        match ev {
            RtpFeedbackEvent::Nack {
                media_ssrc,
                retransmit_packets,
                is_rtx,
                ..
            } => {
                self.obs.on_nack_rx();
                let count = retransmit_packets.len() as u64;
                if count > 0 {
                    self.mux_engine.record_retransmitted(media_ssrc, count);
                }
                let wall_now = self.clock_anchor.wall_at(now);
                for mut pkt in retransmit_packets {
                    self.attach_rtp_header_extensions(&mut pkt, wall_now);
                    if is_rtx {
                        self.mux_engine.on_outgoing_rtx(media_ssrc, &pkt, now);
                        self.obs.on_rtx_tx(1);
                    }
                    self.send_rtp_packet(now, &pkt, false)?;
                }
            }
            RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                self.obs.on_pli_rx(now, media_ssrc);
                self.events.push_back(WebRtcPeerEvent::RequestKeyFrame);
            }
            RtpFeedbackEvent::Fir { media_ssrc, .. } => {
                self.obs.on_fir_rx(now, media_ssrc);
                self.events.push_back(WebRtcPeerEvent::RequestKeyFrame);
            }
        }
        Ok(())
    }

    fn update_whep_active_layer(&mut self, rid: &str) {
        if self.whep_active_layer.as_deref() == Some(rid) {
            return;
        }
        let switched = self.whep_active_layer.is_some();
        if switched {
            self.whep_layer_switches += 1;
        }
        self.whep_active_layer = Some(rid.to_owned());
        if !self.whep_available_layers.iter().any(|l| l == rid) {
            self.whep_available_layers.push(rid.to_owned());
        }
        self.obs.on_whep_layer_state(
            self.whep_available_layers.clone(),
            self.whep_active_layer.clone(),
            self.whep_target_layer.clone(),
            self.whep_layer_switches,
            switched,
        );
    }

    fn attach_rtp_header_extensions(&mut self, pkt: &mut RtpTrivialPacket, wall_now: SystemTime) {
        if self.negotiated.extmap.is_empty() {
            return;
        }
        let mut entries = Vec::with_capacity(3);
        if let Some(mid_id) = self.negotiated.extmap.mid {
            let mid = self
                .negotiated
                .video
                .as_ref()
                .filter(|v| {
                    v.ssrc == pkt.header.ssrc || v.rtx.is_some_and(|r| r.ssrc == pkt.header.ssrc)
                })
                .map(|v| v.mid.as_str())
                .or_else(|| {
                    self.negotiated
                        .audio
                        .as_ref()
                        .filter(|a| a.ssrc == pkt.header.ssrc)
                        .map(|a| a.mid.as_str())
                });
            if let Some(mid) = mid
                && !mid.is_empty()
            {
                entries.push(RtpHeaderExtensionEntry {
                    id: mid_id,
                    payload: Bytes::copy_from_slice(mid.as_bytes()),
                });
            }
        }
        if let Some(ast_id) = self.negotiated.extmap.abs_send_time {
            entries.push(RtpHeaderExtensionEntry {
                id: ast_id,
                payload: Bytes::copy_from_slice(&encode_abs_send_time(wall_now)),
            });
        }
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc {
            let seq = self.outbound_twcc_seq;
            self.outbound_twcc_seq = seq.wrapping_add(1);
            entries.push(RtpHeaderExtensionEntry {
                id: twcc_id,
                payload: Bytes::copy_from_slice(&encode_transport_wide_cc(seq)),
            });
        }
        if !entries.is_empty()
            && let Ok(ext) = RtpHeaderExtension::from_entries(&entries)
        {
            pkt.header.set_extension(ext);
        }
    }

    fn send_rtp_packet(
        &mut self,
        now: Instant,
        pkt: &RtpTrivialPacket,
        record_history: bool,
    ) -> WebRtcServerResult<()> {
        if self.selected_pair.is_none() {
            return Ok(());
        }
        if record_history {
            self.mux_engine.on_outgoing_rtp(pkt, now);
        }
        let raw = pkt.encode_to_bytes()?;
        let protected = if let Some(ref mut srtp) = self.srtp {
            srtp.outbound.protect_rtp(&raw)?
        } else {
            return Ok(());
        };
        self.obs.on_srtp_protect_rtp(protected.len());
        self.queue_peer_packet(now, Bytes::from(protected), true, None);
        Ok(())
    }

    fn send_rtcp_compound(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> WebRtcServerResult<()> {
        if self.selected_pair.is_none() {
            return Ok(());
        }
        let raw = compound.encode_to_bytes()?;
        let protected = if let Some(ref mut srtp) = self.srtp {
            srtp.outbound.protect_rtcp(&raw)?
        } else {
            return Ok(());
        };
        self.queue_peer_packet(now, Bytes::from(protected), false, None);
        Ok(())
    }

    fn build_simulcast_obs_samples(&self) -> Vec<SimulcastLayerSample> {
        if self.video_layers.iter().all(|l| l.layer_id.is_none()) {
            return Vec::new();
        }
        self.video_layers
            .iter()
            .map(|l| SimulcastLayerSample {
                rid: l.rid.clone(),
                paused: l.paused,
                local_rx_ssrc: l.local_rx_ssrc,
                remote_ssrc: l.primary_ssrc,
                remote_rtx_ssrc: l.rtx_ssrc,
                width: l.width,
                height: l.height,
            })
            .collect()
    }

    fn refresh_obs_tracks(&self, now: Instant) {
        let samples = self.build_simulcast_obs_samples();
        self.obs.sample_tracks(
            now,
            &self.mux_engine,
            &self.negotiated,
            self.remote_video_ssrc,
            self.remote_audio_ssrc,
            &samples,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        time::UNIX_EPOCH,
    };

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoFrameInfo, VideoFrameUnit},
    };
    use stun_formats::{
        attributes::{
            rfc8445::{IceControlling, Priority, UseCandidate},
            rfc8489::Username,
        },
        builder::MessageBuilder,
        header::{MessageClass, TransactionId},
        message::Message as StunMessage,
    };
    use wire_codec::WireDecode;

    use super::*;
    use crate::{
        cert::ServerCertificate,
        ice::{IceAgentConfig, IceRole},
        negotiate::{NegotiateParams, WhepMsidConfig, negotiate_sdp},
    };

    fn make_stun_binding_request(
        local_ufrag: &str,
        remote_ufrag: &str,
        local_pwd: &str,
    ) -> Vec<u8> {
        MessageBuilder::new()
            .binding()
            .request()
            .transaction_id(TransactionId::new_random())
            .attr(&Username(format!("{local_ufrag}:{remote_ufrag}")))
            .unwrap()
            .attr(&Priority(0x6e00_1eff))
            .unwrap()
            .attr(&IceControlling(42))
            .unwrap()
            .attr(&UseCandidate)
            .unwrap()
            .with_short_term_integrity(local_pwd)
            .with_fingerprint()
            .build()
            .unwrap()
            .encode()
            .unwrap()
            .to_vec()
    }

    #[test]
    fn sans_io_whip_to_whep_full_stun_dtls_srtp_vp8_and_simulcast_switch_in_memory() {
        let t0 = Instant::now();
        let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
        let srv_cert = ServerCertificate::generate().unwrap();
        let pub_cert = ServerCertificate::generate().unwrap();
        let play_cert = ServerCertificate::generate().unwrap();
        let pub_addr: SocketAddr = "127.0.0.1:41000".parse().unwrap();
        let play_addr: SocketAddr = "127.0.0.1:42000".parse().unwrap();

        let make_offer = |fp: &str, ufrag: &str| {
            format!(
                "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=ice-ufrag:{ufrag}\r\n\
a=ice-pwd:clientPassword123456789012\r\n\
a=fingerprint:sha-256 {fp}\r\n\
a=setup:actpass\r\n\
a=sendrecv\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 VP8/90000\r\n"
            )
        };

        let (hub, _layer) =
            observability::ObservabilityHub::new(observability::ObservabilityConfig::default());

        // 1. Build pure Sans-I/O WHIP publisher peer engine (zero sockets!)
        let mut whip_ice = IceAgent::new(t0, IceAgentConfig::default());
        let whip_offer = make_offer(&pub_cert.sha256_fingerprint, "pubUfrag");
        let whip_neg = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: &whip_offer,
            local_ufrag: whip_ice.local_ufrag(),
            local_pwd: whip_ice.local_pwd(),
            cert_fingerprint: &srv_cert.sha256_fingerprint,
            candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            udp_port: 8080,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();
        whip_ice.set_remote_credentials(whip_neg.remote_ufrag.clone(), whip_neg.remote_pwd.clone());
        let whip_ufrag = whip_ice.local_ufrag().to_owned();
        let whip_pwd = whip_ice.local_pwd().to_owned();
        let whip_obs = WebRtcSessionObs::register(
            &hub,
            "whip-sans-io".into(),
            "live/vp8".into(),
            IceMode::Lite,
            IceRole::Controlled,
            whip_ufrag.clone(),
            &whip_neg,
            &[],
            8080,
        );
        let mut whip_engine = WebRtcPeerEngine::new(
            "whip-sans-io".into(),
            anchor,
            whip_ice,
            srv_cert.dtls_cert.clone(),
            whip_neg,
            (Vec::new(), None),
            whip_obs,
        )
        .unwrap();
        whip_engine.start(t0).unwrap();

        // STUN Binding -> nominates `pub_addr`
        let stun_req = make_stun_binding_request(&whip_ufrag, "pubUfrag", &whip_pwd);
        whip_engine
            .handle_packet(t0, TransportId::UdpV4, pub_addr, &stun_req)
            .unwrap();
        let stun_tx = whip_engine.pop_transmit().expect("STUN Binding Response");
        assert_eq!(stun_tx.dst, pub_addr);
        let stun_msg = StunMessage::decode(&stun_tx.bytes).unwrap();
        assert_eq!(stun_msg.message_class(), MessageClass::SuccessResponse);
        assert!(matches!(
            whip_engine.pop_event(),
            Some(WebRtcPeerEvent::PeerAddrBound(a)) if a == pub_addr
        ));

        // DTLS 1.2 handshake in memory
        let mut pub_dtls = DtlsSession::new_client(pub_cert.dtls_cert, t0).unwrap();
        let mut c2s = pub_dtls.handle_timeout(t0).unwrap().outgoing_packets;
        let mut pub_keys = None;
        let mut now = t0;
        for _ in 0..16 {
            now += Duration::from_millis(2);
            for pkt in c2s.drain(..) {
                whip_engine
                    .handle_packet(now, TransportId::UdpV4, pub_addr, &pkt)
                    .unwrap();
            }
            while let Some(tx) = whip_engine.pop_transmit() {
                let res = pub_dtls.handle_packet(now, &tx.bytes).unwrap();
                if let Some(k) = res.srtp_keys {
                    pub_keys = Some(k);
                }
                c2s.extend(res.outgoing_packets);
            }
            if whip_engine.is_srtp_ready() && pub_keys.is_some() {
                break;
            }
        }
        assert!(whip_engine.is_srtp_ready());
        let (pkm, pprof) = pub_keys.unwrap();
        let mut pub_srtp = SrtpContextPair::from_dtls_keying_material(&pkm, pprof, false).unwrap();

        // Send SRTP-encrypted VP8 keyframe from simulated WHIP client
        let vp8_rtp = RtpTrivialPacket::new(
            RtpHeaderBuilder::new()
                .payload_type(96)
                .marker(true)
                .sequence_number(10)
                .timestamp(90_000)
                .ssrc(0xCAFE_0001)
                .build(),
            Bytes::from_static(&[
                0x10, 0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, 0x77,
            ]),
        )
        .encode_to_bytes()
        .unwrap();
        let encrypted_vp8 = pub_srtp.outbound.protect_rtp(&vp8_rtp).unwrap();
        whip_engine
            .handle_packet(
                now + Duration::from_millis(10),
                TransportId::UdpV4,
                pub_addr,
                &encrypted_vp8,
            )
            .unwrap();

        let mut ingested = Vec::new();
        while let Some(ev) = whip_engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(f) = ev {
                ingested.push(f);
            }
        }
        assert_eq!(ingested.len(), 2);
        assert!(matches!(ingested[0], MediaFrame::VideoConfig { .. }));
        assert!(matches!(ingested[1], MediaFrame::Video { .. }));

        // 2. Build pure Sans-I/O WHEP player peer engine and verify Simulcast layer switch + SRTP output!
        let mut whep_ice = IceAgent::new(now, IceAgentConfig::default());
        let whep_offer = make_offer(&play_cert.sha256_fingerprint, "playUfrag");
        let whep_neg = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhepPlay,
            offer_sdp: &whep_offer,
            local_ufrag: whep_ice.local_ufrag(),
            local_pwd: whep_ice.local_pwd(),
            cert_fingerprint: &srv_cert.sha256_fingerprint,
            candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            udp_port: 8080,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();
        whep_ice.set_remote_credentials(whep_neg.remote_ufrag.clone(), whep_neg.remote_pwd.clone());
        let whep_ufrag = whep_ice.local_ufrag().to_owned();
        let whep_pwd = whep_ice.local_pwd().to_owned();
        let whep_obs = WebRtcSessionObs::register(
            &hub,
            "whep-sans-io".into(),
            "live/vp8".into(),
            IceMode::Lite,
            IceRole::Controlled,
            whep_ufrag.clone(),
            &whep_neg,
            &[],
            8080,
        );
        let mut whep_engine = WebRtcPeerEngine::new(
            "whep-sans-io".into(),
            anchor,
            whep_ice,
            srv_cert.dtls_cert,
            whep_neg,
            (vec!["h".into(), "l".into()], Some("h".into())),
            whep_obs,
        )
        .unwrap();
        whep_engine.start(now).unwrap();

        let play_stun = make_stun_binding_request(&whep_ufrag, "playUfrag", &whep_pwd);
        whep_engine
            .handle_packet(now, TransportId::UdpV4, play_addr, &play_stun)
            .unwrap();
        let _ = whep_engine.pop_transmit();
        let _ = whep_engine.pop_event();

        let mut play_dtls = DtlsSession::new_client(play_cert.dtls_cert, now).unwrap();
        let mut p_c2s = play_dtls.handle_timeout(now).unwrap().outgoing_packets;
        let mut play_keys = None;
        for _ in 0..16 {
            now += Duration::from_millis(2);
            for pkt in p_c2s.drain(..) {
                whep_engine
                    .handle_packet(now, TransportId::UdpV4, play_addr, &pkt)
                    .unwrap();
            }
            while let Some(tx) = whep_engine.pop_transmit() {
                let res = play_dtls.handle_packet(now, &tx.bytes).unwrap();
                if let Some(k) = res.srtp_keys {
                    play_keys = Some(k);
                }
                p_c2s.extend(res.outgoing_packets);
            }
            if whep_engine.is_srtp_ready() && play_keys.is_some() {
                break;
            }
        }
        assert!(whep_engine.is_srtp_ready());
        assert!(matches!(
            whep_engine.pop_event(),
            Some(WebRtcPeerEvent::RequestKeyFrame)
        ));
        let (ekm, eprof) = play_keys.unwrap();
        let mut play_srtp = SrtpContextPair::from_dtls_keying_material(&ekm, eprof, false).unwrap();

        // Push frame from layer "h" at ts=100ms, then switch to layer "l" at ts=100ms (non-increasing):
        // engine must rewrite second frame's timestamp monotonically (> first)!
        let make_kf = |ts_ms: u64, rid: &str| {
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[
                        0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
                    ]),
                },
            }
            .with_video_layer(Some(rid.to_owned()))
        };

        whep_engine
            .push_egress_frame(now + Duration::from_millis(20), make_kf(100, "h"))
            .unwrap();
        let tx1 = whep_engine.pop_transmit().expect("SRTP packet 1");
        assert!(tx1.is_media);
        let dec1 = RtpTrivialPacket::decode_from_slice(
            &play_srtp.inbound.unprotect_rtp(&tx1.bytes).unwrap(),
        )
        .unwrap();

        whep_engine
            .push_egress_frame(now + Duration::from_millis(40), make_kf(100, "l"))
            .unwrap();
        let tx2 = whep_engine.pop_transmit().expect("SRTP packet 2");
        let dec2 = RtpTrivialPacket::decode_from_slice(
            &play_srtp.inbound.unprotect_rtp(&tx2.bytes).unwrap(),
        )
        .unwrap();

        assert_eq!(
            dec2.header.sequence_number,
            dec1.header.sequence_number.wrapping_add(1)
        );
        assert!(
            dec2.header.timestamp > dec1.header.timestamp,
            "Simulcast layer switch must preserve strictly increasing RTP timestamp"
        );
    }
}
