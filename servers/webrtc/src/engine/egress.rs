//! WHEP packetization, layer switching and per-packet header extensions.
use std::time::{Instant, SystemTime};
use webrtc_signaling::WebRtcSelectLayerResponse;
use yams_diagnostics::{FailureCount, reason};

use codec_common::video::VideoCodecCommon;
use rtp_adapter::{RtpEgressTrackEngine, sdp::RtpTrackSpec};
use rtp_formats::packet::RtpTrivialPacket;
use rtp_session::fec::{AudioRedSender, VideoFecMode, VideoFecSender};
use stream_center::{
    events::LayerSelectionResult,
    gop::{CodedVideoTiming, MediaFrame},
};

use super::WebRtcPeerEngine;
use crate::{
    errors::{WebRtcServerResult, check_whep_audio},
    negotiate::{NegotiatedSession, NegotiatedVideoFec, SessionRole},
    obs::WebRtcSessionObs,
};

pub(super) const WEBRTC_MTU: usize = 1200;
const FLEXFEC_HEADER_OVERHEAD: usize = 32;
const RED_ULPFEC_HEADER_OVERHEAD: usize = 20;
const AUDIO_RED_OVERHEAD: usize = 12;
const DEFAULT_VIDEO_FEC_GROUP: usize = 4;
struct PendingEgress {
    ingested_at: Option<Instant>,
    fec: Option<rtp_session::fec::VideoFecFrame>,
    is_video: bool,
    video: Option<CodedVideoTiming>,
    keyframe_layer: Option<String>,
}

#[derive(Default)]
pub(super) struct WhepEgress {
    timeline: rtp_session::clock::SenderTimeline,
    pending: Option<PendingEgress>,
    outbound_twcc_seq: u16,
    video_packetizer: Option<RtpEgressTrackEngine>,
    waiting_for_keyframe: bool,
    audio_packetizer: Option<RtpEgressTrackEngine>,
    video_fec_tx: Option<VideoFecSender>,
    audio_red_tx: Option<AudioRedSender>,
    fec_failures: FailureCount,
    available_layers: Vec<String>,
    active_layer: Option<String>,
    target_layer: Option<String>,
    layer_switches: u64,
}

impl WhepEgress {
    fn track(&mut self, video: bool) -> Option<&mut RtpEgressTrackEngine> {
        if video {
            self.video_packetizer.as_mut()
        } else {
            self.audio_packetizer.as_mut()
        }
    }

    pub(super) fn new(
        negotiated: &NegotiatedSession,
        initial_layers: (Vec<String>, Option<String>),
        obs: &WebRtcSessionObs,
    ) -> WebRtcServerResult<Self> {
        let egress = Self::prepare(negotiated, initial_layers)?;
        if !egress.available_layers.is_empty() {
            egress.observe_layers(obs, false);
        }
        Ok(egress)
    }

    fn prepare(
        negotiated: &NegotiatedSession,
        initial_layers: (Vec<String>, Option<String>),
    ) -> WebRtcServerResult<Self> {
        if negotiated.role != SessionRole::WhepPlay {
            return Ok(Self::default());
        }
        let mut egress = Self::default();
        if let Some(v) = &negotiated.video {
            let ext_overhead = negotiated
                .extmap
                .outbound_extension(Some(&v.mid), None, false, SystemTime::UNIX_EPOCH, 0)?
                .map_or(0, |ext| ext.encoded_len());
            let fec_overhead = match negotiated.video_fec {
                Some(NegotiatedVideoFec::FlexFec { .. }) => {
                    FLEXFEC_HEADER_OVERHEAD.saturating_add(ext_overhead)
                }
                Some(NegotiatedVideoFec::RedUlpFec { .. }) => {
                    RED_ULPFEC_HEADER_OVERHEAD.saturating_add(ext_overhead)
                }
                None => 0,
            };
            egress.video_packetizer = Some(
                RtpTrackSpec::negotiated(
                    v.codec,
                    v.payload_type,
                    v.clock_rate,
                    v.channels,
                    v.fmtp.as_deref(),
                )?
                .packetizer(
                    v.ssrc,
                    negotiated.extmap.packetizer_mtu(
                        WEBRTC_MTU.saturating_sub(fec_overhead),
                        &v.mid,
                        None,
                        v.rtx.is_some(),
                    )?,
                )?,
            );
            egress.video_fec_tx = match negotiated.video_fec {
                Some(NegotiatedVideoFec::FlexFec {
                    payload_type, ssrc, ..
                }) => {
                    let pt = webrtc_proto::negotiate::fec_payload_type(payload_type)?;
                    Some(VideoFecSender::new(
                        VideoFecMode::FlexFec {
                            payload_type: pt,
                            fec_ssrc: ssrc,
                            next_seq: 1,
                        },
                        DEFAULT_VIDEO_FEC_GROUP,
                    ))
                }
                Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) => {
                    let red_pt = webrtc_proto::negotiate::fec_payload_type(red_pt)?;
                    let ulpfec_pt = webrtc_proto::negotiate::fec_payload_type(ulpfec_pt)?;
                    Some(
                        VideoFecSender::new(
                            VideoFecMode::RedUlpFec { red_pt, ulpfec_pt },
                            DEFAULT_VIDEO_FEC_GROUP,
                        )
                        .with_mutable_extensions(negotiated.extmap.fec_mutable_ids()),
                    )
                }
                None => None,
            };
            (egress.available_layers, egress.target_layer) = initial_layers;
        }
        if let Some(a) = &negotiated.audio {
            let red_overhead = if negotiated.audio_fec.is_some() {
                AUDIO_RED_OVERHEAD
            } else {
                0
            };
            let mut sender = RtpTrackSpec::negotiated(
                a.codec,
                a.payload_type,
                a.clock_rate,
                a.channels,
                a.fmtp.as_deref(),
            )?
            .packetizer(
                a.ssrc,
                negotiated.extmap.packetizer_mtu(
                    WEBRTC_MTU.saturating_sub(red_overhead),
                    &a.mid,
                    None,
                    false,
                )?,
            )?;
            if let Some(te) = &a.telephone_event {
                sender = sender.with_telephone_event_fmtp(
                    te.payload_type,
                    te.clock_rate,
                    Some(te.events.clone()),
                )?;
            }
            egress.audio_packetizer = Some(sender);
            egress.audio_red_tx = if let Some(af) = negotiated.audio_fec {
                let pt = webrtc_proto::negotiate::fec_payload_type(af.red_pt)?;
                let red_mtu = negotiated
                    .extmap
                    .packetizer_mtu(WEBRTC_MTU, &a.mid, None, false)?;
                Some(AudioRedSender::new(pt, red_mtu, 1))
            } else {
                None
            };
        }
        Ok(egress)
    }

    /// A server offer has no outbound media yet. Build the accepted packetizers
    /// before committing ICE/DTLS, including narrowed events and repair formats.
    pub(super) fn prepare_answer(&self, accepted: &NegotiatedSession) -> WebRtcServerResult<Self> {
        Self::prepare(
            accepted,
            (self.available_layers.clone(), self.target_layer.clone()),
        )
    }

    pub(super) fn commit_answer(&mut self, accepted: Self, obs: &WebRtcSessionObs) {
        *self = accepted;
        self.observe_layers(obs, false);
    }

    #[cfg(test)]
    pub(super) fn has_extension_tx(&self) -> (bool, bool, bool) {
        (
            self.video_fec_tx.is_some(),
            self.audio_red_tx.is_some(),
            self.audio_packetizer
                .as_ref()
                .is_some_and(|p| p.telephone_event_pt().is_some()),
        )
    }

    fn observe_layers(&self, obs: &WebRtcSessionObs, switched: bool) {
        obs.on_whep_layer_state(
            self.available_layers.clone(),
            self.active_layer.clone(),
            self.target_layer.clone(),
            self.layer_switches,
            switched,
        );
    }

    fn activate(&mut self, rid: String, obs: &WebRtcSessionObs) {
        let switched = self.active_layer.is_some();
        if switched {
            self.layer_switches += 1;
        }
        if !self.available_layers.contains(&rid) {
            self.available_layers.push(rid.clone());
        }
        self.active_layer = Some(rid);
        self.observe_layers(obs, switched);
    }
}

impl WebRtcPeerEngine {
    /// The subscription can still carry video after a WHEP answer rejected it.
    pub(crate) fn has_whep_video(&self) -> bool {
        self.egress.video_packetizer.is_some()
    }

    /// An actually lost video packet breaks the decode chain. A temporary
    /// absence of a route, on the other hand, leaves the current AU intact.
    pub(super) fn recover_egress_video(&mut self) {
        if self.egress.waiting_for_keyframe || !self.has_whep_video() {
            return;
        }
        if self
            .egress
            .pending
            .as_ref()
            .is_some_and(|frame| frame.is_video)
        {
            self.egress.pending = None;
            if let Some(track) = &mut self.egress.video_packetizer {
                track.cancel_pending();
            }
        }
        self.egress.waiting_for_keyframe = true;
        self.events
            .push_back(super::WebRtcPeerEvent::RequestKeyFrame);
    }

    /// Return the source's selection snapshot. Its reply may arrive before or
    /// after the corresponding keyframe reaches this egress, so only the
    /// keyframe path may advance the observed active RID and switch count.
    pub fn apply_selected_layer_result(
        &mut self,
        res: &LayerSelectionResult,
    ) -> WebRtcSelectLayerResponse {
        if !self.has_whep_video() {
            return WebRtcSelectLayerResponse {
                active_layer: None,
                target_layer: None,
                available_layers: Vec::new(),
                switch_count: 0,
            };
        }
        self.egress
            .available_layers
            .clone_from(&res.available_layers);
        self.egress.target_layer.clone_from(&res.target_layer);
        self.egress.observe_layers(&self.obs, false);
        WebRtcSelectLayerResponse {
            active_layer: res.active_layer.clone(),
            target_layer: res.target_layer.clone(),
            available_layers: res.available_layers.clone(),
            switch_count: res.switch_count,
        }
    }

    /// Start a frame and queue at most one batch of protected packets.
    /// While `has_pending_egress` holds, resume with `advance_egress` before
    /// accepting another frame, including sequence headers.
    pub fn push_egress_frame(&mut self, now: Instant, frame: MediaFrame) -> WebRtcServerResult<()> {
        if self.has_pending_egress() {
            return Err(rtp_adapter::errors::RtpAdapterError::PendingSample.into());
        }
        if !self.can_send_media() {
            return Err(crate::errors::WebRtcServerError::MediaNotReady);
        }
        // A new layer or sequence header cannot change the codec negotiated in SDP.
        if frame.is_video() {
            let Some(track) = &self.negotiated.video else {
                return Ok(());
            };
            let expected = VideoCodecCommon::from(track.codec);
            if let MediaFrame::VideoConfig { config, .. } = &frame {
                if VideoCodecCommon::from(config.as_ref()) == expected
                    && let Some(ref mut pkt) = self.egress.video_packetizer
                {
                    pkt.cache_config(frame)?;
                }
                return Ok(());
            }
            if frame.video_codec_id() != Some(expected)
                || (self.egress.waiting_for_keyframe && !frame.is_video_key_frame())
            {
                return Ok(());
            }
        } else if let Some(track) = &self.negotiated.audio {
            match &frame {
                MediaFrame::AudioConfig { config, .. } => {
                    if !track.accepts_config(config) {
                        return Err(crate::errors::WebRtcServerError::UnsupportedWhepAudio(
                            config.as_ref().into(),
                        ));
                    }
                    return check_whep_audio(config.as_ref().into());
                }
                MediaFrame::Audio { frame_info, .. } => {
                    check_whep_audio(frame_info.codec_id)?;
                    if !track.accepts_sample(frame_info) {
                        return Err(crate::errors::WebRtcServerError::UnsupportedWhepAudio(
                            frame_info.codec_id,
                        ));
                    }
                }
                MediaFrame::Metadata { metadata, .. }
                    if metadata.dtmf.is_some_and(|tone| {
                        track.telephone_event.as_ref().is_some_and(|te| {
                            // A server-offer answer can narrow or omit the offered event list.
                            te.events.supports_event(tone.event)
                        })
                    }) => {}
                _ => return Ok(()),
            }
        } else {
            return Ok(());
        }
        let ingested_at = frame.ingested_at();
        let is_video = frame.is_video() && !frame.is_sequence_header();
        let video = frame.coded_video_timing();
        let keyframe_layer = frame
            .video_layer()
            .filter(|rid| {
                frame.is_video_key_frame() && self.egress.active_layer.as_deref() != Some(*rid)
            })
            .map(str::to_owned);

        let Some(packetizer) = self.egress.track(is_video) else {
            return Ok(());
        };
        if let MediaFrame::Metadata {
            timestamp_nano,
            ref metadata,
        } = frame
            && let Some(tone) = metadata.dtmf
        {
            packetizer.begin_dtmf(tone, timestamp_nano)?;
        } else {
            packetizer.begin_frame(frame)?;
        }
        if !packetizer.has_pending() {
            return Ok(());
        }
        if is_video {
            self.egress.waiting_for_keyframe = false;
        }
        self.egress.pending = Some(PendingEgress {
            fec: self
                .negotiated
                .video
                .as_ref()
                .filter(|_| is_video && self.negotiated.video_fec.is_some())
                .map(|track| rtp_session::fec::VideoFecFrame::new(track.codec)),
            ingested_at,
            is_video,
            video,
            keyframe_layer,
        });
        self.advance_egress(now)
    }

    pub fn has_pending_egress(&self) -> bool {
        self.egress.pending.is_some()
    }

    /// Advance at most one transport batch. The session polls control, reads,
    /// timers and cancellation before resuming the next part of a large frame.
    pub fn advance_egress(&mut self, now: Instant) -> WebRtcServerResult<()> {
        if !self.can_send_media() {
            return Ok(());
        }
        let Some(mut frame) = self.egress.pending.take() else {
            return Ok(());
        };
        let Some(track) = self.egress.track(frame.is_video) else {
            return Ok(());
        };
        let batch = match track.take_transport_batch() {
            Ok(batch) => batch,
            Err(error) => {
                track.cancel_pending();
                return Err(error.into());
            }
        };
        let packets = batch.packets;
        let sent_media = packets.len();
        let mut more = track.has_pending();
        let dtmf = packets
            .first()
            .is_some_and(|p| Some(p.header.payload_type()) == track.telephone_event_pt());
        if let Some(sample) = batch.clock {
            let clock = self
                .egress
                .timeline
                .sample(now, sample.pts_ns, sample.rtp_timestamp);
            self.mux_engine.set_sender_clock(sample.ssrc, clock);
        }
        let wall_now = self.clock_anchor.wall_at(now);
        let mut seq_shift = 0u16;
        for mut rtp in packets {
            if frame.is_video && seq_shift != 0 {
                rtp.header.sequence_number = rtp.header.sequence_number.wrapping_add(seq_shift);
            }
            if !frame.is_video
                && !dtmf
                && let Some(red) = self.egress.audio_red_tx.as_mut()
            {
                let before = red.stats().fec_bytes_tx;
                match red.wrap(&rtp) {
                    Ok(wrapped) => {
                        rtp = wrapped;
                        let added = red.stats().fec_bytes_tx.saturating_sub(before);
                        if added > 0
                            && let Some(a) = &self.negotiated.audio
                        {
                            self.mux_engine.record_fec_tx(a.ssrc, added);
                        }
                    }
                    Err(err) => {
                        if let Some(count) = self.egress.fec_failures.record() {
                            self.diagnostics.push(super::PeerDiagnostic::AudioRed {
                                report: yams_diagnostics::DiagnosticReport::capture(&err)
                                    .with_fallback(reason!("webrtc.fec_wrap")),
                                count,
                            });
                        }
                    }
                }
            }
            if let Err(err) = self
                .attach_rtp_header_extensions(&mut rtp, wall_now)
                .and_then(|()| {
                    let red = match &self.egress.video_fec_tx {
                        Some(tx) if frame.is_video => tx.wrap_media(&rtp)?,
                        _ => None,
                    };
                    self.send_rtp_packet(now, red.as_ref().unwrap_or(&rtp), true)?
                        .then_some(())
                        .ok_or(crate::errors::WebRtcServerError::MediaNotReady)
                })
            {
                if let Some(track) = self.egress.track(frame.is_video) {
                    track.cancel_pending();
                }
                if frame.is_video {
                    self.recover_egress_video();
                }
                return Err(err);
            }
            if frame.is_video {
                let mut allocated_red = false;
                let fec_res = self
                    .egress
                    .video_fec_tx
                    .as_mut()
                    .zip(frame.fec.as_mut())
                    .map(|(fec_tx, state)| {
                        let media_seq = rtp.header.sequence_number;
                        fec_tx.on_media_packet(state, &rtp, || {
                            allocated_red = true;
                            seq_shift = seq_shift.wrapping_add(1);
                            media_seq.wrapping_add(1)
                        })
                    });
                if allocated_red && let Some(track) = self.egress.video_packetizer.as_mut() {
                    let _ = track.alloc_sequence();
                }
                match fec_res {
                    Some(Ok(Some(repair))) => self.send_video_repair(now, wall_now, repair),
                    Some(Err(err)) => {
                        if let Some(count) = self.egress.fec_failures.record() {
                            self.diagnostics
                                .push(super::PeerDiagnostic::VideoFecGenerate {
                                    report: yams_diagnostics::DiagnosticReport::capture(&err)
                                        .with_fallback(reason!("webrtc.fec_generate")),
                                    count,
                                });
                        }
                    }
                    Some(Ok(None)) | None => {}
                }
            }
        }
        // All primary packets of this AU are now queued for the driver.
        // Cancelling a partial AU drops its candidate. Optional parity may
        // still take extra batches and cannot confirm a switch on its own.
        if !more
            && sent_media != 0
            && let Some(rid) = frame.keyframe_layer.take()
        {
            self.egress.activate(rid, &self.obs);
        }
        if !more && let Some(fec) = frame.fec.as_mut() {
            for _ in sent_media..RtpEgressTrackEngine::TRANSPORT_BATCH_PACKETS {
                let Some(sender) = self.egress.video_fec_tx.as_mut() else {
                    break;
                };
                let Some(track) = self.egress.video_packetizer.as_mut() else {
                    break;
                };
                let Some(repair) = sender.next_repair(fec, || track.alloc_sequence()) else {
                    break;
                };
                self.send_video_repair(now, wall_now, repair);
            }
            more = fec.has_ready_repairs();
        }
        if more {
            self.egress.pending = Some(frame);
        } else if !dtmf {
            self.obs.on_egress_frame_sent(
                now,
                frame.ingested_at,
                frame.video,
                &self.mux_engine,
                &self.negotiated,
            );
        }
        Ok(())
    }

    fn send_video_repair(
        &mut self,
        now: Instant,
        wall_now: SystemTime,
        mut repair: RtpTrivialPacket,
    ) {
        let repair_len = repair.encoded_len() as u64;
        let sent = self
            .attach_rtp_header_extensions(&mut repair, wall_now)
            .and_then(|()| self.send_rtp_packet(now, &repair, false));
        match sent {
            Ok(true) => {
                if let Some(v) = &self.negotiated.video {
                    self.mux_engine.record_fec_tx(v.ssrc, repair_len);
                }
            }
            Ok(false) => {}
            Err(err) => {
                if let Some(count) = self.egress.fec_failures.record() {
                    self.diagnostics.push(super::PeerDiagnostic::VideoFecSend {
                        report: yams_diagnostics::DiagnosticReport::capture(&err)
                            .with_fallback(reason!("webrtc.fec_send")),
                        count,
                    });
                }
            }
        }
    }

    pub(super) fn attach_rtp_header_extensions(
        &mut self,
        pkt: &mut RtpTrivialPacket,
        wall_now: SystemTime,
    ) -> WebRtcServerResult<()> {
        if self.negotiated.extmap.is_empty() {
            return Ok(());
        }
        let mid = self
            .negotiated
            .video
            .as_ref()
            .filter(|v| {
                v.ssrc == pkt.header.ssrc
                    || v.rtx.is_some_and(|r| r.ssrc == pkt.header.ssrc)
                    || matches!(
                        self.negotiated.video_fec,
                        Some(NegotiatedVideoFec::FlexFec { ssrc, .. }) if ssrc == pkt.header.ssrc
                    )
            })
            .map(|v| v.mid.as_str())
            .or_else(|| {
                self.negotiated
                    .audio
                    .as_ref()
                    .filter(|a| a.ssrc == pkt.header.ssrc)
                    .map(|a| a.mid.as_str())
            });
        let seq = &mut self.egress.outbound_twcc_seq;
        if let Some(extension) = self
            .negotiated
            .extmap
            .outbound_extension(mid, None, false, wall_now, *seq)?
        {
            pkt.header.set_extension(extension);
            if self.negotiated.extmap.transport_wide_cc.is_some() {
                *seq = seq.wrapping_add(1);
            }
        } else {
            pkt.header.clear_extension();
        }
        Ok(())
    }
}
