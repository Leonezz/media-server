//! Per-client WebRTC media session (WHIP publish or WHEP play).

use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use dimpl::DtlsCertificate;
use rtp_formats::{
    codec::{
        h264::{
            packet::{packetizer::RtpH264PacketPacketizer, sequencer::RtpH264Sequencer},
            paramters::packetization_mode::PacketizationMode,
        },
        opus::{OPUS_RTP_CLOCK_RATE, RtpOpusPacketizer, RtpOpusSequencer},
    },
    header::{
        RtpHeaderBuilder, RtpHeaderExtension, RtpHeaderExtensionEntry, decode_transport_wide_cc,
        encode_abs_send_time, encode_transport_wide_cc,
    },
    packet::{
        RtpTrivialPacket,
        packetizer::{RtpPacketizerItem, RtpTrivialPacketPacketizer},
        sequencer::RtpBufferedSequencer,
    },
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::{
    mux::{MuxedPacketOutput, RtpFeedbackEvent, RtpMuxedEngine, is_rtcp_packet},
    twcc::TwccReceiver,
};
use stream_center::{
    control::StreamControl,
    events::{PublishResponse, StreamCenterEvent, SubscribeResponse},
    stream_source::StreamIdentifier,
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::bytes::Bytes;
use utils::traits::{dynamic_sized_packet::DynamicSizedPacket, writer::WriteTo};
use uuid::Uuid;
use webrtc_formats::sdp_extension::rfc8122::SetupRole;

use crate::{
    demux::{DemuxKind, demux_packet},
    dtls::DtlsSession,
    errors::{WebRtcServerError, WebRtcServerResult},
    ice::IceLiteAgent,
    negotiate::{NegotiatedSession, SessionRole},
    obs::WebRtcSessionObs,
    srtp::SrtpContextPair,
};

const WEBRTC_MTU: usize = 1200;
const RTCP_REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Target maximum bitrate advertised via RTCP REMB to WHIP publishers (4 Mbps).
const DEFAULT_WHIP_REMB_BITRATE_BPS: u64 = 4_000_000;

/// Incoming UDP packet delivered from `WebRtcServer` to a specific `WebRtcSession`.
#[derive(Debug)]
pub struct IncomingUdpPacket {
    pub src_addr: SocketAddr,
    pub data: Vec<u8>,
}

/// Control messages sent from `WebRtcServer` to a running `WebRtcSession`.
#[derive(Debug)]
pub enum SessionCommand {
    Packet(IncomingUdpPacket),
    Close,
}

/// Notification sent by `WebRtcSession` back to `WebRtcServer` on peer address binding or exit.
#[derive(Debug)]
pub enum SessionNotify {
    PeerAddrBound {
        session_id: String,
        peer_addr: SocketAddr,
    },
    Closed {
        session_id: String,
        local_ufrag: String,
        peer_addr: Option<SocketAddr>,
    },
}

pub enum StreamHandle {
    Publish(PublishResponse),
    Subscribe(SubscribeResponse),
}

pub struct WebRtcSession {
    session_id: String,
    stream_id: StreamIdentifier,
    role: SessionRole,
    ice: IceLiteAgent,
    dtls: DtlsSession,
    srtp: Option<SrtpContextPair>,
    negotiated: NegotiatedSession,
    udp_socket: Arc<UdpSocket>,
    stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
    notify_tx: mpsc::UnboundedSender<SessionNotify>,
    cmd_rx: mpsc::Receiver<SessionCommand>,
    stream_handle: StreamHandle,
    idle_timeout: Duration,

    // RTP/RTCP state
    mux_engine: RtpMuxedEngine,
    twcc_receiver: TwccReceiver,
    outbound_twcc_seq: u16,
    video_sequencer: RtpH264Sequencer,
    audio_sequencer: RtpOpusSequencer,
    video_ts_base: Option<u32>,
    audio_ts_base: Option<u32>,
    remote_video_ssrc: Option<u32>,
    remote_audio_ssrc: Option<u32>,
    last_sps_pps: Option<(Vec<u8>, Vec<u8>)>,
    video_packetizer: Option<RtpH264PacketPacketizer>,
    audio_packetizer: Option<RtpOpusPacketizer>,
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
        ice: IceLiteAgent,
        cert: DtlsCertificate,
        negotiated: NegotiatedSession,
        udp_socket: Arc<UdpSocket>,
        stream_center_tx: mpsc::UnboundedSender<StreamCenterEvent>,
        notify_tx: mpsc::UnboundedSender<SessionNotify>,
        cmd_rx: mpsc::Receiver<SessionCommand>,
        stream_handle: StreamHandle,
        idle_timeout: Duration,
        obs: WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        let dtls = match negotiated.dtls_setup {
            SetupRole::Active => DtlsSession::new_client(cert)?,
            _ => DtlsSession::new_server(cert)?,
        };
        let role = negotiated.role;

        let mut mux_engine = RtpMuxedEngine::new();
        let mut video_packetizer = None;
        let mut audio_packetizer = None;

        if let Some(ref v) = negotiated.video {
            mux_engine.add_track(v.ssrc, 90_000, 2_000_000, Some("yams-video".into()), 512);
            mux_engine.set_track_codec(v.ssrc, v.payload_type, "H264");
            if role == SessionRole::WhepPlay {
                let mut pkt = RtpH264PacketPacketizer::new(
                    WEBRTC_MTU,
                    PacketizationMode::NonInterleaved,
                    v.ssrc,
                );
                let mut hdr = pkt.rtp_header().clone();
                hdr.payload_type = v.payload_type;
                pkt.set_rtp_header(hdr);
                video_packetizer = Some(pkt);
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
            && negotiated.audio.is_some()
            && let StreamHandle::Publish(ref pub_resp) = stream_handle
        {
            use codec_common::audio::{
                AudioConfig, AudioFormat, ChannelLayout, OpusConfig, SampleFormat, SampleRate,
            };
            let _ = pub_resp
                .frame_sender
                .try_send(stream_center::gop::MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: AudioFormat {
                        sample_rate: SampleRate::Hz48000,
                        sample_format: SampleFormat::S16,
                        channels: ChannelLayout::Stereo,
                    },
                    config: Box::new(AudioConfig::Opus(OpusConfig::default())),
                });
        }

        Ok(Self {
            session_id,
            stream_id,
            role,
            ice,
            dtls,
            srtp: None,
            negotiated,
            udp_socket,
            stream_center_tx,
            notify_tx,
            cmd_rx,
            stream_handle,
            idle_timeout,
            mux_engine,
            twcc_receiver: TwccReceiver::new(),
            outbound_twcc_seq: 0,
            video_sequencer: RtpH264Sequencer::new(
                PacketizationMode::NonInterleaved,
                Default::default(),
                None,
                None,
            ),
            audio_sequencer: RtpOpusSequencer::new(256, 1),
            video_ts_base: None,
            audio_ts_base: None,
            remote_video_ssrc: None,
            remote_audio_ssrc: None,
            last_sps_pps: None,
            video_packetizer,
            audio_packetizer,
            srtp_ready_notified: false,
            dtls_fingerprint_verified: false,
            closed: false,
            last_rtcp_report: Instant::now(),
            obs,
        })
    }

    pub async fn run(mut self) {
        self.obs.on_session_start();

        let mut last_activity = Instant::now();
        let mut tick = time::interval(Duration::from_millis(100));

        loop {
            match &mut self.stream_handle {
                StreamHandle::Publish(pub_resp) => {
                    tokio::select! {
                        cmd = self.cmd_rx.recv() => {
                            match cmd {
                                Some(SessionCommand::Packet(pkt)) => {
                                    last_activity = Instant::now();
                                    if let Err(err) = self.handle_udp(pkt).await {
                                        tracing::warn!(session_id = %self.session_id, "handle_udp error: {}", err);
                                    }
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
                        ctrl = pub_resp.control_receiver.recv() => {
                            if let Some(StreamControl::RequestKeyFrame) = ctrl
                                && let Err(err) = self.send_pli_to_publisher().await
                            {
                                tracing::debug!(session_id = %self.session_id, "send PLI failed: {}", err);
                            }
                        }
                        _ = tick.tick() => {
                            if last_activity.elapsed() > self.idle_timeout {
                                tracing::info!(session_id = %self.session_id, "WHIP session idle timeout");
                                self.obs.close_reason = "idle_timeout";
                                break;
                            }
                            if let Err(err) = self.on_tick().await {
                                tracing::debug!(session_id = %self.session_id, "tick error: {}", err);
                            }
                        }
                    }
                }
                StreamHandle::Subscribe(sub_resp) => {
                    tokio::select! {
                        cmd = self.cmd_rx.recv() => {
                            match cmd {
                                Some(SessionCommand::Packet(pkt)) => {
                                    last_activity = Instant::now();
                                    if let Err(err) = self.handle_udp(pkt).await {
                                        tracing::warn!(session_id = %self.session_id, "handle_udp error: {}", err);
                                    }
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
                        frame = sub_resp.media_receiver.recv() => {
                            match frame {
                                Some(media_frame) => {
                                    if matches!(media_frame, stream_center::gop::MediaFrame::VideoConfig { .. }) {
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
                                None => {
                                    tracing::info!(session_id = %self.session_id, "stream source closed, ending WHEP session");
                                    self.obs.close_reason = "stream_closed";
                                    break;
                                }
                            }
                        }
                        _ = tick.tick() => {
                            if last_activity.elapsed() > self.idle_timeout {
                                tracing::info!(session_id = %self.session_id, "WHEP session idle timeout");
                                self.obs.close_reason = "idle_timeout";
                                break;
                            }
                            if let Err(err) = self.on_tick().await {
                                tracing::debug!(session_id = %self.session_id, "tick error: {}", err);
                            }
                        }
                    }
                }
            }

            if self.closed {
                break;
            }
        }

        self.cleanup().await;
    }

    async fn handle_udp(&mut self, pkt: IncomingUdpPacket) -> WebRtcServerResult<()> {
        match demux_packet(&pkt.data) {
            DemuxKind::Stun => {
                self.obs.on_stun_rx();
                let prev_addr = self.ice.peer_addr;
                let res = self.ice.handle_stun_packet(&pkt.data, pkt.src_addr)?;
                if self.ice.last_auth_failed {
                    self.obs.on_ice_auth_failed(pkt.src_addr);
                }
                if let Some(resp) = res {
                    self.obs.on_stun_tx();
                    let _ = self.udp_socket.send_to(&resp, pkt.src_addr).await;
                }
                if self.ice.peer_addr != prev_addr
                    && let Some(peer_addr) = self.ice.peer_addr
                {
                    self.obs.on_ice_peer_bound(prev_addr, peer_addr);
                    let _ = self.notify_tx.send(SessionNotify::PeerAddrBound {
                        session_id: self.session_id.clone(),
                        peer_addr,
                    });
                    // When server acts as DTLS client (a=setup:active), initiate ClientHello
                    // immediately once the peer address is bound via ICE.
                    if prev_addr.is_none() && !self.dtls.is_server() && !self.dtls.is_connected() {
                        let poll = self.dtls.handle_timeout(Instant::now())?;
                        self.process_dtls_poll(poll, peer_addr).await?;
                    }
                }
            }
            DemuxKind::Dtls => {
                self.obs.on_dtls_packet_rx();
                let poll = self.dtls.handle_packet(&pkt.data)?;
                self.process_dtls_poll(poll, pkt.src_addr).await?;
            }
            DemuxKind::RtpOrRtcp => {
                if self.srtp.is_none() {
                    return Ok(());
                }
                self.handle_srtp_or_srtcp(&pkt.data).await?;
            }
            DemuxKind::Unknown => {}
        }
        Ok(())
    }

    async fn process_dtls_poll(
        &mut self,
        poll: crate::dtls::DtlsPollResult,
        peer_addr: SocketAddr,
    ) -> WebRtcServerResult<()> {
        if let Some(ref peer_fp) = poll.peer_fingerprint {
            self.verify_peer_fingerprint(peer_fp)?;
        }
        for out in poll.outgoing_packets {
            let _ = self.udp_socket.send_to(&out, peer_addr).await;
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
        if !self.dtls.is_connected()
            && let Some(peer_addr) = self.ice.peer_addr
        {
            let poll = self.dtls.handle_timeout(Instant::now())?;
            self.process_dtls_poll(poll, peer_addr).await?;
        }

        if self.role == SessionRole::WhipPublish
            && self.srtp.is_some()
            && let (Some(media_ssrc), Some(local_v)) =
                (self.remote_video_ssrc, self.negotiated.video.as_ref())
            && let Some(nack) = self.mux_engine.build_nack(local_v.ssrc, media_ssrc)
        {
            self.obs.on_nack_tx();
            let compound = RtcpCompoundPacket::builder()
                .packet(RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(
                    nack,
                )))
                .build()?;
            self.send_rtcp_compound(&compound).await?;
        }

        if self.role == SessionRole::WhipPublish
            && self.srtp.is_some()
            && self.negotiated.transport_cc
            && let Some(media_ssrc) = self.remote_video_ssrc.or(self.remote_audio_ssrc)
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

        self.obs.sample_tracks(
            &self.mux_engine,
            &self.negotiated,
            self.remote_video_ssrc,
            self.remote_audio_ssrc,
        );
        Ok(())
    }

    async fn send_periodic_rtcp_reports(&mut self) -> WebRtcServerResult<()> {
        let now = SystemTime::now();
        match self.role {
            SessionRole::WhipPublish => {
                if let Some(ref local_v) = self.negotiated.video {
                    let mut extra = Vec::new();
                    if let Some(media_ssrc) = self.remote_video_ssrc {
                        let remb = RtpMuxedEngine::build_remb(
                            local_v.ssrc,
                            DEFAULT_WHIP_REMB_BITRATE_BPS,
                            vec![media_ssrc],
                        );
                        extra.push(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)));
                    }
                    if let Some(compound) =
                        self.mux_engine
                            .build_rtcp_report(local_v.ssrc, now, extra)?
                    {
                        self.send_rtcp_compound(&compound).await?;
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
                if let Some(ref local_v) = self.negotiated.video
                    && let Some(compound) =
                        self.mux_engine
                            .build_rtcp_report(local_v.ssrc, now, Vec::new())?
                {
                    self.send_rtcp_compound(&compound).await?;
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
            .on_incoming_packet(&plaintext, SystemTime::now())?;

        match out {
            MuxedPacketOutput::Rtp(rtp_pkt) => {
                if self.role == SessionRole::WhipPublish {
                    self.handle_incoming_whip_rtp(rtp_pkt).await;
                    self.obs.sample_tracks(
                        &self.mux_engine,
                        &self.negotiated,
                        self.remote_video_ssrc,
                        self.remote_audio_ssrc,
                    );
                }
            }
            MuxedPacketOutput::Rtcp {
                feedback_events, ..
            } => {
                for ev in feedback_events {
                    self.handle_rtcp_feedback(ev).await?;
                }
                self.obs.sample_tracks(
                    &self.mux_engine,
                    &self.negotiated,
                    self.remote_video_ssrc,
                    self.remote_audio_ssrc,
                );
            }
            MuxedPacketOutput::Incomplete => {}
        }
        Ok(())
    }

    async fn handle_incoming_whip_rtp(&mut self, pkt: RtpTrivialPacket) {
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc
            && let Some(payload) = pkt.header.get_extension_payload(twcc_id)
            && let Some(twcc_seq) = decode_transport_wide_cc(&payload)
        {
            self.obs.on_twcc_pkt_rx();
            self.twcc_receiver.on_packet(twcc_seq, Instant::now());
        }

        let header_mid = self
            .negotiated
            .extmap
            .mid
            .and_then(|mid_id| pkt.header.get_extension_payload(mid_id))
            .and_then(|bytes| std::str::from_utf8(&bytes).ok().map(str::to_owned));

        let pt = pkt.header.payload_type;
        let ssrc = pkt.header.ssrc;
        let ts = pkt.header.timestamp;

        let is_video = self.negotiated.video.as_ref().is_some_and(|v| {
            header_mid
                .as_deref()
                .map_or(v.payload_type == pt, |m| m == v.mid)
        });
        let is_audio = !is_video
            && self.negotiated.audio.as_ref().is_some_and(|a| {
                header_mid
                    .as_deref()
                    .map_or(a.payload_type == pt, |m| m == a.mid)
            });

        if is_video && let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) {
            self.mux_engine
                .record_remote_rtp_for_receiver(local_v_ssrc, &pkt, SystemTime::now());
            if self.remote_video_ssrc != Some(ssrc) {
                self.remote_video_ssrc = Some(ssrc);
                self.mux_engine
                    .add_track(ssrc, 90_000, 2_000_000, None, 256);
                self.mux_engine.set_track_codec(ssrc, pt, "H264");
                self.mux_engine
                    .record_remb_sent(local_v_ssrc, DEFAULT_WHIP_REMB_BITRATE_BPS);
                let remb = RtpMuxedEngine::build_remb(
                    local_v_ssrc,
                    DEFAULT_WHIP_REMB_BITRATE_BPS,
                    vec![ssrc],
                );
                if let Ok(compound) = RtcpCompoundPacket::builder()
                    .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)))
                    .build()
                {
                    let _ = self.send_rtcp_compound(&compound).await;
                }
            }
            let base = *self.video_ts_base.get_or_insert(ts);
            if let Ok(()) = self.video_sequencer.enqueue(pkt) {
                for item in self.video_sequencer.try_dump() {
                    if let Some((sps_bytes, pps_bytes, config_frame)) =
                        rtp_adapter::extract_h264_video_config(&item)
                    {
                        let changed = self.last_sps_pps.as_ref().is_none_or(|(s, p)| {
                            s.as_slice() != sps_bytes.as_slice()
                                || p.as_slice() != pps_bytes.as_slice()
                        });
                        if changed {
                            self.last_sps_pps = Some((sps_bytes, pps_bytes));
                            self.obs.on_sps_pps_updated();
                            if let StreamHandle::Publish(ref pub_resp) = self.stream_handle {
                                let _ = pub_resp.frame_sender.try_send(config_frame);
                            }
                        }
                    }
                    let frame = rtp_adapter::rtp_buffer_item_to_media_frame(item, base, 90_000);
                    if let StreamHandle::Publish(ref pub_resp) = self.stream_handle {
                        let _ = pub_resp.frame_sender.try_send(frame);
                    }
                }
            }
        } else if is_audio
            && let Some(local_a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc)
        {
            if self.remote_audio_ssrc != Some(ssrc) {
                self.remote_audio_ssrc = Some(ssrc);
            }
            self.mux_engine
                .record_remote_rtp_for_receiver(local_a_ssrc, &pkt, SystemTime::now());
            let base = *self.audio_ts_base.get_or_insert(ts);
            if let Ok(()) = self.audio_sequencer.enqueue(pkt) {
                for item in self.audio_sequencer.try_dump() {
                    let frame = rtp_adapter::rtp_buffer_item_to_media_frame(
                        item,
                        base,
                        OPUS_RTP_CLOCK_RATE,
                    );
                    if let StreamHandle::Publish(ref pub_resp) = self.stream_handle {
                        let _ = pub_resp.frame_sender.try_send(frame);
                    }
                }
            }
        }
    }

    async fn handle_rtcp_feedback(&mut self, ev: RtpFeedbackEvent) -> WebRtcServerResult<()> {
        match ev {
            RtpFeedbackEvent::Nack {
                media_ssrc,
                retransmit_packets,
                ..
            } => {
                self.obs.on_nack_rx();
                let count = retransmit_packets.len() as u64;
                if count > 0 {
                    self.mux_engine.record_retransmitted(media_ssrc, count);
                }
                for pkt in retransmit_packets {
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

    async fn send_pli_to_publisher(&mut self) -> WebRtcServerResult<()> {
        if self.srtp.is_none() {
            return Ok(());
        }
        let Some(media_ssrc) = self.remote_video_ssrc else {
            return Ok(());
        };
        let sender_ssrc = self.negotiated.video.as_ref().map(|v| v.ssrc).unwrap_or(1);
        self.mux_engine.record_pli_sent(sender_ssrc);
        self.obs.on_pli_tx(media_ssrc);
        let pli = RtpMuxedEngine::build_pli(sender_ssrc, media_ssrc);
        let compound = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)))
            .build()?;
        self.send_rtcp_compound(&compound).await
    }

    async fn send_media_frame(
        &mut self,
        frame: stream_center::gop::MediaFrame,
    ) -> WebRtcServerResult<()> {
        let ingested_at = frame.ingested_at();
        let is_video = frame.is_video() && !frame.is_sequence_header();
        let is_keyframe = frame.is_video_key_frame();

        let ts_ms = match &frame {
            stream_center::gop::MediaFrame::Video { frame_info, .. } => {
                frame_info.timestamp.pts_ms()
            }
            stream_center::gop::MediaFrame::Audio { frame_info, .. } => {
                frame_info.timestamp_nano / 1_000_000
            }
            stream_center::gop::MediaFrame::VideoConfig { timestamp_nano, .. } => {
                timestamp_nano / 1_000_000
            }
            _ => return Ok(()),
        };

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
                .filter(|v| v.ssrc == pkt.header.ssrc)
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
        let Some(peer_addr) = self.ice.peer_addr else {
            return Ok(());
        };
        if record_history {
            self.mux_engine.on_outgoing_rtp(pkt, SystemTime::now());
        }
        let mut raw = Vec::with_capacity(pkt.get_packet_bytes_count());
        pkt.write_to(&mut raw)?;
        if let Some(ref mut srtp) = self.srtp {
            let protected = srtp.outbound.protect_rtp(&raw)?;
            self.obs.on_srtp_protect_rtp(protected.len());
            let _ = self.udp_socket.send_to(&protected, peer_addr).await;
        }
        Ok(())
    }

    async fn send_rtcp_compound(
        &mut self,
        compound: &RtcpCompoundPacket,
    ) -> WebRtcServerResult<()> {
        let Some(peer_addr) = self.ice.peer_addr else {
            return Ok(());
        };
        let mut raw = Vec::new();
        compound.write_to(&mut raw)?;
        if let Some(ref mut srtp) = self.srtp {
            let protected = srtp.outbound.protect_rtcp(&raw)?;
            let _ = self.udp_socket.send_to(&protected, peer_addr).await;
        }
        Ok(())
    }

    async fn cleanup(&mut self) {
        self.obs.close(
            &self.mux_engine,
            &self.negotiated,
            self.remote_video_ssrc,
            self.remote_audio_ssrc,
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
            local_ufrag: self.ice.local_ufrag.clone(),
            peer_addr: self.ice.peer_addr,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cert::ServerCertificate, dtls::DtlsPollResult};

    async fn build_test_session(
        server_cert: &ServerCertificate,
        remote_fingerprint: Option<String>,
        dtls_setup: SetupRole,
    ) -> (
        WebRtcSession,
        Arc<UdpSocket>,
        SocketAddr,
        mpsc::Sender<SessionCommand>,
        mpsc::UnboundedReceiver<SessionNotify>,
    ) {
        let server_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer_addr = peer_sock.local_addr().unwrap();

        let ice = IceLiteAgent::new("remoteUfrag".into(), "remotePassword1234567890".into());
        let negotiated = NegotiatedSession {
            role: SessionRole::WhipPublish,
            remote_ufrag: "remoteUfrag".into(),
            remote_pwd: "remotePassword1234567890".into(),
            remote_fingerprint,
            dtls_setup,
            extmap: Default::default(),
            transport_cc: false,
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
            ice.local_ufrag.clone(),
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
            server_sock,
            sc_tx,
            notify_tx,
            cmd_rx,
            StreamHandle::Publish(PublishResponse {
                frame_sender: frame_tx,
                control_receiver: ctrl_rx,
            }),
            Duration::from_secs(5),
            obs,
        )
        .unwrap();

        (session, peer_sock, peer_addr, cmd_tx, notify_rx)
    }

    #[tokio::test]
    async fn test_dtls_fingerprint_mismatch_aborts_session() {
        let server_cert = ServerCertificate::generate().unwrap();
        let client_cert = ServerCertificate::generate().unwrap();
        let wrong_cert = ServerCertificate::generate().unwrap();

        // Expect wrong_cert's fingerprint, but peer presents client_cert
        let (mut session, _peer_sock, peer_addr, _cmd_tx, _notify_rx) = build_test_session(
            &server_cert,
            Some(wrong_cert.sha256_fingerprint.clone()),
            SetupRole::Passive,
        )
        .await;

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
                if let Err(err) = session.process_dtls_poll(poll, peer_addr).await {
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
        let (mut session, _peer_sock, peer_addr, _cmd_tx, mut notify_rx) =
            build_test_session(&server_cert, None, SetupRole::Passive).await;

        let poll = DtlsPollResult {
            closed: true,
            ..Default::default()
        };
        session.process_dtls_poll(poll, peer_addr).await.unwrap();
        assert!(session.closed);

        // Verify `run()` exits immediately and sends `SessionNotify::Closed`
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

        // Offer had a=setup:passive -> negotiated.dtls_setup == SetupRole::Active (server is DTLS client)
        let (mut session, _peer_sock, peer_addr, _cmd_tx, _notify_rx) = build_test_session(
            &server_cert,
            Some(peer_cert.sha256_fingerprint.clone()),
            SetupRole::Active,
        )
        .await;
        assert!(!session.dtls.is_server());

        let mut peer_dtls = DtlsSession::new_server(peer_cert.dtls_cert.clone()).unwrap();
        let mut peer_keys = None;

        // Trigger initial ClientHello from active server session
        let init_poll = session.dtls.handle_timeout(Instant::now()).unwrap();
        let mut to_peer = init_poll.outgoing_packets.clone();
        session
            .process_dtls_poll(init_poll, peer_addr)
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
                session.process_dtls_poll(poll, peer_addr).await.unwrap();
                to_peer.extend(out);
            }
            if session.srtp.is_some() && peer_keys.is_some() {
                break;
            }
        }

        assert!(session.dtls_fingerprint_verified);
        assert!(!session.closed);
        assert!(session.srtp.is_some());

        // Verify SRTP key direction matches: peer (DTLS server) encrypts -> session (DTLS client) decrypts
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
