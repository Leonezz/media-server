//! Per-client WebRTC media session (WHIP publish or WHEP play) driven by Sans-I/O
//! `IceAgent` (`Lite` / `Full`), `DtlsSession`, `SrtpContextPair`, and `RtpMuxedEngine`.

use std::{
    collections::HashMap,
    future::pending,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use codec_common::video::VideoCodecCommon;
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
    loss_detector::SequencerGapWatchdog,
    mux::{InboundRtxResult, MuxedPacketOutput, RtpFeedbackEvent, RtpMuxedEngine, is_rtcp_packet},
    twcc::TwccReceiver,
};
use server_utils::contracts::webrtc::{
    IceMode, WebRtcPatchPayload, WebRtcPatchSessionResponse, WebRtcSelectLayerResponse,
    WebRtcSignalingError,
};
use socket2::{Domain, Protocol, Socket, Type};
use stream_center::{
    control::StreamControl,
    errors::StreamCenterError,
    events::{PublishResponse, StreamCenterEvent, SubscribeResponse},
    gop::MediaFrame,
    stream_source::StreamIdentifier,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::bytes::Bytes;
use utils::traits::buffer::GenericSequencer;
use uuid::Uuid;
use webrtc_formats::sdp_extension::{rfc8122::SetupRole, rfc8840::TrickleIceSdpFrag};
use wire_codec::WireEncode;

use crate::{
    demux::{DemuxKind, demux_packet},
    dtls::DtlsSession,
    errors::{WebRtcServerError, WebRtcServerResult},
    ice::{IceAgent, IceEvent, IcePoll, SelectedPair},
    negotiate::{NegotiatedSession, SessionRole, apply_whep_answer},
    obs::{SimulcastLayerSample, WebRtcSessionObs},
    srtp::SrtpContextPair,
    transport::{BoundUdpSockets, PeerTransport, TransportId},
};

const WEBRTC_MTU: usize = 1200;
const RTCP_REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Target maximum bitrate advertised via RTCP REMB to WHIP publishers (4 Mbps).
const DEFAULT_WHIP_REMB_BITRATE_BPS: u64 = 4_000_000;

/// Incoming UDP or ICE-TCP packet delivered from `WebRtcServer` to a specific `WebRtcSession`.
#[derive(Debug)]
pub struct IncomingPacket {
    pub transport_id: TransportId,
    pub src_addr: SocketAddr,
    pub tcp_tx: Option<mpsc::Sender<Bytes>>,
    pub data: Vec<u8>,
}

/// Control messages sent from `WebRtcServer` to a running `WebRtcSession`.
#[derive(Debug)]
pub enum SessionCommand {
    Packet(IncomingPacket),
    Patch {
        if_match: Option<String>,
        payload: WebRtcPatchPayload,
        responder: oneshot::Sender<Result<WebRtcPatchSessionResponse, WebRtcSignalingError>>,
    },
    SelectLayer {
        encoding_id: Option<String>,
        responder: oneshot::Sender<Result<WebRtcSelectLayerResponse, WebRtcSignalingError>>,
    },
    Close,
}

/// Notification sent by `WebRtcSession` back to `WebRtcServer` for routing table maintenance.
#[derive(Debug)]
pub enum SessionNotify {
    PeerAddrBound {
        session_id: String,
        peer_addr: SocketAddr,
    },
    UfragRotated {
        session_id: String,
        new_ufrag: String,
    },
    UfragRetired {
        session_id: String,
        old_ufrag: String,
    },
    Closed {
        session_id: String,
        session_tag: u32,
        ufrags: Vec<String>,
        peer_addr: Option<SocketAddr>,
    },
}

pub enum StreamHandle {
    Publish(PublishResponse),
    Subscribe(SubscribeResponse),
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
    /// `None` for single-layer WHIP streams; `Some(rid)` for Simulcast streams.
    layer_id: Option<String>,
    rid: String,
    paused: bool,
    local_rx_ssrc: u32,
    primary_ssrc: Option<u32>,
    rtx_ssrc: Option<u32>,
    pkt_sequencer: RtpTrivialSequencer,
    gap_watchdog: SequencerGapWatchdog,
    video_sequencer: Box<dyn RtpBufferedSequencer + Send + Sync>,
    /// `(rtp_timestamp_base, epoch_offset_ns)` anchored to `session_media_epoch`.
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

pub struct WebRtcSession {
    session_id: String,
    stream_id: StreamIdentifier,
    role: SessionRole,
    ice: IceAgent,
    cert_for_reinit: DtlsCertificate,
    dtls: DtlsSession,
    srtp: Option<SrtpContextPair>,
    negotiated: NegotiatedSession,
    udp_sockets: BoundUdpSockets,
    /// Dedicated per-session ephemeral UDP socket used only for `Client <-> TURN Server` legs
    /// in `IceMode::Full`, avoiding `437 Allocation Mismatch` across concurrent sessions.
    turn_udp_v4: Option<Arc<UdpSocket>>,
    tcp_senders: HashMap<u64, mpsc::Sender<Bytes>>,
    active_transport: Option<PeerTransport>,
    bound_udp_peer: Option<SocketAddr>,
    stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    notify_tx: mpsc::UnboundedSender<SessionNotify>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    stream_handle: StreamHandle,

    // RTP/RTCP state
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
    last_rtcp_report: Instant,
    obs: WebRtcSessionObs,
}

impl WebRtcSession {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        stream_id: StreamIdentifier,
        ice: IceAgent,
        cert: DtlsCertificate,
        negotiated: NegotiatedSession,
        udp_sockets: BoundUdpSockets,
        stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
        notify_tx: mpsc::UnboundedSender<SessionNotify>,
        cmd_rx: mpsc::Receiver<SessionCommand>,
        stream_handle: StreamHandle,
        obs: WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        let dtls = match negotiated.dtls_setup {
            SetupRole::Active => DtlsSession::new_client(cert.clone())?,
            _ => DtlsSession::new_server(cert.clone())?,
        };
        let role = negotiated.role;
        let turn_udp_v4 = if ice.has_turn_servers() {
            bind_ephemeral_turn_udp_v4().ok().map(Arc::new)
        } else {
            None
        };

        let mut mux_engine = RtpMuxedEngine::new();
        let mut video_packetizer = None;
        let mut audio_packetizer = None;
        let mut video_layers = Vec::new();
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
            }
        }

        if role == SessionRole::WhipPublish
            && let Some(ref a) = negotiated.audio
            && let StreamHandle::Publish(ref pub_resp) = stream_handle
        {
            use codec_common::audio::{AudioConfig, AudioFormat, OpusConfig, SampleFormat};
            let opus_cfg = a
                .fmtp
                .as_deref()
                .and_then(|s| s.parse::<RtpOpusFmtp>().ok())
                .map_or_else(OpusConfig::default, |f| f.to_opus_config());
            let _ = pub_resp.frame_sender.try_send(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: opus_cfg.sample_rate,
                    sample_format: SampleFormat::S16,
                    channels: opus_cfg.channels,
                },
                config: Box::new(AudioConfig::Opus(opus_cfg)),
            });
        }

        let (whep_available_layers, whep_initial_target) = match &stream_handle {
            StreamHandle::Subscribe(sub) => {
                (sub.available_layers.clone(), sub.selected_layer.clone())
            }
            StreamHandle::Publish(_) => (Vec::new(), None),
        };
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
            stream_id,
            role,
            ice,
            cert_for_reinit: cert,
            dtls,
            srtp: None,
            negotiated,
            udp_sockets,
            turn_udp_v4,
            tcp_senders: HashMap::new(),
            active_transport: None,
            bound_udp_peer: None,
            stream_center_tx,
            notify_tx,
            cmd_rx,
            stream_handle,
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
            last_rtcp_report: Instant::now(),
            obs,
        })
    }

    pub async fn run(mut self) {
        self.obs.on_session_start();

        if !self.closed {
            let now = Instant::now();
            let gather_poll = self.ice.start_gathering(now);
            let _ = self.process_ice_poll(now, gather_poll).await;

            if !self.negotiated.remote_candidates.is_empty() {
                let initial_cands = self.negotiated.remote_candidates.clone();
                let cand_poll = self.ice.add_remote_candidates(now, &initial_cands);
                let _ = self.process_ice_poll(now, cand_poll).await;
            }
        }

        let mut tick = time::interval(Duration::from_millis(100));
        let mut turn_buf = if self.turn_udp_v4.is_some() {
            vec![0u8; 65536]
        } else {
            Vec::new()
        };

        while !self.closed {
            let next_ice_deadline = self.ice.next_timeout();
            let turn_sock = self.turn_udp_v4.clone();

            tokio::select! {
                biased;

                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(SessionCommand::Packet(pkt)) => {
                            if let Err(err) = self.handle_inbound_packet(pkt).await {
                                tracing::warn!(session_id = %self.session_id, "packet handling error: {}", err);
                            }
                        }
                        Some(SessionCommand::Patch { if_match, payload, responder }) => {
                            let res = self.handle_patch(if_match, payload).await;
                            let _ = responder.send(res);
                        }
                        Some(SessionCommand::SelectLayer { encoding_id, responder }) => {
                            let res = self.handle_select_layer(encoding_id).await;
                            let _ = responder.send(res);
                        }
                        Some(SessionCommand::Close) => {
                            self.obs.close_reason = "client_delete";
                            break;
                        }
                        None => {
                            self.obs.close_reason = "server_shutdown";
                            break;
                        }
                    }
                }
                turn_recv = recv_optional_udp(turn_sock.as_deref(), &mut turn_buf) => {
                    if let Ok((n, src_addr)) = turn_recv {
                        let pkt = IncomingPacket {
                            transport_id: TransportId::UdpV4,
                            src_addr,
                            tcp_tx: None,
                            data: turn_buf[..n].to_vec(),
                        };
                        if let Err(err) = self.handle_inbound_packet(pkt).await {
                            tracing::debug!(session_id = %self.session_id, "turn packet error: {}", err);
                        }
                    }
                }
                _ = sleep_until_optional(next_ice_deadline) => {
                    let now = Instant::now();
                    let poll = self.ice.handle_timeout(now);
                    if let Err(err) = self.process_ice_poll(now, poll).await {
                        tracing::debug!(session_id = %self.session_id, "ice timeout error: {}", err);
                    }
                }
                _ = tick.tick() => {
                    if let Err(err) = self.on_tick().await {
                        tracing::debug!(session_id = %self.session_id, "tick error: {}", err);
                    }
                }
                stream_ev = recv_stream_event(&mut self.stream_handle) => {
                    match stream_ev {
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestKeyFrame)) => {
                            if let Err(err) = self.send_pli_to_publisher(None).await {
                                tracing::debug!(session_id = %self.session_id, "send PLI failed: {}", err);
                            }
                        }
                        StreamLoopEvent::PublishControl(Some(StreamControl::RequestLayerKeyFrame { layer_id })) => {
                            if let Err(err) = self.send_pli_to_publisher(Some(&layer_id)).await {
                                tracing::debug!(session_id = %self.session_id, "send layer PLI failed: {}", err);
                            }
                        }
                        StreamLoopEvent::PublishControl(_) => {}
                        StreamLoopEvent::SubscribeFrame(Some(media_frame)) => {
                            self.handle_whep_egress_batch(media_frame).await;
                        }
                        StreamLoopEvent::SubscribeFrame(None) => {
                            tracing::info!(session_id = %self.session_id, "stream source closed, ending WHEP session");
                            self.obs.close_reason = "stream_closed";
                            break;
                        }
                    }
                }
            }
        }

        self.cleanup().await;
    }

    async fn handle_inbound_packet(&mut self, pkt: IncomingPacket) -> WebRtcServerResult<()> {
        if let (TransportId::Tcp(conn_id), Some(tx)) = (pkt.transport_id, pkt.tcp_tx) {
            self.tcp_senders.insert(conn_id, tx);
        }

        // Packets arriving from a configured TURN server in Full-ICE mode may be STUN/TURN
        // responses, DATA indications, or raw ChannelData (`0x40..=0x7F`); feed through IceAgent first.
        if self.ice.is_turn_server(pkt.src_addr) {
            let now = Instant::now();
            let out = self
                .ice
                .handle_packet(now, pkt.transport_id, pkt.src_addr, &pkt.data);
            self.obs.on_stun_rx(now, &self.ice);
            self.process_ice_poll(now, out.poll).await?;
            for (_relay_idx, peer_addr, inner) in out.unwrapped_turn_packets {
                self.dispatch_non_stun_payload(&inner, Some(peer_addr))
                    .await?;
            }
            return Ok(());
        }

        match demux_packet(&pkt.data) {
            DemuxKind::Stun => {
                let now = Instant::now();
                let out = self
                    .ice
                    .handle_packet(now, pkt.transport_id, pkt.src_addr, &pkt.data);
                self.obs.on_stun_rx(now, &self.ice);
                self.process_ice_poll(now, out.poll).await?;
                for (_relay_idx, peer_addr, inner) in out.unwrapped_turn_packets {
                    self.dispatch_non_stun_payload(&inner, Some(peer_addr))
                        .await?;
                }
            }
            DemuxKind::Dtls | DemuxKind::RtpOrRtcp => {
                self.dispatch_non_stun_payload(&pkt.data, Some(pkt.src_addr))
                    .await?;
            }
            DemuxKind::Unknown => {}
        }
        Ok(())
    }

    async fn dispatch_non_stun_payload(
        &mut self,
        data: &[u8],
        fallback_peer_addr: Option<SocketAddr>,
    ) -> WebRtcServerResult<()> {
        match demux_packet(data) {
            DemuxKind::Dtls => {
                self.obs.on_dtls_packet_rx();
                let poll = self.dtls.handle_packet(data)?;
                self.process_dtls_poll(poll, fallback_peer_addr).await?;
            }
            DemuxKind::RtpOrRtcp => {
                if self.srtp.is_none() {
                    return Ok(());
                }
                self.handle_srtp_or_srtcp(data).await?;
            }
            DemuxKind::Stun | DemuxKind::Unknown => {}
        }
        Ok(())
    }

    async fn process_ice_poll(&mut self, now: Instant, poll: IcePoll) -> WebRtcServerResult<()> {
        if !poll.transmits.is_empty() {
            self.obs.on_stun_tx(poll.transmits.len());
            for tx in &poll.transmits {
                self.send_ice_transmit(tx.transport_id, tx.dst, &tx.bytes)
                    .await;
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
                    self.install_selected_pair(&current);
                }
                IceEvent::PreviousUfragRetired(old_ufrag) => {
                    let _ = self.notify_tx.send(SessionNotify::UfragRetired {
                        session_id: self.session_id.clone(),
                        old_ufrag,
                    });
                }
                IceEvent::EstablishTimedOut => {
                    tracing::info!(session_id = %self.session_id, "ICE connectivity establishment timed out");
                    self.obs.close_reason = "ice_connect_timeout";
                    self.closed = true;
                }
                IceEvent::ConsentExpired => {
                    tracing::info!(session_id = %self.session_id, "ICE RFC 7675 consent freshness expired");
                    self.obs.close_reason = "ice_consent_expired";
                    self.closed = true;
                }
                _ => {}
            }
        }

        // When server acts as DTLS client (`a=setup:active`), initiate ClientHello immediately
        // once the first candidate pair becomes selected.
        if newly_bound_first_time && !self.dtls.is_server() && !self.dtls.is_connected() {
            let dtls_poll = self.dtls.handle_timeout(Instant::now())?;
            self.process_dtls_poll(dtls_poll, self.ice.peer_addr())
                .await?;
        }

        Ok(())
    }

    fn install_selected_pair(&mut self, sel: &SelectedPair) {
        let transport = match sel.transport_id {
            TransportId::UdpV4 | TransportId::UdpV6 => self
                .udp_sockets
                .socket_for(sel.peer_addr)
                .cloned()
                .map(|socket| PeerTransport::Udp {
                    id: sel.transport_id,
                    socket,
                    peer_addr: sel.peer_addr,
                }),
            TransportId::Tcp(conn_id) => {
                self.tcp_senders
                    .get(&conn_id)
                    .cloned()
                    .map(|tx| PeerTransport::Tcp {
                        id: sel.transport_id,
                        peer_addr: sel.peer_addr,
                        tx,
                    })
            }
            TransportId::TurnRelay(relay_index) => self
                .ice
                .turn_relay_endpoint(relay_index)
                .and_then(|(_base_tid, turn_server_addr)| {
                    let sock = self
                        .turn_socket_for(turn_server_addr)
                        .or_else(|| self.udp_sockets.socket_for(turn_server_addr))
                        .cloned()?;
                    Some(PeerTransport::TurnRelay {
                        relay_index,
                        socket: sock,
                        turn_server_addr,
                        peer_addr: sel.peer_addr,
                    })
                }),
        };

        if let Some(tp) = transport {
            if matches!(tp, PeerTransport::Udp { .. }) && self.bound_udp_peer != Some(sel.peer_addr)
            {
                self.bound_udp_peer = Some(sel.peer_addr);
                let _ = self.notify_tx.send(SessionNotify::PeerAddrBound {
                    session_id: self.session_id.clone(),
                    peer_addr: sel.peer_addr,
                });
            }
            self.active_transport = Some(tp);
        }
    }

    fn turn_socket_for(&self, dst: SocketAddr) -> Option<&Arc<UdpSocket>> {
        if dst.is_ipv4() && self.ice.is_turn_server(dst) {
            self.turn_udp_v4.as_ref()
        } else {
            None
        }
    }

    async fn send_ice_transmit(&self, transport_id: TransportId, dst: SocketAddr, bytes: &[u8]) {
        match transport_id {
            TransportId::UdpV4 | TransportId::UdpV6 => {
                if let Some(sock) = self
                    .turn_socket_for(dst)
                    .or_else(|| self.udp_sockets.socket_for(dst))
                {
                    let _ = sock.send_to(bytes, dst).await;
                }
            }
            TransportId::Tcp(conn_id) => {
                if let Some(tx) = self.tcp_senders.get(&conn_id) {
                    let _ = tx.send(Bytes::copy_from_slice(bytes)).await;
                }
            }
            TransportId::TurnRelay(_) => {
                if let Some(sock) = self
                    .turn_socket_for(dst)
                    .or_else(|| self.udp_sockets.socket_for(dst))
                {
                    let _ = sock.send_to(bytes, dst).await;
                }
            }
        }
    }

    async fn send_control_bytes(&mut self, payload: &[u8], fallback_peer_addr: Option<SocketAddr>) {
        if let Some(tp) = self.active_transport.clone() {
            match tp {
                PeerTransport::TurnRelay {
                    relay_index,
                    socket,
                    turn_server_addr,
                    peer_addr,
                } => {
                    if let Some((_tid, _srv, pkts)) =
                        self.ice
                            .wrap_turn_payload(Instant::now(), relay_index, peer_addr, payload)
                    {
                        for pkt in pkts {
                            let _ = socket.send_to(&pkt, turn_server_addr).await;
                        }
                    }
                }
                other => {
                    other.send_control_raw(payload).await;
                }
            }
        } else if let Some(addr) = fallback_peer_addr
            && let Some(sock) = self.udp_sockets.socket_for(addr)
        {
            let _ = sock.send_to(payload, addr).await;
        }
    }

    async fn send_media_bytes(&mut self, payload: &[u8]) {
        let Some(tp) = self.active_transport.clone() else {
            return;
        };
        match tp {
            PeerTransport::TurnRelay {
                relay_index,
                socket,
                turn_server_addr,
                peer_addr,
            } => {
                if let Some((_tid, _srv, pkts)) =
                    self.ice
                        .wrap_turn_payload(Instant::now(), relay_index, peer_addr, payload)
                {
                    for pkt in pkts {
                        let _ = socket.send_to(&pkt, turn_server_addr).await;
                    }
                }
            }
            other => {
                if !other.send_media_raw(payload).await {
                    self.obs.on_tcp_tx_dropped();
                }
            }
        }
    }

    async fn handle_patch(
        &mut self,
        if_match: Option<String>,
        payload: WebRtcPatchPayload,
    ) -> Result<WebRtcPatchSessionResponse, WebRtcSignalingError> {
        let now = Instant::now();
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
                    // RFC 9725 §4.2.2: ICE Restart MUST carry an explicit matching ETag in `If-Match`.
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

                    let _ = self.notify_tx.send(SessionNotify::UfragRotated {
                        session_id: self.session_id.clone(),
                        new_ufrag: new_creds.ufrag.clone(),
                    });
                    self.obs.on_ice_restarted(
                        &old_local_ufrag,
                        &new_creds.ufrag,
                        &self.negotiated.remote_ufrag,
                    );
                    self.obs
                        .on_signaling_updated(&new_creds.ufrag, &self.negotiated);
                    let _ = self.process_ice_poll(now, poll).await;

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
                    // Trickle ICE candidate update (`204 No Content`)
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
                        let _ = self.process_ice_poll(now, poll).await;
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
                    self.dtls = DtlsSession::new_client(self.cert_for_reinit.clone())
                        .map_err(|e| WebRtcSignalingError::Internal(e.to_string()))?;
                }
                self.obs
                    .on_signaling_updated(self.ice.local_ufrag(), &self.negotiated);

                if !self.negotiated.remote_candidates.is_empty() {
                    let cands = self.negotiated.remote_candidates.clone();
                    let poll = self.ice.add_remote_candidates(now, &cands);
                    let _ = self.process_ice_poll(now, poll).await;
                }
                if !self.dtls.is_server()
                    && !self.dtls.is_connected()
                    && self.active_transport.is_some()
                    && let Ok(dtls_poll) = self.dtls.handle_timeout(now)
                {
                    let _ = self
                        .process_dtls_poll(dtls_poll, self.ice.peer_addr())
                        .await;
                }

                Ok(WebRtcPatchSessionResponse::NoContent)
            }
        }
    }

    async fn process_dtls_poll(
        &mut self,
        poll: crate::dtls::DtlsPollResult,
        fallback_peer_addr: Option<SocketAddr>,
    ) -> WebRtcServerResult<()> {
        if let Some(ref peer_fp) = poll.peer_fingerprint {
            self.verify_peer_fingerprint(peer_fp)?;
        }
        for out in poll.outgoing_packets {
            self.send_control_bytes(&out, fallback_peer_addr).await;
        }
        if poll.closed {
            tracing::info!(
                session_id = %self.session_id,
                "DTLS close_notify received, terminating session"
            );
            self.obs.on_dtls_closed();
            self.obs.close_reason = "dtls_close_notify";
            self.closed = true;
            return Ok(());
        }
        if let Some((km, profile)) = poll.srtp_keys {
            if !self.dtls_fingerprint_verified {
                tracing::error!(
                    session_id = %self.session_id,
                    "DTLS-SRTP keying material exported without verified peer certificate fingerprint, aborting session"
                );
                self.obs.close_reason = "dtls_fingerprint_mismatch";
                self.closed = true;
                return Err(WebRtcServerError::Dtls(
                    "peer certificate fingerprint not verified".into(),
                ));
            }
            self.obs.on_dtls_connected(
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
            if self.role == SessionRole::WhepPlay && !self.srtp_ready_notified {
                self.srtp_ready_notified = true;
                if let StreamHandle::Subscribe(ref sub) = self.stream_handle {
                    let _ = sub.control_sender.try_send(StreamControl::RequestKeyFrame);
                }
            }
        }
        Ok(())
    }

    /// Verify DTLS peer certificate SHA-256 fingerprint against SDP `a=fingerprint` (RFC 8122 §5).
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
                tracing::error!(
                    session_id = %self.session_id,
                    expected = %expected,
                    actual = %actual_fp,
                    "DTLS peer certificate fingerprint mismatch, aborting session"
                );
                self.obs.close_reason = "dtls_fingerprint_mismatch";
                self.closed = true;
                Err(WebRtcServerError::Dtls(format!(
                    "DTLS peer fingerprint mismatch: expected {}, got {}",
                    expected, actual_fp
                )))
            }
            None => {
                tracing::error!(
                    session_id = %self.session_id,
                    actual = %actual_fp,
                    "SDP offer missing a=fingerprint, cannot verify DTLS peer certificate"
                );
                self.obs.close_reason = "dtls_fingerprint_missing";
                self.closed = true;
                Err(WebRtcServerError::Dtls(
                    "missing expected remote fingerprint in SDP offer".into(),
                ))
            }
        }
    }

    async fn on_tick(&mut self) -> WebRtcServerResult<()> {
        let now = Instant::now();
        if !self.dtls.is_connected() && self.active_transport.is_some() {
            let poll = self.dtls.handle_timeout(now)?;
            self.process_dtls_poll(poll, self.ice.peer_addr()).await?;
        }

        if self.role == SessionRole::WhipPublish {
            self.maybe_send_all_video_nacks(now).await?;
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

        if self.role == SessionRole::WhipPublish
            && self.srtp.is_some()
            && self.negotiated.transport_cc
            && let Some(media_ssrc) = self
                .video_layers
                .iter()
                .find_map(|l| l.primary_ssrc)
                .or(self.remote_video_ssrc)
                .or(self.remote_audio_ssrc)
        {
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
                self.send_rtcp_compound(&compound).await?;
            }
        }

        if self.srtp.is_some() && self.last_rtcp_report.elapsed() >= RTCP_REPORT_INTERVAL {
            self.last_rtcp_report = Instant::now();
            self.send_periodic_rtcp_reports().await?;
        }

        self.refresh_obs_tracks();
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

    fn refresh_obs_tracks(&self) {
        let samples = self.build_simulcast_obs_samples();
        self.obs.sample_tracks(
            &self.mux_engine,
            &self.negotiated,
            self.remote_video_ssrc,
            self.remote_audio_ssrc,
            &samples,
        );
    }

    async fn maybe_send_all_video_nacks(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if self.role != SessionRole::WhipPublish || self.srtp.is_none() {
            return Ok(());
        }
        let layer_cnt = self.video_layers.len();
        for idx in 0..layer_cnt {
            self.maybe_send_layer_nack(now, idx).await?;
        }
        Ok(())
    }

    async fn maybe_send_layer_nack(
        &mut self,
        now: Instant,
        layer_idx: usize,
    ) -> WebRtcServerResult<()> {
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
            self.send_rtcp_compound(&compound).await?;
        }
        Ok(())
    }

    async fn send_periodic_rtcp_reports(&mut self) -> WebRtcServerResult<()> {
        let now = Instant::now();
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
                        self.send_rtcp_compound(&compound).await?;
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
                            self.send_rtcp_compound(&compound).await?;
                        }
                    }
                }
                if let Some(ref local_a) = self.negotiated.audio
                    && let Some(compound) =
                        self.mux_engine
                            .build_rtcp_report(local_a.ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(&compound).await?;
                }
            }
            SessionRole::WhepPlay => {
                if let Some((v_ssrc, v_rtx)) =
                    self.negotiated.video.as_ref().map(|v| (v.ssrc, v.rtx))
                {
                    if let Some(compound) =
                        self.mux_engine.build_rtcp_report(v_ssrc, now, Vec::new())?
                    {
                        self.send_rtcp_compound(&compound).await?;
                    }
                    if let Some(rtx) = v_rtx
                        && self.mux_engine.has_sent_rtp(rtx.ssrc)
                        && let Some(rtx_compound) =
                            self.mux_engine
                                .build_rtcp_report(rtx.ssrc, now, Vec::new())?
                    {
                        self.send_rtcp_compound(&rtx_compound).await?;
                    }
                }
                if let Some(ref local_a) = self.negotiated.audio
                    && let Some(compound) =
                        self.mux_engine
                            .build_rtcp_report(local_a.ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(&compound).await?;
                }
            }
        }
        Ok(())
    }

    async fn handle_srtp_or_srtcp(&mut self, raw: &[u8]) -> WebRtcServerResult<()> {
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

        let out = self
            .mux_engine
            .on_incoming_packet(&plaintext, Instant::now())?;

        match out {
            MuxedPacketOutput::Rtp(rtp_pkt) => {
                if self.role == SessionRole::WhipPublish {
                    self.handle_incoming_whip_rtp(rtp_pkt).await;
                    self.refresh_obs_tracks();
                }
            }
            MuxedPacketOutput::Rtcp {
                feedback_events, ..
            } => {
                for ev in feedback_events {
                    self.handle_rtcp_feedback(ev).await?;
                }
                self.refresh_obs_tracks();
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

    async fn handle_incoming_whip_rtp(&mut self, pkt: RtpTrivialPacket) {
        let now_inst = Instant::now();
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc
            && let Some(payload) = pkt.header.get_extension_payload(twcc_id)
            && let Some(twcc_seq) = decode_transport_wide_cc(&payload)
        {
            self.obs.on_twcc_pkt_rx();
            self.twcc_receiver.on_packet(twcc_seq, now_inst);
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

        // 1. Check RFC 4588 video RTX stream BEFORE `mid` primary video demux so RTX packets
        // (and BWE pure-padding probes on `rtx_ssrc`) never pollute primary SSRCs or H.264 NAL assembly.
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
                    now_inst,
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
                        self.ensure_layer_ts_anchor(
                            now_inst,
                            layer_idx,
                            recovered_pkt.header.timestamp,
                        );
                        self.push_layer_rtp_packet(now_inst, layer_idx, recovered_pkt);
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
                .record_remote_rtp_for_receiver(local_rx_ssrc, &pkt, now_inst);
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
                    let _ = self.mux_engine.on_incoming_packet(&b, now_inst);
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
                    let _ = self.send_rtcp_compound(&compound).await;
                }
            }
            self.ensure_layer_ts_anchor(now_inst, layer_idx, ts);
            if self.mux_engine.has_pending_loss(ssrc) {
                let _ = self.maybe_send_layer_nack(now_inst, layer_idx).await;
            }
            self.push_layer_rtp_packet(now_inst, layer_idx, pkt);
        } else if is_audio
            && let Some(local_a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc)
        {
            if self.remote_audio_ssrc != Some(ssrc) {
                self.remote_audio_ssrc = Some(ssrc);
            }
            self.mux_engine
                .record_remote_rtp_for_receiver(local_a_ssrc, &pkt, now_inst);
            let epoch = *self.session_media_epoch.get_or_insert(now_inst);
            let (base, anchor_offset_ns) = *self.audio_ts_anchor.get_or_insert_with(|| {
                (
                    ts,
                    now_inst.saturating_duration_since(epoch).as_nanos() as u64,
                )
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
                    if let StreamHandle::Publish(ref pub_resp) = self.stream_handle {
                        let _ = pub_resp.frame_sender.try_send(frame);
                    }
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
                        if let StreamHandle::Publish(ref pub_resp) = self.stream_handle {
                            let _ = pub_resp
                                .frame_sender
                                .try_send(config_frame.with_video_layer(layer_tag.clone()));
                        }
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
                if let StreamHandle::Publish(ref pub_resp) = self.stream_handle {
                    let _ = pub_resp.frame_sender.try_send(frame);
                }
            }
        }
    }

    async fn handle_rtcp_feedback(&mut self, ev: RtpFeedbackEvent) -> WebRtcServerResult<()> {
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
                let now_sys = SystemTime::now();
                let now_inst = Instant::now();
                for mut pkt in retransmit_packets {
                    self.attach_rtp_header_extensions(&mut pkt, now_sys);
                    if is_rtx {
                        self.mux_engine.on_outgoing_rtx(media_ssrc, &pkt, now_inst);
                        self.obs.on_rtx_tx(1);
                    }
                    self.send_rtp_packet(&pkt, false).await?;
                }
            }
            RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                self.obs.on_pli_rx(media_ssrc);
                if let StreamHandle::Subscribe(ref sub) = self.stream_handle {
                    let _ = sub.control_sender.try_send(StreamControl::RequestKeyFrame);
                }
            }
            RtpFeedbackEvent::Fir { media_ssrc, .. } => {
                self.obs.on_fir_rx(media_ssrc);
                if let StreamHandle::Subscribe(ref sub) = self.stream_handle {
                    let _ = sub.control_sender.try_send(StreamControl::RequestKeyFrame);
                }
            }
        }
        Ok(())
    }

    async fn send_pli_to_publisher(
        &mut self,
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
            self.send_rtcp_compound(&compound).await?;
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

    async fn handle_select_layer(
        &mut self,
        encoding_id: Option<String>,
    ) -> Result<WebRtcSelectLayerResponse, WebRtcSignalingError> {
        let StreamHandle::Subscribe(ref sub) = self.stream_handle else {
            return Err(WebRtcSignalingError::BadRequest(
                "layer selection is only supported on WHEP playback sessions".into(),
            ));
        };
        let subscribe_id = sub.subscribe_id;
        let (tx, rx) = oneshot::channel();
        self.stream_center_tx
            .send(StreamCenterEvent::SelectLayer {
                stream_id: self.stream_id.clone(),
                subscribe_id,
                target_layer: encoding_id,
                result_sender: tx,
            })
            .map_err(|_| WebRtcSignalingError::Internal("stream center channel closed".into()))?;
        let res = rx
            .await
            .map_err(|_| WebRtcSignalingError::Internal("stream center dropped response".into()))?
            .map_err(|err| match err {
                StreamCenterError::InvalidLayer(l) => {
                    WebRtcSignalingError::BadRequest(format!("invalid simulcast encodingId: {l}"))
                }
                StreamCenterError::StreamNotFound(id) => {
                    WebRtcSignalingError::NotFound(format!("stream not found: {id}"))
                }
                StreamCenterError::SubscriberNotFound(id) => {
                    WebRtcSignalingError::NotFound(format!("subscriber not found: {id}"))
                }
                other => WebRtcSignalingError::Internal(other.to_string()),
            })?;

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
        Ok(WebRtcSelectLayerResponse {
            active_layer: self.whep_active_layer.clone(),
            target_layer: self.whep_target_layer.clone(),
            available_layers: self.whep_available_layers.clone(),
            switch_count: self.whep_layer_switches,
        })
    }

    async fn handle_whep_egress_batch(&mut self, first_frame: MediaFrame) {
        const MAX_NORMAL_BATCH: usize = 16;
        const LAG_FAST_FORWARD_THRESHOLD: usize = 180;

        let mut frames = Vec::with_capacity(MAX_NORMAL_BATCH);
        frames.push(first_frame);

        let backlog = match &mut self.stream_handle {
            StreamHandle::Subscribe(sub) => {
                let pending = sub.media_receiver.len();
                let drain_limit = if pending > LAG_FAST_FORWARD_THRESHOLD {
                    pending.min(2048)
                } else {
                    pending.min(MAX_NORMAL_BATCH - 1)
                };
                for _ in 0..drain_limit {
                    match sub.media_receiver.try_recv() {
                        Ok(f) => frames.push(f),
                        Err(_) => break,
                    }
                }
                if pending > LAG_FAST_FORWARD_THRESHOLD {
                    if let Some(last_kf_idx) =
                        frames.iter().rposition(MediaFrame::is_video_key_frame)
                    {
                        let mut compacted = Vec::with_capacity(frames.len() - last_kf_idx + 4);
                        for (idx, f) in frames.into_iter().enumerate() {
                            if idx >= last_kf_idx || f.is_sequence_header() || f.is_metadata() {
                                compacted.push(f);
                            }
                        }
                        frames = compacted;
                    } else if pending > LAG_FAST_FORWARD_THRESHOLD * 2 {
                        let _ = sub.control_sender.try_send(StreamControl::RequestKeyFrame);
                    }
                }
                pending
            }
            StreamHandle::Publish(_) => 0,
        };
        let _ = backlog;

        for media_frame in frames {
            if let Some(rid) = media_frame.video_layer() {
                self.update_whep_active_layer(rid);
            }
            if matches!(media_frame, MediaFrame::VideoConfig { .. }) {
                if let Some(item) = rtp_adapter::media_frame_to_rtp_packetizer_item(media_frame)
                    && let Some(ref mut pkt) = self.video_packetizer
                {
                    let _ = pkt.packetize(item);
                }
            } else if self.srtp.is_some()
                && let Err(err) = self.send_media_frame(media_frame).await
            {
                tracing::debug!(session_id = %self.session_id, "send_media_frame error: {}", err);
            }
        }
    }

    async fn send_media_frame(&mut self, frame: MediaFrame) -> WebRtcServerResult<()> {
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

        let now = SystemTime::now();
        for mut rtp in packets {
            self.attach_rtp_header_extensions(&mut rtp, now);
            self.send_rtp_packet(&rtp, true).await?;
        }

        self.obs.on_egress_frame_sent(
            ingested_at,
            is_video,
            is_keyframe,
            &self.mux_engine,
            &self.negotiated,
        );
        Ok(())
    }

    fn attach_rtp_header_extensions(&mut self, pkt: &mut RtpTrivialPacket, now: SystemTime) {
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
                payload: Bytes::copy_from_slice(&encode_abs_send_time(now)),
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

    async fn send_rtp_packet(
        &mut self,
        pkt: &RtpTrivialPacket,
        record_history: bool,
    ) -> WebRtcServerResult<()> {
        if self.active_transport.is_none() {
            return Ok(());
        }
        if record_history {
            self.mux_engine.on_outgoing_rtp(pkt, Instant::now());
        }
        let raw = pkt.encode_to_bytes()?;
        let protected = if let Some(ref mut srtp) = self.srtp {
            srtp.outbound.protect_rtp(&raw)?
        } else {
            return Ok(());
        };
        self.obs.on_srtp_protect_rtp(protected.len());
        self.send_media_bytes(&protected).await;
        Ok(())
    }

    async fn send_rtcp_compound(
        &mut self,
        compound: &RtcpCompoundPacket,
    ) -> WebRtcServerResult<()> {
        if self.active_transport.is_none() {
            return Ok(());
        }
        let raw = compound.encode_to_bytes()?;
        let protected = if let Some(ref mut srtp) = self.srtp {
            srtp.outbound.protect_rtcp(&raw)?
        } else {
            return Ok(());
        };
        self.send_control_bytes(&protected, None).await;
        Ok(())
    }

    async fn cleanup(&mut self) {
        let samples = self.build_simulcast_obs_samples();
        self.obs.close(
            &self.mux_engine,
            &self.negotiated,
            self.remote_video_ssrc,
            self.remote_audio_ssrc,
            &samples,
        );

        match &self.stream_handle {
            StreamHandle::Publish(_) => {
                let (tx, _rx) = oneshot::channel();
                let _ = self.stream_center_tx.send(StreamCenterEvent::Unpublish {
                    stream_id: self.stream_id.clone(),
                    result_sender: tx,
                });
            }
            StreamHandle::Subscribe(sub) => {
                let uuid: Uuid = sub.subscribe_id;
                let (tx, _rx) = oneshot::channel();
                let _ = self.stream_center_tx.send(StreamCenterEvent::Unsubscribe {
                    stream_id: self.stream_id.clone(),
                    uuid,
                    result_sender: tx,
                });
            }
        }
        let _ = self.notify_tx.send(SessionNotify::Closed {
            session_id: self.session_id.clone(),
            session_tag: self.ice.session_tag(),
            ufrags: self.ice.active_local_ufrags(),
            peer_addr: self.bound_udp_peer,
        });
    }
}

fn bind_ephemeral_turn_udp_v4() -> std::io::Result<UdpSocket> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
    sock.set_nonblocking(true)?;
    sock.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).into())?;
    UdpSocket::from_std(sock.into())
}

async fn recv_optional_udp(
    sock: Option<&UdpSocket>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    match sock {
        Some(s) => s.recv_from(buf).await,
        None => pending().await,
    }
}

enum StreamLoopEvent {
    PublishControl(Option<StreamControl>),
    SubscribeFrame(Option<MediaFrame>),
}

async fn recv_stream_event(handle: &mut StreamHandle) -> StreamLoopEvent {
    match handle {
        StreamHandle::Publish(pub_resp) => {
            StreamLoopEvent::PublishControl(pub_resp.control_receiver.recv().await)
        }
        StreamHandle::Subscribe(sub_resp) => {
            StreamLoopEvent::SubscribeFrame(sub_resp.media_receiver.recv().await)
        }
    }
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    match deadline {
        Some(d) => time::sleep_until(time::Instant::from_std(d)).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cert::ServerCertificate,
        dtls::DtlsPollResult,
        ice::{IceAgentConfig, IceRole},
    };

    fn build_test_session(
        server_cert: &ServerCertificate,
        remote_fingerprint: Option<String>,
        dtls_setup: SetupRole,
    ) -> (
        WebRtcSession,
        SocketAddr,
        mpsc::Sender<SessionCommand>,
        mpsc::UnboundedReceiver<SessionNotify>,
    ) {
        let peer_addr: SocketAddr = "127.0.0.1:54321".parse().unwrap();
        let mut ice = IceAgent::new(Instant::now(), IceAgentConfig::default());
        ice.set_remote_credentials("remoteUfrag".into(), "remotePassword1234567890".into());

        let negotiated = NegotiatedSession {
            role: SessionRole::WhipPublish,
            remote_ufrag: "remoteUfrag".into(),
            remote_pwd: "remotePassword1234567890".into(),
            remote_fingerprint,
            remote_candidates: Vec::new(),
            dtls_setup,
            extmap: Default::default(),
            transport_cc: false,
            msid_semantic: webrtc_formats::sdp_extension::rfc8830::MsidSemantic::wms_empty(),
            video: None,
            audio: None,
            answer_sdp: String::new(),
        };

        let (sc_tx, _sc_rx) = mpsc::unbounded_channel();
        let (notify_tx, notify_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (frame_tx, _frame_rx) = mpsc::channel(8);
        let (_ctrl_tx, ctrl_rx) = mpsc::channel(8);

        let (hub, _layer) =
            observability::ObservabilityHub::new(observability::ObservabilityConfig::default());
        let obs = WebRtcSessionObs::register(
            &hub,
            "test-session".into(),
            "live/test".into(),
            IceMode::Lite,
            IceRole::Controlled,
            ice.local_ufrag().to_owned(),
            &negotiated,
            &[],
            0,
        );

        let session = WebRtcSession::new(
            "test-session".into(),
            StreamIdentifier {
                app: "live".into(),
                stream_name: "test".into(),
            },
            ice,
            server_cert.dtls_cert.clone(),
            negotiated,
            BoundUdpSockets {
                v4: None,
                v6: None,
                port: 0,
            },
            sc_tx,
            notify_tx,
            cmd_rx,
            StreamHandle::Publish(PublishResponse {
                frame_sender: frame_tx,
                control_receiver: ctrl_rx,
            }),
            obs,
        )
        .unwrap();

        (session, peer_addr, cmd_tx, notify_rx)
    }

    #[tokio::test]
    async fn test_dtls_fingerprint_mismatch_aborts_session() {
        let server_cert = ServerCertificate::generate().unwrap();
        let client_cert = ServerCertificate::generate().unwrap();
        let wrong_cert = ServerCertificate::generate().unwrap();

        let (mut session, peer_addr, _cmd_tx, _notify_rx) = build_test_session(
            &server_cert,
            Some(wrong_cert.sha256_fingerprint.clone()),
            SetupRole::Passive,
        );

        let mut peer_dtls = DtlsSession::new_client(client_cert.dtls_cert.clone()).unwrap();
        let mut to_server = peer_dtls
            .handle_timeout(Instant::now())
            .unwrap()
            .outgoing_packets;
        let mut to_client = Vec::new();
        let mut mismatch_err = None;

        'handshake: for _ in 0..16 {
            for pkt in to_server.drain(..) {
                let poll = session.dtls.handle_packet(&pkt).unwrap();
                let out = poll.outgoing_packets.clone();
                if let Err(err) = session.process_dtls_poll(poll, Some(peer_addr)).await {
                    mismatch_err = Some(err);
                    break 'handshake;
                }
                to_client.extend(out);
            }
            for pkt in to_client.drain(..) {
                let poll = peer_dtls.handle_packet(&pkt).unwrap();
                to_server.extend(poll.outgoing_packets);
            }
        }

        assert!(
            mismatch_err.is_some(),
            "expected DTLS fingerprint mismatch error"
        );
        assert!(session.closed, "session must be marked closed on mismatch");
        assert!(
            session.srtp.is_none(),
            "SRTP keys must not be installed on fingerprint mismatch"
        );
    }

    #[tokio::test]
    async fn test_dtls_close_notify_terminates_session() {
        let server_cert = ServerCertificate::generate().unwrap();
        let (mut session, peer_addr, _cmd_tx, mut notify_rx) =
            build_test_session(&server_cert, None, SetupRole::Passive);

        let poll = DtlsPollResult {
            closed: true,
            ..Default::default()
        };
        session
            .process_dtls_poll(poll, Some(peer_addr))
            .await
            .unwrap();
        assert!(session.closed);

        let handle = tokio::spawn(session.run());
        let notify = time::timeout(Duration::from_secs(1), notify_rx.recv())
            .await
            .expect("notify timeout")
            .expect("notify channel closed");
        assert!(matches!(notify, SessionNotify::Closed { .. }));
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn test_dtls_active_role_for_passive_offer() {
        let server_cert = ServerCertificate::generate().unwrap();
        let peer_cert = ServerCertificate::generate().unwrap();

        let (mut session, peer_addr, _cmd_tx, _notify_rx) = build_test_session(
            &server_cert,
            Some(peer_cert.sha256_fingerprint.clone()),
            SetupRole::Active,
        );
        assert!(!session.dtls.is_server());

        let mut peer_dtls = DtlsSession::new_server(peer_cert.dtls_cert.clone()).unwrap();
        let mut peer_keys = None;

        let init_poll = session.dtls.handle_timeout(Instant::now()).unwrap();
        let mut to_peer = init_poll.outgoing_packets.clone();
        session
            .process_dtls_poll(init_poll, Some(peer_addr))
            .await
            .unwrap();

        let mut to_session = Vec::new();
        for _ in 0..16 {
            for pkt in to_peer.drain(..) {
                let poll = peer_dtls.handle_packet(&pkt).unwrap();
                if let Some(k) = poll.srtp_keys {
                    peer_keys = Some(k);
                }
                to_session.extend(poll.outgoing_packets);
            }
            for pkt in to_session.drain(..) {
                let poll = session.dtls.handle_packet(&pkt).unwrap();
                let out = poll.outgoing_packets.clone();
                session
                    .process_dtls_poll(poll, Some(peer_addr))
                    .await
                    .unwrap();
                to_peer.extend(out);
            }
            if session.srtp.is_some() && peer_keys.is_some() {
                break;
            }
        }

        assert!(session.dtls_fingerprint_verified);
        assert!(!session.closed);
        assert!(session.srtp.is_some());

        let (km, profile) = peer_keys.expect("peer exported SRTP keys");
        let mut peer_srtp = SrtpContextPair::from_dtls_keying_material(&km, profile, true).unwrap();
        let sample_rtp = vec![
            0x80, 96, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x11, 0x22, 0x33, 0x44, 0xde, 0xad,
        ];
        let protected = peer_srtp.outbound.protect_rtp(&sample_rtp).unwrap();
        let decrypted = session
            .srtp
            .as_mut()
            .unwrap()
            .inbound
            .unprotect_rtp(&protected)
            .unwrap();
        assert_eq!(decrypted, sample_rtp);
    }
}
