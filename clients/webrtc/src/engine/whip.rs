//! WHIP packetization, per-layer timestamp continuity and negotiated RTP extensions.
use std::time::{Instant, SystemTime};

use client_utils::tap::{TapEvent, TapQosEvent, TapUnitId, WireTap};
use codec_common::video::VideoCodecCommon;
use media_core::MediaFrame;
use rtp_formats::{packet::RtpTrivialPacket, payload_types::RtpAudioCodec};
use smallvec::SmallVec;
use webrtc_proto::negotiate::whip_audio_codec;
use yams_diagnostics::{log_failure, reason};

use super::{
    WebRtcClientEngine,
    tracks::{ClientMedia, Publisher, VideoLayer},
};
use crate::errors::WebRtcClientResult;

pub(super) struct PendingFrame {
    fec: Option<rtp_session::fec::VideoFecFrame>,
    video: bool,
    is_keyframe: bool,
    rid: Option<String>,
    sent_any: bool,
    all_sent: bool,
    units: SmallVec<[TapUnitId; 4]>,
}

impl Publisher {
    pub(super) fn rid(&self, ssrc: u32) -> Option<&str> {
        self.layers
            .iter()
            .find(|layer| layer.egress.ssrc() == ssrc)
            .and_then(|layer| layer.rid.as_deref())
    }

    fn cache_config(&mut self, frame: MediaFrame) -> WebRtcClientResult<()> {
        let target = frame.video_layer();
        for layer in &mut self.layers {
            if target.is_none() || layer.rid.is_none() || layer.rid.as_deref() == target {
                layer.egress.cache_config(frame.clone())?;
            }
        }
        Ok(())
    }

    fn select_layer(&mut self, rid: Option<&str>) -> Option<&mut VideoLayer> {
        // A plain track may have a local label that was never put on the wire.
        // With negotiated RIDs, never redirect absent or rejected layers.
        self.layers
            .iter_mut()
            .find(|layer| layer.rid.is_none() || layer.rid.as_deref() == rid)
    }
}

impl WebRtcClientEngine {
    /// Check every declaration and packet, including a track that appears after
    /// probing or alongside video. Generic RTP support does not imply WHIP support.
    pub(crate) fn frame_audio_codec(
        frame: &MediaFrame,
    ) -> WebRtcClientResult<Option<RtpAudioCodec>> {
        let codec = match frame {
            MediaFrame::Metadata { metadata, .. } => metadata.audio_codec,
            MediaFrame::AudioConfig { config, .. } => Some(config.as_ref().into()),
            MediaFrame::Audio { frame_info, .. } => Some(frame_info.codec_id),
            _ => None,
        };
        Ok(codec.map(whip_audio_codec).transpose()?)
    }
}

impl<T: WireTap> WebRtcClientEngine<T> {
    /// Start a WHIP frame and queue at most one batch of protected packets.
    /// Resume unfinished frames with advance_media before accepting new input.
    pub fn push_media_frame(&mut self, now: Instant, frame: MediaFrame) -> WebRtcClientResult<()> {
        let ClientMedia::Publish(tx) = &mut self.media else {
            return Ok(());
        };
        if tx.pending.is_some() {
            return Err(rtp_adapter::errors::RtpAdapterError::PendingSample.into());
        }
        let audio_codec = WebRtcClientEngine::frame_audio_codec(&frame)?;
        if let (Some(track), Some(codec)) = (&self.negotiated.audio, audio_codec) {
            let matches = match &frame {
                MediaFrame::AudioConfig { config, .. } => track.accepts_config(config),
                MediaFrame::Audio { frame_info, .. } => track.accepts_sample(frame_info),
                _ => true,
            };
            if !matches {
                return Err(crate::errors::WebRtcClientError::WhipTracksChanged(
                    codec.into(),
                ));
            }
        }
        // Prime packetizers even before DTLS completes without advancing sequence numbers.
        if matches!(frame, MediaFrame::VideoConfig { .. }) {
            return tx.cache_config(frame);
        }
        if !self.transport.can_send_media() {
            return Ok(());
        }

        let is_keyframe = frame.is_video_key_frame();
        let video = frame.is_video();
        let (rid, has_pending) = match &frame {
            MediaFrame::Video { frame_info, .. } => {
                if let Some(ref v) = self.negotiated.video
                    && frame_info.codec_id != VideoCodecCommon::from(v.codec)
                {
                    return Ok(());
                }
                let Some(layer) = tx.select_layer(frame.video_layer()) else {
                    return Ok(());
                };
                layer.egress.begin_frame(frame)?;
                (layer.rid.clone(), layer.egress.has_pending())
            }
            MediaFrame::Audio { frame_info, .. }
                if audio_codec.is_some_and(|c| {
                    frame_info.codec_id == codec_common::audio::AudioCodecCommon::from(c)
                }) =>
            {
                let Some(audio) = &mut tx.audio else {
                    return Ok(());
                };
                audio.begin_frame(frame)?;
                (None, audio.has_pending())
            }
            MediaFrame::Metadata {
                timestamp_nano,
                metadata,
            } if metadata.dtmf.is_some() => {
                let Some(audio) = &mut tx.audio else {
                    return Ok(());
                };
                audio.begin_dtmf(metadata.dtmf.unwrap(), *timestamp_nano)?;
                (None, audio.has_pending())
            }
            _ => return Ok(()),
        };
        if !has_pending {
            return Ok(());
        }
        tx.pending = Some(PendingFrame {
            fec: self
                .negotiated
                .video
                .as_ref()
                .filter(|_| video && self.negotiated.video_fec.is_some())
                .map(|track| rtp_session::fec::VideoFecFrame::new(track.codec)),
            video,
            is_keyframe,
            rid,
            sent_any: false,
            all_sent: true,
            units: SmallVec::new(),
        });
        self.advance_media(now)
    }

    pub fn has_pending_media(&self) -> bool {
        matches!(&self.media, ClientMedia::Publish(tx) if tx.pending.is_some())
    }

    /// Negotiated `Video` and `Audio` frames completely packetized into SRTP by this WHIP engine.
    pub fn frames_published(&self) -> u64 {
        match &self.media {
            ClientMedia::Publish(tx) => tx.frames_published,
            ClientMedia::Play(_) => 0,
        }
    }

    /// Re-enter the driver after one batch. Packet lineage stays with the
    /// pending frame and is published exactly once, after its final batch.
    pub fn advance_media(&mut self, now: Instant) -> WebRtcClientResult<()> {
        // A new ICE route can be pending while SRTP remains established.
        // Keep the accepted AU and its packetizer cursor until nomination.
        if !self.transport.can_send_media_at(now) {
            return Ok(());
        }
        let ClientMedia::Publish(tx) = &mut self.media else {
            return Ok(());
        };
        let Some(mut frame) = tx.pending.take() else {
            return Ok(());
        };
        let rid = frame.rid.as_deref();
        // Use the negotiated wire MTU here, since raw RTP lengths exclude
        // the MID / RID extensions and the SRTP authentication tag.
        const BATCH_BYTES: usize = 64 * 1024;
        let max_packets = (BATCH_BYTES / self.mtu).clamp(
            1,
            rtp_adapter::RtpEgressTrackEngine::TRANSPORT_BATCH_PACKETS,
        );
        let track = self.outbound_track(frame.video, rid);
        let batch = match track.take_batch(max_packets, BATCH_BYTES) {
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
        if let Some(sample) = batch.clock
            && let ClientMedia::Publish(tx) = &mut self.media
        {
            let clock = tx.timeline.sample(now, sample.pts_ns, sample.rtp_timestamp);
            self.mux_engine.set_sender_clock(sample.ssrc, clock);
        }
        let wall_now = self.clock_anchor.wall_at(now);
        let mut seq_shift = 0u16;
        for mut packet in packets {
            if frame.video && seq_shift != 0 {
                packet.header.sequence_number =
                    packet.header.sequence_number.wrapping_add(seq_shift);
            }
            if !frame.video
                && !dtmf
                && let ClientMedia::Publish(tx) = &mut self.media
                && let Some(red) = tx.audio_red_tx.as_mut()
            {
                let before = red.stats().fec_bytes_tx;
                match red.wrap(&packet) {
                    Ok(wrapped) => {
                        packet = wrapped;
                        let added = red.stats().fec_bytes_tx.saturating_sub(before);
                        if added > 0
                            && let Some(a) = &self.negotiated.audio
                        {
                            self.mux_engine.record_fec_tx(a.ssrc, added);
                        }
                    }
                    Err(err) => {
                        if let Some(count) = tx.fec_failures.record_at(now) {
                            log_failure!(
                                WARN,
                                "webrtc.whip.audio_red",
                                &err,
                                reason!("webrtc.fec_wrap"),
                                "failed to wrap outbound WHIP audio RED packet",
                                count = count
                            );
                        }
                    }
                }
            }
            let result = self
                .attach_rtp_header_extensions(&mut packet, wall_now, rid, false)
                .and_then(|()| {
                    let red = if frame.video
                        && let ClientMedia::Publish(tx) = &mut self.media
                        && let Some(sender) = tx
                            .select_layer(rid)
                            .and_then(|layer| layer.video_fec_tx.as_ref())
                    {
                        sender.wrap_media(&packet)?
                    } else {
                        None
                    };
                    self.send_rtp_packet(now, red.as_ref().unwrap_or(&packet), true, false)
                });
            match result {
                Ok((sent, maybe_id)) => {
                    frame.sent_any |= sent;
                    frame.all_sent &= sent;
                    if !dtmf && let Some(id) = maybe_id {
                        frame.units.push(id);
                    }
                    if sent && frame.video {
                        let mut allocated_red = false;
                        let fec_res = if let ClientMedia::Publish(tx) = &mut self.media {
                            tx.select_layer(rid)
                                .and_then(|layer| layer.video_fec_tx.as_mut())
                                .zip(frame.fec.as_mut())
                                .map(|(fec_tx, state)| {
                                    let media_seq = packet.header.sequence_number;
                                    fec_tx.on_media_packet(state, &packet, || {
                                        allocated_red = true;
                                        seq_shift = seq_shift.wrapping_add(1);
                                        media_seq.wrapping_add(1)
                                    })
                                })
                        } else {
                            None
                        };
                        if allocated_red
                            && let ClientMedia::Publish(tx) = &mut self.media
                            && let Some(layer) = tx.select_layer(rid)
                        {
                            let _ = layer.egress.alloc_sequence();
                        }
                        match fec_res {
                            Some(Ok(Some(repair))) => {
                                self.send_video_repair(now, wall_now, rid, repair)
                            }
                            Some(Err(err)) => {
                                if let ClientMedia::Publish(tx) = &mut self.media
                                    && let Some(count) = tx.fec_failures.record_at(now)
                                {
                                    log_failure!(
                                        WARN,
                                        "webrtc.whip.video_fec_gen",
                                        &err,
                                        reason!("webrtc.fec_generate"),
                                        "failed to generate outbound WHIP video FEC repair packet",
                                        count = count
                                    );
                                }
                            }
                            Some(Ok(None)) | None => {}
                        }
                    }
                }
                Err(err) => {
                    self.outbound_track(frame.video, rid).cancel_pending();
                    return Err(err);
                }
            }
        }
        if !more && let Some(fec) = frame.fec.as_mut() {
            for _ in sent_media..max_packets {
                let ClientMedia::Publish(tx) = &mut self.media else {
                    break;
                };
                let Some(layer) = tx.select_layer(rid) else {
                    break;
                };
                let Some(sender) = layer.video_fec_tx.as_mut() else {
                    break;
                };
                let Some(repair) = sender.next_repair(fec, || layer.egress.alloc_sequence()) else {
                    break;
                };
                self.send_video_repair(now, wall_now, rid, repair);
            }
            more = fec.has_ready_repairs();
        }
        if more {
            if let ClientMedia::Publish(tx) = &mut self.media {
                tx.pending = Some(frame);
            }
        } else if !dtmf {
            if frame.sent_any
                && frame.all_sent
                && let ClientMedia::Publish(tx) = &mut self.media
            {
                tx.frames_published = tx.frames_published.saturating_add(1);
                self.packetized.video |= frame.video;
                self.packetized.audio |= !frame.video;
            }
            if T::ENABLED && !frame.units.is_empty() {
                let frame_seq = self.tap_seq.next_frame_seq();
                self.tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        source: None,
                        frame_seq,
                        units: frame.units,
                        missing_fragments: 0,
                        is_keyframe: frame.is_keyframe,
                    }),
                );
            }
        }
        Ok(())
    }

    fn send_video_repair(
        &mut self,
        now: Instant,
        wall_now: SystemTime,
        rid: Option<&str>,
        mut repair: RtpTrivialPacket,
    ) {
        let repair_len = repair.encoded_len() as u64;
        let send_res = self
            .attach_rtp_header_extensions(&mut repair, wall_now, rid, false)
            .and_then(|()| self.send_rtp_packet(now, &repair, false, false));
        match send_res {
            Ok((true, _)) => {
                let primary = self.outbound_track(true, rid).ssrc();
                self.mux_engine.record_fec_tx(primary, repair_len);
            }
            Ok((false, _)) => {}
            Err(err) => {
                if let ClientMedia::Publish(tx) = &mut self.media
                    && let Some(count) = tx.fec_failures.record_at(now)
                {
                    log_failure!(
                        WARN,
                        "webrtc.whip.video_fec_send",
                        &err,
                        reason!("webrtc.fec_send"),
                        "failed to send outbound WHIP video FEC repair packet",
                        count = count
                    );
                }
            }
        }
    }

    fn outbound_track(
        &mut self,
        video: bool,
        rid: Option<&str>,
    ) -> &mut rtp_adapter::RtpEgressTrackEngine {
        let ClientMedia::Publish(tx) = &mut self.media else {
            unreachable!("WHIP track selected")
        };
        if video {
            &mut tx.select_layer(rid).expect("selected WHIP layer").egress
        } else {
            tx.audio.as_mut().expect("selected WHIP audio")
        }
    }

    pub(super) fn attach_rtp_header_extensions(
        &mut self,
        pkt: &mut RtpTrivialPacket,
        wall_now: SystemTime,
        rid: Option<&str>,
        is_rtx: bool,
    ) -> WebRtcClientResult<()> {
        if self.negotiated.extmap.is_empty() {
            return Ok(());
        }
        let ClientMedia::Publish(tx) = &mut self.media else {
            return Ok(());
        };
        let video = tx.layers.iter().any(|l| {
            l.egress.ssrc() == pkt.header.ssrc
                || l.rtx_ssrc == Some(pkt.header.ssrc)
                || l.fec_ssrc == Some(pkt.header.ssrc)
        });
        let mid = if video {
            self.negotiated.video.as_ref().map(|v| v.mid.as_str())
        } else {
            self.negotiated.audio.as_ref().map(|a| a.mid.as_str())
        };
        let seq = &mut tx.twcc_seq;
        if let Some(extension) = self
            .negotiated
            .extmap
            .outbound_extension(mid, rid, is_rtx, wall_now, *seq)?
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
