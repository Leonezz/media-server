//! RTCP feedback, retransmissions and periodic sender/receiver reports.
use std::time::Instant;

use client_utils::tap::{TapDir, TapEvent, TapQosEvent, WireTap};
use rtp_formats::rtcp::{
    RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket,
};
use rtp_session::mux::{RtpFeedbackEvent, RtpMuxedEngine};
use smallvec::SmallVec;

use super::{WebRtcClientEngine, WebRtcClientEvent, tracks::ClientMedia};
use crate::errors::WebRtcClientResult;

impl<T: WireTap> WebRtcClientEngine<T> {
    fn build_feedback_packet(
        &mut self,
        now: Instant,
        sender_ssrc: u32,
        feedback: RtcpPacket,
    ) -> WebRtcClientResult<Option<RtcpCompoundPacket>> {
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

    /// Send an encrypted SRTCP `PLI` requesting an immediate video keyframe from the WHEP server.
    pub fn request_keyframe(&mut self, now: Instant) -> WebRtcClientResult<()> {
        let ClientMedia::Play(rx) = &self.media else {
            return Ok(());
        };
        if !self.transport.can_send_media() {
            return Ok(());
        }
        let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) else {
            return Ok(());
        };
        let Some(media_ssrc) = rx.video.as_ref().and_then(|v| v.remote_ssrc) else {
            return Ok(());
        };

        self.mux_engine.record_pli_sent(local_v_ssrc);
        if T::ENABLED {
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::Feedback {
                    kind: "PLI",
                    direction: TapDir::Tx,
                    detail: format!("sender_ssrc={local_v_ssrc} media_ssrc={media_ssrc}"),
                }),
            );
        }
        let pli = RtpMuxedEngine::build_pli(local_v_ssrc, media_ssrc);
        if let Some(compound) = self.build_feedback_packet(
            now,
            local_v_ssrc,
            RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(pli)),
        )? {
            self.send_rtcp_compound(now, &compound)?;
        }
        Ok(())
    }

    pub(super) fn handle_rtcp_feedback(
        &mut self,
        now: Instant,
        ev: RtpFeedbackEvent,
    ) -> WebRtcClientResult<()> {
        match ev {
            RtpFeedbackEvent::Nack {
                media_ssrc,
                lost_seqs,
                retransmit_packets,
                is_rtx,
                ..
            } => {
                if T::ENABLED {
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::Feedback {
                            kind: "NACK",
                            direction: TapDir::Rx,
                            detail: format!("media_ssrc={media_ssrc} lost={lost_seqs:?}"),
                        }),
                    );
                }
                let ClientMedia::Publish(tx) = &self.media else {
                    return Ok(());
                };
                let count = retransmit_packets.len() as u64;
                if count > 0 {
                    self.mux_engine.record_retransmitted(media_ssrc, count);
                }
                let rid = tx.rid(media_ssrc).map(str::to_owned);
                let wall_now = self.clock_anchor.wall_at(now);
                for mut pkt in retransmit_packets {
                    self.attach_rtp_header_extensions(&mut pkt, wall_now, rid.as_deref(), is_rtx)?;
                    if is_rtx {
                        self.mux_engine.on_outgoing_rtx(media_ssrc, &pkt, now);
                    }
                    self.send_rtp_packet(now, &pkt, false, is_rtx)?;
                }
            }
            RtpFeedbackEvent::Pli { media_ssrc, .. } => {
                self.on_keyframe_request(now, "PLI", media_ssrc)
            }
            RtpFeedbackEvent::Fir { media_ssrc, .. } => {
                self.on_keyframe_request(now, "FIR", media_ssrc)
            }
        }
        Ok(())
    }

    fn on_keyframe_request(&mut self, now: Instant, kind: &'static str, media_ssrc: u32) {
        if T::ENABLED {
            self.tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::Feedback {
                    kind,
                    direction: TapDir::Rx,
                    detail: format!("media_ssrc={media_ssrc}"),
                }),
            );
        }
        let rid = match &self.media {
            ClientMedia::Publish(tx) => tx.rid(media_ssrc).map(str::to_owned),
            ClientMedia::Play(_) => None,
        };
        self.events
            .push_back(WebRtcClientEvent::KeyframeRequested { media_ssrc, rid });
    }
    pub(super) fn maybe_send_video_nack(&mut self, now: Instant) -> WebRtcClientResult<()> {
        let ClientMedia::Play(rx) = &mut self.media else {
            return Ok(());
        };
        let Some(video) = &mut rx.video else {
            return Ok(());
        };
        if !self.transport.can_send_media() {
            return Ok(());
        }
        let (Some(local_v_ssrc), Some(media_ssrc)) = (
            self.negotiated.video.as_ref().map(|v| v.ssrc),
            video.remote_ssrc,
        ) else {
            return Ok(());
        };

        let (maybe_nack, abandoned) = self.mux_engine.poll_nack_at(local_v_ssrc, media_ssrc, now);
        if !abandoned.is_empty() {
            let out = video.ingest.mark_abandoned(now, &abandoned)?;
            video.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
        }

        if let Some(nack) = maybe_nack {
            if T::ENABLED {
                self.tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::Feedback {
                        kind: "NACK",
                        direction: TapDir::Tx,
                        detail: format!(
                            "media_ssrc={media_ssrc} lost={:?}",
                            nack.lost_sequence_numbers()
                        ),
                    }),
                );
            }
            if let Some(compound) = self.build_feedback_packet(
                now,
                local_v_ssrc,
                RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack)),
            )? {
                self.send_rtcp_compound(now, &compound)?;
            }
        }
        Ok(())
    }

    pub(super) fn maybe_send_twcc_feedback(&mut self, now: Instant) -> WebRtcClientResult<()> {
        let ClientMedia::Play(rx) = &mut self.media else {
            return Ok(());
        };
        if !self.transport.can_send_media() || !self.negotiated.transport_cc {
            return Ok(());
        }
        let Some(media_ssrc) = rx
            .video
            .iter()
            .chain(&rx.audio)
            .find_map(|track| track.remote_ssrc)
        else {
            return Ok(());
        };
        let sender_ssrc = self
            .negotiated
            .video
            .as_ref()
            .map(|v| v.ssrc)
            .or_else(|| self.negotiated.audio.as_ref().map(|a| a.ssrc))
            .unwrap_or(1);

        if let Some(twcc) = rx.twcc.build_feedback(sender_ssrc, media_ssrc) {
            if T::ENABLED {
                self.tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::Feedback {
                        kind: "TWCC",
                        direction: TapDir::Tx,
                        detail: format!("base_seq={}", twcc.base_sequence_number),
                    }),
                );
            }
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

    pub(super) fn send_periodic_rtcp_reports(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if !self.transport.can_send_media() {
            return Ok(());
        }
        let mut sources = SmallVec::<[u32; 8]>::new();
        match &self.media {
            ClientMedia::Play(_) => {
                sources.extend(self.negotiated.video.as_ref().map(|v| v.ssrc));
            }
            ClientMedia::Publish(tx) => {
                for layer in &tx.layers {
                    sources.push(layer.egress.ssrc());
                    if let Some(ssrc) = layer.rtx_ssrc
                        && self.mux_engine.has_sent_rtp(ssrc)
                    {
                        sources.push(ssrc);
                    }
                }
            }
        }
        sources.extend(self.negotiated.audio.as_ref().map(|a| a.ssrc));
        for ssrc in sources {
            if let Some(compound) = self.mux_engine.build_rtcp_report(ssrc, now, Vec::new())? {
                self.send_rtcp_compound(now, &compound)?;
            }
        }
        Ok(())
    }
}
