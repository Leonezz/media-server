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
    header::RtpHeaderBuilder,
    packet::{
        RtpTrivialPacket,
        packetizer::{RtpPacketizerItem, RtpTrivialPacketPacketizer},
        sequencer::RtpBufferedSequencer,
    },
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket},
};
use rtp_session::mux::{MuxedPacketOutput, RtpFeedbackEvent, RtpMuxedEngine, is_rtcp_packet};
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
use utils::traits::{dynamic_sized_packet::DynamicSizedPacket, writer::WriteTo};
use uuid::Uuid;

use crate::{
    demux::{DemuxKind, demux_packet},
    dtls::DtlsSession,
    errors::WebRtcServerResult,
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
        let dtls = DtlsSession::new_server(cert)?;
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
        for out in poll.outgoing_packets {
            let _ = self.udp_socket.send_to(&out, peer_addr).await;
        }
        if let Some((km, profile)) = poll.srtp_keys {
            self.obs.on_dtls_connected(
                profile,
                self.dtls.peer_fingerprint(),
                self.negotiated.remote_fingerprint.as_deref(),
            );
            tracing::info!(
                session_id = %self.session_id,
                profile = %profile,
                "DTLS-SRTP keying material exported"
            );
            self.srtp = Some(SrtpContextPair::from_dtls_keying_material(
                &km, profile, true,
            )?);
            if self.role == SessionRole::WhepPlay && !self.srtp_ready_notified {
                self.srtp_ready_notified = true;
                if let StreamHandle::Subscribe(ref sub) = self.stream_handle {
                    let _ = sub.control_sender.try_send(StreamControl::RequestKeyFrame);
                }
            }
        }
        if poll.closed {
            self.obs.on_dtls_closed();
        }
        Ok(())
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
        let pt = pkt.header.payload_type;
        let ssrc = pkt.header.ssrc;
        let ts = pkt.header.timestamp;

        if let Some(local_v_ssrc) = self
            .negotiated
            .video
            .as_ref()
            .filter(|v| v.payload_type == pt)
            .map(|v| v.ssrc)
        {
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
        } else if let Some(local_a_ssrc) = self
            .negotiated
            .audio
            .as_ref()
            .filter(|a| a.payload_type == pt)
            .map(|a| a.ssrc)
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

        for rtp in packets {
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
