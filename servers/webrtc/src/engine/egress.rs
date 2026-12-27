//! WHEP packetization, layer switching and per-packet header extensions.
use std::time::{Instant, SystemTime};
use webrtc_signaling::WebRtcSelectLayerResponse;
use yams_diagnostics::{FailureCount, log_failure, reason};

use codec_common::video::VideoCodecCommon;
use rtp_adapter::{RtpEgressTrackEngine, sdp::RtpTrackSpec};
use rtp_formats::{
    codec::telephone_event::RtpDtmfPacketizer, header::PayloadType, packet::RtpTrivialPacket,
};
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
    is_video: bool,
    video: Option<CodedVideoTiming>,
}

#[derive(Default)]
pub(super) struct WhepEgress {
    pending: Option<PendingEgress>,
    outbound_twcc_seq: u16,
    video_packetizer: Option<RtpEgressTrackEngine>,
    audio_packetizer: Option<RtpEgressTrackEngine>,
    video_fec_tx: Option<VideoFecSender>,
    audio_red_tx: Option<AudioRedSender>,
    fec_failures: FailureCount,
    audio_dtmf: Option<RtpDtmfPacketizer>,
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
                RtpTrackSpec::negotiated(v.codec, v.payload_type, v.clock_rate, v.fmtp.as_deref())?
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
                    let pt = PayloadType::try_from(payload_type)
                        .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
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
                    let red_pt = PayloadType::try_from(red_pt)
                        .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
                    let ulpfec_pt = PayloadType::try_from(ulpfec_pt)
                        .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
                    Some(VideoFecSender::new(
                        VideoFecMode::RedUlpFec { red_pt, ulpfec_pt },
                        DEFAULT_VIDEO_FEC_GROUP,
                    ))
                }
                None => None,
            };
            (egress.available_layers, egress.target_layer) = initial_layers;
            if !egress.available_layers.is_empty() {
                egress.observe_layers(obs, false);
            }
        }
        if let Some(a) = &negotiated.audio {
            let red_overhead = if negotiated.audio_fec.is_some() {
                AUDIO_RED_OVERHEAD
            } else {
                0
            };
            egress.audio_packetizer = Some(
                RtpTrackSpec::negotiated(a.codec, a.payload_type, a.clock_rate, a.fmtp.as_deref())?
                    .packetizer(
                        a.ssrc,
                        negotiated.extmap.packetizer_mtu(
                            WEBRTC_MTU.saturating_sub(red_overhead),
                            &a.mid,
                            None,
                            false,
                        )?,
                    )?,
            );
            egress.audio_red_tx = if let Some(af) = negotiated.audio_fec {
                let pt = PayloadType::try_from(af.red_pt)
                    .map_err(webrtc_proto::errors::WebRtcProtoError::from)?;
                let red_mtu = negotiated
                    .extmap
                    .packetizer_mtu(WEBRTC_MTU, &a.mid, None, false)?;
                Some(AudioRedSender::new(pt, red_mtu, 1))
            } else {
                None
            };
            egress.audio_dtmf = a.telephone_event.and_then(|te| {
                Some(RtpDtmfPacketizer::new(
                    a.ssrc,
                    te.payload_type.try_into().ok()?,
                    utils::random::random_u16(),
                ))
            });
        }
        Ok(egress)
    }

    /// Keep any codec configuration delivered by StreamCenter while the offer
    /// was pending, but discard packetizers and layer state for rejected tracks.
    pub(super) fn retain_accepted(
        &mut self,
        negotiated: &NegotiatedSession,
        obs: &WebRtcSessionObs,
    ) {
        if self.pending.as_ref().is_some_and(|frame| {
            if frame.is_video {
                negotiated.video.is_none()
            } else {
                negotiated.audio.is_none()
            }
        }) {
            self.pending = None;
        }
        if negotiated.video.is_none() {
            self.video_packetizer = None;
            self.video_fec_tx = None;
            self.available_layers.clear();
            self.active_layer = None;
            self.target_layer = None;
            self.layer_switches = 0;
            self.observe_layers(obs, false);
        } else if negotiated.video_fec.is_none() {
            self.video_fec_tx = None;
        }
        if negotiated.audio.is_none() {
            self.audio_packetizer = None;
            self.audio_red_tx = None;
            self.audio_dtmf = None;
        } else {
            if negotiated.audio_fec.is_none() {
                self.audio_red_tx = None;
            }
            if negotiated
                .audio
                .as_ref()
                .is_none_or(|a| a.telephone_event.is_none())
            {
                self.audio_dtmf = None;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn has_extension_tx(&self) -> (bool, bool, bool) {
        (
            self.video_fec_tx.is_some(),
            self.audio_red_tx.is_some(),
            self.audio_dtmf.is_some(),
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

    fn activate(&mut self, rid: &str, obs: &WebRtcSessionObs) {
        if self.active_layer.as_deref() == Some(rid) {
            return;
        }
        let switched = self.active_layer.is_some();
        if switched {
            self.layer_switches += 1;
        }
        self.active_layer = Some(rid.to_owned());
        if !self.available_layers.iter().any(|l| l == rid) {
            self.available_layers.push(rid.to_owned());
        }

        self.observe_layers(obs, switched);
    }
}

impl WebRtcPeerEngine {
    /// The subscription can still carry video after a WHEP answer rejected it.
    pub(crate) fn has_whep_video(&self) -> bool {
        self.egress.video_packetizer.is_some()
    }

    /// Apply a Simulcast layer-selection outcome reported by `StreamCenter`.
    pub fn apply_selected_layer_result(
        &mut self,
        res: &LayerSelectionResult,
    ) -> WebRtcSelectLayerResponse {
        if self.has_whep_video() {
            self.egress.available_layers = res.available_layers.clone();
            if let Some(ref active) = res.active_layer {
                self.egress.active_layer = Some(active.clone());
            }
            self.egress.target_layer = res.target_layer.clone();
            self.egress.observe_layers(&self.obs, false);
        }
        WebRtcSelectLayerResponse {
            active_layer: self.egress.active_layer.clone(),
            target_layer: self.egress.target_layer.clone(),
            available_layers: self.egress.available_layers.clone(),
            switch_count: self.egress.layer_switches,
        }
    }

    /// Start a frame and queue at most one batch of protected packets.
    /// While `has_pending_egress` holds, resume with `advance_egress` before
    /// accepting another frame, including sequence headers.
    pub fn push_egress_frame(&mut self, now: Instant, frame: MediaFrame) -> WebRtcServerResult<()> {
        if self.has_pending_egress() {
            return Err(rtp_adapter::errors::RtpAdapterError::PendingSample.into());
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
            if frame.video_codec_id() != Some(expected) {
                return Ok(());
            }
            if frame.is_video_key_frame()
                && let Some(rid) = frame.video_layer()
            {
                self.egress.activate(rid, &self.obs);
            }
        } else if let Some(track) = &self.negotiated.audio {
            let expected = codec_common::audio::AudioCodecCommon::from(track.codec);
            match &frame {
                MediaFrame::AudioConfig { config, .. } => {
                    return check_whep_audio(config.as_ref().into());
                }
                MediaFrame::Audio { frame_info, .. } => {
                    check_whep_audio(frame_info.codec_id)?;
                    if frame_info.codec_id != expected {
                        return Ok(());
                    }
                }
                MediaFrame::Metadata {
                    timestamp_nano,
                    metadata,
                } if metadata.dtmf.is_some() => {
                    if !self.transport.can_send_media() {
                        return Ok(());
                    }
                    let dtmf = metadata.dtmf.unwrap();
                    let (Some(dtmf_pktzr), Some(audio)) = (
                        self.egress.audio_dtmf.as_mut(),
                        self.egress.audio_packetizer.as_mut(),
                    ) else {
                        return Ok(());
                    };
                    let start_ts = (*timestamp_nano as u128 * u128::from(dtmf.clock_rate)
                        / 1_000_000_000) as u32;
                    let total = dtmf.duration_ticks.min(u32::from(u16::MAX)) as u16;
                    let step = (dtmf.clock_rate / 50).max(1).min(u32::from(u16::MAX)) as u16;
                    let mut packets = dtmf_pktzr.packetize_tone(
                        start_ts,
                        dtmf.event,
                        dtmf.volume_dbm0.min(63),
                        total.max(step),
                        step,
                    )?;
                    // RFC 4733 §2.5 / SRTP: DTMF shares the audio SSRC sequence space.
                    for rtp in &mut packets {
                        rtp.header.sequence_number = audio.alloc_sequence();
                    }
                    let wall_now = self.clock_anchor.wall_at(now);
                    for mut rtp in packets {
                        self.attach_rtp_header_extensions(&mut rtp, wall_now)?;
                        self.send_rtp_packet(now, &rtp, true)?;
                    }
                    return Ok(());
                }
                _ => return Ok(()),
            }
        } else {
            return Ok(());
        }
        if !self.transport.can_send_media() {
            return Ok(());
        }

        let ingested_at = frame.ingested_at();
        let is_video = frame.is_video() && !frame.is_sequence_header();
        let video = frame.coded_video_timing();

        let Some(packetizer) = self.egress.track(is_video) else {
            return Ok(());
        };
        packetizer.begin_frame(frame)?;
        if !packetizer.has_pending() {
            return Ok(());
        }
        self.egress.pending = Some(PendingEgress {
            ingested_at,
            is_video,
            video,
        });
        self.advance_egress(now)
    }

    pub fn has_pending_egress(&self) -> bool {
        self.egress.pending.is_some()
    }

    /// Advance at most one transport batch. The session polls control, reads,
    /// timers and cancellation before resuming the next part of a large frame.
    pub fn advance_egress(&mut self, now: Instant) -> WebRtcServerResult<()> {
        let Some(frame) = self.egress.pending.take() else {
            return Ok(());
        };
        let Some(track) = self.egress.track(frame.is_video) else {
            return Ok(());
        };
        if !self.transport.can_send_media() {
            track.cancel_pending();
            return Ok(());
        }
        let packets = match track.take_transport_batch() {
            Ok(packets) => packets,
            Err(error) => {
                track.cancel_pending();
                return Err(error.into());
            }
        };
        let more = track.has_pending();
        let wall_now = self.clock_anchor.wall_at(now);
        let mut seq_shift = 0u16;
        for mut rtp in packets {
            if frame.is_video && seq_shift != 0 {
                rtp.header.sequence_number = rtp.header.sequence_number.wrapping_add(seq_shift);
            }
            if !frame.is_video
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
                            log_failure!(
                                WARN,
                                "webrtc.egress.audio_red",
                                &err,
                                reason!("webrtc.fec_wrap"),
                                "failed to wrap outbound audio RED packet",
                                count = count
                            );
                        }
                    }
                }
            }
            if let Err(err) = self
                .attach_rtp_header_extensions(&mut rtp, wall_now)
                .and_then(|()| self.send_rtp_packet(now, &rtp, true))
            {
                if let Some(track) = self.egress.track(frame.is_video) {
                    track.cancel_pending();
                }
                return Err(err);
            }
            if frame.is_video {
                let mut allocated_red = false;
                let fec_res = self.egress.video_fec_tx.as_mut().map(|fec_tx| {
                    let media_seq = rtp.header.sequence_number;
                    fec_tx.on_media_packet(&rtp, || {
                        allocated_red = true;
                        seq_shift = seq_shift.wrapping_add(1);
                        media_seq.wrapping_add(1)
                    })
                });
                if allocated_red && let Some(track) = self.egress.video_packetizer.as_mut() {
                    let _ = track.alloc_sequence();
                }
                match fec_res {
                    Some(Ok(Some(mut repair))) => {
                        let repair_len = repair.encoded_len() as u64;
                        let sent = self
                            .attach_rtp_header_extensions(&mut repair, wall_now)
                            .and_then(|()| self.send_rtp_packet(now, &repair, false));
                        match sent {
                            Ok(()) => {
                                if let Some(v) = &self.negotiated.video {
                                    self.mux_engine.record_fec_tx(v.ssrc, repair_len);
                                }
                            }
                            Err(err) => {
                                if let Some(count) = self.egress.fec_failures.record() {
                                    log_failure!(
                                        WARN,
                                        "webrtc.egress.video_fec_send",
                                        &err,
                                        reason!("webrtc.fec_send"),
                                        "failed to send outbound video FEC repair packet",
                                        count = count
                                    );
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        if let Some(count) = self.egress.fec_failures.record() {
                            log_failure!(
                                WARN,
                                "webrtc.egress.video_fec_gen",
                                &err,
                                reason!("webrtc.fec_generate"),
                                "failed to generate outbound video FEC repair packet",
                                count = count
                            );
                        }
                    }
                    Some(Ok(None)) | None => {}
                }
            }
        }
        if more {
            self.egress.pending = Some(frame);
        } else {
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
