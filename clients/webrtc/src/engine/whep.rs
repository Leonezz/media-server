//! WHEP depacketization, loss recovery and per-frame delivery.
use std::{collections::VecDeque, time::Instant};

use client_utils::{
    rtp::frame_lineage,
    sink::SequencedMediaFrame,
    tap::{TapEvent, TapQosEvent, TapRtxSkip, TapSequencer, TapUnitId, WireTap},
};
use rtp_adapter::engine::RtpIngestOutput;
use rtp_formats::{header::decode_transport_wide_cc, packet::RtpTrivialPacket};
use rtp_session::mux::InboundRtxResult;
use webrtc_proto::negotiate::NegotiatedVideoFec;
use yams_diagnostics::{Diagnostic, log_failure};

use super::{
    WebRtcClientEngine, WebRtcClientEvent,
    tracks::{ClientMedia, RecvTrack},
};
use crate::errors::WebRtcClientResult;

impl RecvTrack {
    pub(super) fn emit<T: WireTap>(
        &mut self,
        now: Instant,
        out: RtpIngestOutput,
        tap: &mut T,
        tap_seq: &mut TapSequencer,
        events: &mut VecDeque<WebRtcClientEvent>,
    ) {
        yams_diagnostics::log_samples!(out.diagnostics);
        for item in out.frames {
            let frame_seq = tap_seq.next_frame_seq();
            frame_lineage(now, frame_seq, &item, tap);
            let frame = item.frame;
            events.push_back(WebRtcClientEvent::MediaFrame(Box::new(
                SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame,
                },
            )));
        }
        for ev in out.dtmf_events {
            let frame_seq = tap_seq.next_frame_seq();
            events.push_back(WebRtcClientEvent::MediaFrame(Box::new(
                SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame: rtp_adapter::engine::RtpIngestTrackEngine::dtmf_event_to_frame(
                        ev.event,
                        ev.timestamp_nano,
                    ),
                },
            )));
        }
    }
}

impl<T: WireTap> WebRtcClientEngine<T> {
    pub(super) fn media_deadline(&self) -> Option<Instant> {
        let ClientMedia::Play(rx) = &self.media else {
            return None;
        };
        rx.video
            .iter()
            .chain(&rx.audio)
            .filter_map(|track| track.ingest.poll_timeout())
            .min()
    }

    pub(super) fn poll_watchdogs(&mut self, now: Instant) -> WebRtcClientResult<()> {
        let ClientMedia::Play(rx) = &mut self.media else {
            return Ok(());
        };
        for track in rx.video.iter_mut().chain(&mut rx.audio) {
            if track
                .ingest
                .poll_timeout()
                .is_some_and(|deadline| now >= deadline)
            {
                let out = track.ingest.poll_watchdog(now)?;
                track.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
            }
        }
        Ok(())
    }

    pub(super) fn request_initial_keyframe(&mut self, now: Instant) {
        if self.can_send_media()
            && let ClientMedia::Play(rx) = &mut self.media
            && rx
                .video
                .as_ref()
                .and_then(|track| track.remote_ssrc)
                .is_some()
            && !rx.initial_pli_sent
        {
            rx.initial_pli_sent = true;
            if let Err(error) = self.request_keyframe(now) {
                yams_diagnostics::log_failure!(
                    DEBUG,
                    "whep.initial_pli",
                    &error,
                    yams_diagnostics::reason!("webrtc.pli"),
                    "Initial keyframe request failed"
                );
            }
        }
    }

    pub(super) fn handle_incoming_whep_rtp(
        &mut self,
        now: Instant,
        rtp_pkt: RtpTrivialPacket,
        is_rtx: bool,
        unit_id: TapUnitId,
    ) -> WebRtcClientResult<()> {
        let ClientMedia::Play(rx) = &mut self.media else {
            return Ok(());
        };
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc
            && let Some(ext) = rtp_pkt.header.extension()
            && let Ok(entries) = ext.parse_entries()
            && let Some(entry) = entries.iter().find(|e| e.id == twcc_id)
            && let Some(twcc_seq) = decode_transport_wide_cc(&entry.payload)
        {
            rx.twcc.on_packet(twcc_seq, now);
        }

        if is_rtx {
            let (Some(v), Some(video)) = (&self.negotiated.video, &mut rx.video) else {
                return Ok(());
            };
            let result = self.mux_engine.process_inbound_rtx(
                v.ssrc,
                video.remote_ssrc,
                v.payload_type,
                &rtp_pkt,
                now,
            );
            let rtx_ssrc = rtp_pkt.header.ssrc;
            let rtx_seq = rtp_pkt.header.sequence_number;
            match result {
                InboundRtxResult::Recovered {
                    original_seq,
                    repaired_gap,
                    packet,
                } => {
                    let out = video.lineage.push_rtp_with(
                        now,
                        Some(unit_id),
                        packet,
                        &mut video.ingest,
                        &mut self.tap,
                        |tap, source| {
                            tap.on_event(
                                now,
                                TapEvent::Qos(TapQosEvent::RtxRecovered {
                                    source,
                                    rtx_ssrc,
                                    rtx_seq,
                                    recovered_seq: original_seq,
                                    repaired_gap,
                                }),
                            );
                        },
                    )?;
                    video.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
                }
                InboundRtxResult::PaddingProbe | InboundRtxResult::Malformed => {
                    if T::ENABLED {
                        self.tap.on_event(
                            now,
                            TapEvent::Qos(TapQosEvent::RtxSkipped {
                                source: video.lineage.source(unit_id, video.remote_ssrc),
                                rtx_ssrc,
                                rtx_seq,
                                reason: if matches!(result, InboundRtxResult::PaddingProbe) {
                                    TapRtxSkip::PaddingProbe
                                } else {
                                    TapRtxSkip::Malformed
                                },
                            }),
                        );
                    }
                }
            }
            return Ok(());
        }

        let pt = rtp_pkt.header.payload_type();

        // Handle inbound FlexFEC-03 parity packets.
        if let Some(NegotiatedVideoFec::FlexFec { payload_type, .. }) = self.negotiated.video_fec
            && pt == payload_type
            && let (Some(v), Some(video)) = (&self.negotiated.video, &mut rx.video)
            && let Some(fec_rx) = video.fec_rx.as_mut()
        {
            match fec_rx.on_flexfec_packet(&rtp_pkt) {
                Ok(recovered) => {
                    self.mux_engine
                        .record_fec_packet_rx(v.ssrc, 1, rtp_pkt.encoded_len() as u64);
                    for rec in recovered {
                        self.mux_engine.mark_fec_repaired(
                            v.ssrc,
                            rec.header.ssrc,
                            rec.header.sequence_number,
                        );
                        let out = video.lineage.push_rtp(
                            now,
                            None,
                            rec,
                            &mut video.ingest,
                            &mut self.tap,
                        )?;
                        video.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
                    }
                }
                Err(error) => {
                    if let Some(count) = rx.fec_failures.record_at(now) {
                        log_failure!(
                            WARN,
                            "whep.fec",
                            &error,
                            error.diagnostic_or("rtp.fec_packet"),
                            "WHEP dropped malformed FlexFEC packet",
                            ssrc = rtp_pkt.header.ssrc,
                            pt = pt,
                            sequence = rtp_pkt.header.sequence_number,
                            count = count
                        );
                    }
                }
            }
            return Ok(());
        }

        // Handle inbound video RED/ULPFEC encapsulation.
        let mut video_recovered = Vec::new();
        let rtp_pkt = if let Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) =
            self.negotiated.video_fec
            && pt == red_pt
            && let (Some(v), Some(video)) = (&self.negotiated.video, &mut rx.video)
            && let Some(fec_rx) = video.fec_rx.as_mut()
        {
            let before = fec_rx.stats();
            let (primary, recovered) = match fec_rx.on_red_packet(&rtp_pkt, Some(ulpfec_pt)) {
                Ok(out) => out,
                Err(error) => {
                    if let Some(count) = rx.fec_failures.record_at(now) {
                        log_failure!(
                            WARN,
                            "whep.fec",
                            &error,
                            error.diagnostic_or("rtp.fec_packet"),
                            "WHEP dropped malformed video RED/ULPFEC packet",
                            ssrc = rtp_pkt.header.ssrc,
                            pt = pt,
                            sequence = rtp_pkt.header.sequence_number,
                            count = count
                        );
                    }
                    return Ok(());
                }
            };
            let after = fec_rx.stats();
            let pkt_delta = after.fec_packets_rx.saturating_sub(before.fec_packets_rx);
            let byte_delta = after.fec_bytes_rx.saturating_sub(before.fec_bytes_rx);
            if pkt_delta > 0 {
                self.mux_engine
                    .record_fec_packet_rx(v.ssrc, pkt_delta, byte_delta);
            }
            video_recovered = recovered;
            let Some(primary) = primary else {
                for rec in video_recovered {
                    self.mux_engine.mark_fec_repaired(
                        v.ssrc,
                        rec.header.ssrc,
                        rec.header.sequence_number,
                    );
                    let out =
                        video
                            .lineage
                            .push_rtp(now, None, rec, &mut video.ingest, &mut self.tap)?;
                    video.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
                }
                return Ok(());
            };
            primary
        } else {
            rtp_pkt
        };

        // Handle inbound audio/red redundancy.
        if let Some(af) = self.negotiated.audio_fec
            && rtp_pkt.header.payload_type() == af.red_pt
            && let (Some(a), Some(audio)) = (&self.negotiated.audio, &mut rx.audio)
            && let Some(fec_rx) = audio.fec_rx.as_mut()
        {
            let before = fec_rx.stats();
            let (primary, recovered) = match fec_rx.on_red_packet(&rtp_pkt, None) {
                Ok(out) => out,
                Err(error) => {
                    if let Some(count) = rx.fec_failures.record_at(now) {
                        log_failure!(
                            WARN,
                            "whep.fec",
                            &error,
                            error.diagnostic_or("rtp.fec_packet"),
                            "WHEP dropped malformed audio RED packet",
                            ssrc = rtp_pkt.header.ssrc,
                            pt = rtp_pkt.header.payload_type(),
                            sequence = rtp_pkt.header.sequence_number,
                            count = count
                        );
                    }
                    return Ok(());
                }
            };
            let after = fec_rx.stats();
            let pkt_delta = after.fec_packets_rx.saturating_sub(before.fec_packets_rx);
            let byte_delta = after.fec_bytes_rx.saturating_sub(before.fec_bytes_rx);
            if pkt_delta > 0 {
                self.mux_engine
                    .record_fec_packet_rx(a.ssrc, pkt_delta, byte_delta);
            }
            if !recovered.is_empty() {
                self.mux_engine
                    .record_fec_repaired(a.ssrc, recovered.len() as u64);
            }
            for rec in recovered {
                // This audio-only RED receiver has no parity input. Each
                // redundant block is carried verbatim by this datagram.
                let out = audio.lineage.push_rtp(
                    now,
                    Some(unit_id),
                    rec,
                    &mut audio.ingest,
                    &mut self.tap,
                )?;
                audio.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
            }
            if let Some(prim) = primary {
                audio.remote_ssrc = Some(prim.header.ssrc);
                self.mux_engine
                    .record_remote_rtp_for_receiver(a.ssrc, &prim, now);
                let out = audio.lineage.push_rtp(
                    now,
                    Some(unit_id),
                    prim,
                    &mut audio.ingest,
                    &mut self.tap,
                )?;
                audio.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
            }
            return Ok(());
        }

        let remote = rtp_pkt.header.ssrc;
        let pt = rtp_pkt.header.payload_type();
        let (local_ssrc, is_video, need_keyframe) = if let (Some(v), Some(video)) =
            (&self.negotiated.video, &mut rx.video)
            && pt == v.payload_type
        {
            let local = v.ssrc;
            let need_keyframe = if video.remote_ssrc != Some(remote) {
                video.remote_ssrc = Some(remote);
                if !self.mux_engine.has_track(remote) {
                    self.mux_engine
                        .add_track(remote, u64::from(v.clock_rate), 2_000_000, None, 1);
                    if self.negotiated.video_fec.is_some() {
                        self.mux_engine
                            .set_nack_holdoff(remote, std::time::Duration::from_millis(15));
                    }
                }
                true
            } else {
                false
            };
            if let Some(fec_rx) = video.fec_rx.as_mut() {
                video_recovered.extend(fec_rx.on_media_packet(&rtp_pkt));
            }
            (local, true, need_keyframe)
        } else if let (Some(a), Some(audio)) = (&self.negotiated.audio, &mut rx.audio)
            && (pt == a.payload_type || audio.ingest.telephone_event_pt() == Some(pt))
        {
            if pt == a.payload_type {
                audio.remote_ssrc = Some(remote);
            }
            (a.ssrc, false, false)
        } else {
            return Ok(());
        };
        if need_keyframe {
            self.request_initial_keyframe(now);
        }

        self.mux_engine
            .record_remote_rtp_for_receiver(local_ssrc, &rtp_pkt, now);
        // Abandoned gaps can release older frames. Deliver those before the
        // packet which exposed the gap to the receiver.
        if is_video && self.mux_engine.has_pending_loss(remote) {
            self.maybe_send_video_nack(now)?;
        }
        if let Some(track) = self.media.receive_track(is_video) {
            for rec in video_recovered {
                self.mux_engine.mark_fec_repaired(
                    local_ssrc,
                    rec.header.ssrc,
                    rec.header.sequence_number,
                );
                let out =
                    track
                        .lineage
                        .push_rtp(now, None, rec, &mut track.ingest, &mut self.tap)?;
                track.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
            }
            let out = track.lineage.push_rtp(
                now,
                Some(unit_id),
                rtp_pkt,
                &mut track.ingest,
                &mut self.tap,
            )?;
            track.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
        }
        Ok(())
    }
}
