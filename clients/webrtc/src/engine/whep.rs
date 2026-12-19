//! WHEP depacketization, loss recovery and per-frame delivery.
use std::{collections::VecDeque, time::Instant};

use client_utils::{
    sink::SequencedMediaFrame,
    tap::{TapEvent, TapQosEvent, TapSequencer, TapUnitId, WireTap},
};
use rtp_adapter::engine::RtpIngestOutput;
use rtp_formats::{header::decode_transport_wide_cc, packet::RtpTrivialPacket};
use rtp_session::mux::InboundRtxResult;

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
        for item in out.frames {
            let frame = item.frame;
            let frame_seq = tap_seq.next_frame_seq();
            if T::ENABLED {
                let (units, missing_fragments) = self
                    .lineage
                    .for_frame(item.rtp_timestamp, frame.is_sequence_header());
                tap.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        source: None,
                        frame_seq,
                        units,
                        missing_fragments,
                        is_keyframe: frame.is_video_key_frame(),
                    }),
                );
            }
            events.push_back(WebRtcClientEvent::MediaFrame(Box::new(
                SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame,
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
            if let InboundRtxResult::Recovered {
                original_seq,
                packet,
                ..
            } = self.mux_engine.process_inbound_rtx(
                v.ssrc,
                video.remote_ssrc,
                v.payload_type,
                &rtp_pkt,
                now,
            ) {
                if T::ENABLED {
                    self.tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::RtxRecovered {
                            media_ssrc: packet.header.ssrc,
                            rtx_seq: rtp_pkt.header.sequence_number,
                            recovered_seq: original_seq,
                        }),
                    );
                    video
                        .lineage
                        .record_rtx_repaired_unit(packet.header.timestamp, unit_id);
                }
                let out = video.ingest.push_rtp(now, packet)?;
                video.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
            }
            return Ok(());
        }

        let remote = rtp_pkt.header.ssrc;
        let pt = rtp_pkt.header.payload_type();
        let (local_ssrc, is_video) = if let (Some(v), Some(video)) =
            (&self.negotiated.video, &mut rx.video)
            && pt == v.payload_type
        {
            let local = v.ssrc;
            if video.remote_ssrc != Some(remote) {
                video.remote_ssrc = Some(remote);
                if !self.mux_engine.has_track(remote) {
                    self.mux_engine
                        .add_track(remote, u64::from(v.clock_rate), 2_000_000, None, 1);
                }
                self.request_initial_keyframe(now);
            }
            (local, true)
        } else if let (Some(a), Some(audio)) = (&self.negotiated.audio, &mut rx.audio)
            && pt == a.payload_type
        {
            audio.remote_ssrc = Some(remote);
            (a.ssrc, false)
        } else {
            return Ok(());
        };

        self.mux_engine
            .record_remote_rtp_for_receiver(local_ssrc, &rtp_pkt, now);
        if T::ENABLED
            && let Some(track) = self.media.receive_track(is_video)
        {
            track.lineage.record_primary_packet(
                u64::from(remote),
                rtp_pkt.header.sequence_number,
                rtp_pkt.header.timestamp,
                unit_id,
                now,
                &mut self.tap,
            );
        }

        // Abandoned gaps can release older frames. Deliver those before the
        // packet which exposed the gap to the receiver.
        if is_video && self.mux_engine.has_pending_loss(remote) {
            self.maybe_send_video_nack(now)?;
        }
        if let Some(track) = self.media.receive_track(is_video) {
            let out = track.ingest.push_rtp(now, rtp_pkt)?;
            track.emit(now, out, &mut self.tap, &mut self.tap_seq, &mut self.events);
        }
        Ok(())
    }
}
