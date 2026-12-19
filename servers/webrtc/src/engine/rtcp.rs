//! RTCP reporting, retransmission feedback and publisher keyframe requests.
use std::time::Instant;

use rtp_formats::rtcp::{
    RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket,
};
use rtp_session::mux::{RtpFeedbackEvent, RtpMuxedEngine};

use super::{WebRtcPeerEngine, WebRtcPeerEvent};
use crate::{errors::WebRtcServerResult, negotiate::SessionRole};

/// Target maximum bitrate advertised via RTCP REMB to WHIP publishers (4 Mbps).
const DEFAULT_WHIP_REMB_BITRATE_BPS: u64 = 4_000_000;

impl WebRtcPeerEngine {
    fn remb_feedback(&self, sender_ssrc: u32) -> Option<RtcpPacket> {
        let sources: Vec<u32> = self
            .ingress
            .video_layers
            .iter()
            .filter_map(|l| l.primary_ssrc)
            .collect();
        if sources.is_empty() {
            return None;
        }
        let remb = RtpMuxedEngine::build_remb(sender_ssrc, DEFAULT_WHIP_REMB_BITRATE_BPS, sources);
        Some(RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Remb(remb)))
    }

    pub(super) fn build_feedback_packet(
        &mut self,
        now: Instant,
        sender_ssrc: u32,
        feedback: RtcpPacket,
    ) -> WebRtcServerResult<Option<RtcpCompoundPacket>> {
        if self.negotiated.rtcp_rsize {
            return Ok(Some(
                RtcpCompoundPacket::builder()
                    .packet(feedback)
                    .build_reduced()?,
            ));
        }
        Ok(self
            .mux_engine
            .build_rtcp_report(sender_ssrc, now, vec![feedback])?)
    }

    pub(super) fn send_initial_remb(&mut self, now: Instant, local_v_ssrc: u32) {
        if let Some(feedback) = self.remb_feedback(local_v_ssrc)
            && let Ok(Some(compound)) = self.build_feedback_packet(now, local_v_ssrc, feedback)
        {
            self.mux_engine
                .record_remb_sent(local_v_ssrc, DEFAULT_WHIP_REMB_BITRATE_BPS);
            let _ = self.send_rtcp_compound(now, &compound);
        }
    }

    /// Send an encrypted RTCP `PLI` compound packet toward the WHIP publisher.
    pub fn request_publisher_keyframe(
        &mut self,
        now: Instant,
        target_layer: Option<&str>,
    ) -> WebRtcServerResult<()> {
        if !self.transport.can_send_media() {
            return Ok(());
        }
        let targets: Vec<(u32, u32)> = self
            .ingress
            .video_layers
            .iter()
            .filter(|l| target_layer.is_none_or(|rid| l.rid == rid))
            .filter_map(|l| l.primary_ssrc.map(|ms| (l.local_rx_ssrc, ms)))
            .collect();
        for (sender_ssrc, media_ssrc) in targets {
            self.mux_engine.record_pli_sent(sender_ssrc);
            self.obs.on_pli_tx(media_ssrc);
            let pli = RtpMuxedEngine::build_pli(sender_ssrc, media_ssrc);
            if let Some(compound) = self.build_feedback_packet(
                now,
                sender_ssrc,
                RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)),
            )? {
                self.send_rtcp_compound(now, &compound)?;
            }
        }
        Ok(())
    }

    pub(super) fn maybe_send_twcc_feedback(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if self.role != SessionRole::WhipPublish
            || !self.transport.can_send_media()
            || !self.negotiated.transport_cc
        {
            return Ok(());
        }
        let Some(media_ssrc) = self
            .ingress
            .video_layers
            .iter()
            .find_map(|l| l.primary_ssrc)
            .or(self.ingress.remote_video_ssrc)
            .or(self.ingress.remote_audio_ssrc)
        else {
            return Ok(());
        };
        let sender_ssrc = self
            .negotiated
            .video
            .as_ref()
            .map(|t| t.ssrc)
            .or_else(|| self.negotiated.audio.as_ref().map(|t| t.ssrc))
            .unwrap_or(1);
        if let Some(twcc) = self
            .ingress
            .twcc_receiver
            .build_feedback(sender_ssrc, media_ssrc)
        {
            self.obs.on_twcc_feedback_tx();
            if let Some(compound) = self.build_feedback_packet(
                now,
                sender_ssrc,
                RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Twcc(twcc)),
            )? {
                self.send_rtcp_compound(now, &compound)?;
            }
        }
        Ok(())
    }

    pub(super) fn maybe_send_all_video_nacks(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if self.role != SessionRole::WhipPublish || !self.transport.can_send_media() {
            return Ok(());
        }
        let layer_cnt = self.ingress.video_layers.len();
        for idx in 0..layer_cnt {
            self.maybe_send_layer_nack(now, idx)?;
        }
        Ok(())
    }

    pub(super) fn maybe_send_layer_nack(
        &mut self,
        now: Instant,
        layer_idx: usize,
    ) -> WebRtcServerResult<()> {
        if self.role != SessionRole::WhipPublish || !self.transport.can_send_media() {
            return Ok(());
        }
        let Some((local_rx_ssrc, media_ssrc)) = self
            .ingress
            .video_layers
            .get(layer_idx)
            .and_then(|l| l.primary_ssrc.map(|ms| (l.local_rx_ssrc, ms)))
        else {
            return Ok(());
        };
        let (maybe_nack, abandoned) = self.mux_engine.poll_nack_at(local_rx_ssrc, media_ssrc, now);
        if !abandoned.is_empty() {
            let released = self.ingress.video_layers[layer_idx].abandon(now, &abandoned);
            self.feed_layer_sequencer(now, layer_idx, released);
        }
        if let Some(nack) = maybe_nack {
            self.obs.on_nack_tx();
            if let Some(compound) = self.build_feedback_packet(
                now,
                local_rx_ssrc,
                RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)),
            )? {
                self.send_rtcp_compound(now, &compound)?;
            }
        }
        Ok(())
    }

    fn send_report(
        &mut self,
        now: Instant,
        ssrc: u32,
        extra: Vec<RtcpPacket>,
    ) -> WebRtcServerResult<()> {
        if let Some(compound) = self.mux_engine.build_rtcp_report(ssrc, now, extra)? {
            self.send_rtcp_compound(now, &compound)?;
        }
        Ok(())
    }

    pub(super) fn send_periodic_rtcp_reports(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if let Some((ssrc, rtx)) = self.negotiated.video.as_ref().map(|v| (v.ssrc, v.rtx)) {
            match self.role {
                SessionRole::WhipPublish => {
                    self.send_report(now, ssrc, self.remb_feedback(ssrc).into_iter().collect())?;
                    for index in 1..self.ingress.video_layers.len() {
                        let layer = &self.ingress.video_layers[index];
                        if layer.primary_ssrc.is_some() {
                            self.send_report(now, layer.local_rx_ssrc, Vec::new())?;
                        }
                    }
                }
                SessionRole::WhepPlay => {
                    self.send_report(now, ssrc, Vec::new())?;
                    if let Some(rtx) = rtx
                        && self.mux_engine.has_sent_rtp(rtx.ssrc)
                    {
                        self.send_report(now, rtx.ssrc, Vec::new())?;
                    }
                }
            }
        }
        if let Some(audio) = &self.negotiated.audio {
            self.send_report(now, audio.ssrc, Vec::new())?;
        }
        Ok(())
    }

    pub(super) fn handle_rtcp_feedback(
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
                    self.attach_rtp_header_extensions(&mut pkt, wall_now)?;
                    if is_rtx {
                        self.mux_engine.on_outgoing_rtx(media_ssrc, &pkt, now);
                        self.obs.on_rtx_tx(1);
                    }
                    self.send_rtp_packet(now, &pkt, false)?;
                }
            }
            RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                self.obs.on_pli_rx(now, media_ssrc);
                self.request_video_refresh(media_ssrc);
            }
            RtpFeedbackEvent::Fir { media_ssrc, .. } => {
                self.obs.on_fir_rx(now, media_ssrc);
                self.request_video_refresh(media_ssrc);
            }
        }
        Ok(())
    }

    fn request_video_refresh(&mut self, media_ssrc: u32) {
        if self.role == SessionRole::WhepPlay
            && self
                .negotiated
                .video
                .as_ref()
                .is_some_and(|v| v.ssrc == media_ssrc)
            && self.mux_engine.has_track(media_ssrc)
        {
            self.events.push_back(WebRtcPeerEvent::RequestKeyFrame);
        }
    }
}
