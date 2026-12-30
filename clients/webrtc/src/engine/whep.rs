//! WHEP depacketization, loss recovery and per-frame delivery.
use std::{collections::VecDeque, time::Instant};

use client_utils::{
    rtp::{RtpInput, frame_lineage},
    sink::SequencedMediaFrame,
    tap::{TapEvent, TapQosEvent, TapRtpSource, TapRtxSkip, TapSequencer, TapUnitId, WireTap},
};
use rtp_adapter::{
    RtpIngestOutput,
    engine::RtpAdmission,
    errors::RtpAdapterResult,
    opus_red::{AudioRedError, AudioStart, receive_opus_red},
};
use rtp_formats::{
    codec::{
        flexfec::FlexFecPacket,
        rtx::{RtxUnwrapOutcome, unwrap_rtx_packet},
    },
    packet::{RtpTrivialPacket, sequencer::RepairSlot},
};
use rtp_session::{
    fec::{PreparedRed, ordered_with_primary},
    mux::{InboundRtxResult, RtpMuxedEngine},
};
use webrtc_proto::negotiate::{ClientNegotiatedSession, NegotiatedVideoFec};
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, log_failure};

use super::{
    WebRtcClientEngine, WebRtcClientEvent,
    tracks::{ClientMedia, FEC_NACK_HOLDOFF, Receiver, RecvTrack, VIDEO_GAP_WAIT},
};
use crate::errors::WebRtcClientResult;

/// A deferred probe keeps its own wire identity. A reconstructed packet
/// without one observed wire unit must never borrow the triggering unit.
fn probe_unit(packet: &RtpTrivialPacket) -> Option<TapUnitId> {
    match packet.header.origins.units() {
        [unit] => Some(TapUnitId(*unit)),
        _ => None,
    }
}

impl Receiver {
    /// Resolve the BUNDLE source before it can update any per-SSRC state.
    /// A missing MID is permitted, a conflicting MID is never a fallback.
    fn accepts_source(
        &self,
        session: &ClientNegotiatedSession,
        now: Instant,
        packet: &RtpTrivialPacket,
        mid: Option<&[u8]>,
        is_rtx: bool,
    ) -> bool {
        let ssrc = packet.header.ssrc;
        let pt = packet.header.payload_type();
        let audio = session.audio.as_ref();
        let video = session.video.as_ref();
        let rtx = video.and_then(|v| v.rtx);
        let repair = rtx.and_then(|r| r.remote_ssrc).or(self.learned_rtx);
        let (flex_pt, flex_ssrc) = match session.video_fec {
            Some(NegotiatedVideoFec::FlexFec {
                payload_type,
                remote_ssrc,
                ..
            }) => (Some(payload_type), remote_ssrc),
            _ => (None, None),
        };
        if audio.is_some_and(|a| ssrc == a.ssrc)
            || video.is_some_and(|v| ssrc == v.ssrc)
            || self.retired_rtx.contains(ssrc, now)
            || self
                .video
                .iter()
                .chain(&self.audio)
                .any(|track| track.ingest.is_retired_source(ssrc, now))
        {
            return false;
        }
        let on_video = self.video.as_ref().and_then(|v| v.remote_ssrc) == Some(ssrc);
        let on_audio = self.audio.as_ref().and_then(|a| a.remote_ssrc) == Some(ssrc);
        if !is_rtx
            && let Some(a) = audio
            && (pt == a.payload_type
                || session.audio_fec.is_some_and(|f| f.red_pt == pt)
                || a.telephone_event
                    .as_ref()
                    .is_some_and(|te| te.payload_type == pt))
        {
            // Telephone events may precede voice on the announced source.
            // They cannot introduce a different source.
            if a.telephone_event
                .as_ref()
                .is_some_and(|te| te.payload_type == pt)
                && self
                    .audio
                    .as_ref()
                    .and_then(|t| t.remote_ssrc)
                    .is_some_and(|expected| expected != ssrc)
            {
                return false;
            }
            return !on_video
                && repair != Some(ssrc)
                && flex_ssrc != Some(ssrc)
                && mid.is_none_or(|value| value == a.mid.as_bytes());
        }
        let Some(v) = video else { return false };
        if on_audio || mid.is_some_and(|value| value != v.mid.as_bytes()) {
            return false;
        }
        if is_rtx {
            return rtx.is_some_and(|r| pt == r.payload_type)
                && !on_video
                && flex_ssrc != Some(ssrc)
                && repair.is_none_or(|id| ssrc == id);
        }
        if repair == Some(ssrc) {
            return false;
        }
        if flex_pt == Some(pt) {
            return !on_video && flex_ssrc.is_none_or(|id| ssrc == id);
        }
        flex_ssrc != Some(ssrc)
            && (pt == v.payload_type
                || matches!(session.video_fec,
            Some(NegotiatedVideoFec::RedUlpFec { red_pt, .. }) if pt == red_pt))
    }
}

impl RecvTrack {
    /// The triggering media has already been admitted. Account for any
    /// earlier probes before reporting that media to RTCP and WireTap, then
    /// deliver the newly released output after the original ordered prefix.
    fn resolve_padding<T: WireTap>(
        &mut self,
        now: Instant,
        local: u32,
        sequence: u16,
        mux: &mut RtpMuxedEngine,
        tap: &mut T,
    ) -> WebRtcClientResult<Vec<RtpIngestOutput>> {
        let mut outputs = Vec::new();
        let Some(remote) = self.ingest.primary_ssrc() else {
            return Ok(outputs);
        };
        let probes = self
            .early_padding
            .take_missing(now, remote, sequence, |seq| {
                self.ingest.is_missing_sequence(seq)
            });
        for (arrival, packet) in probes {
            let out = self.lineage.push_repair(
                now,
                probe_unit(&packet),
                packet.clone(),
                &mut self.ingest,
                tap,
            )?;
            if out.accepted_ssrc().is_some() {
                mux.record_incoming_primary(&packet, arrival);
                mux.record_remote_rtp_for_receiver(local, &packet, arrival);
            }
            outputs.push(out);
        }
        Ok(outputs)
    }

    pub(super) fn emit<T: WireTap>(
        &mut self,
        now: Instant,
        out: RtpIngestOutput,
        tap: &mut T,
        tap_seq: &mut TapSequencer,
        playout: &mut client_utils::sink::RtpPlayout,
        events: &mut VecDeque<WebRtcClientEvent>,
    ) {
        yams_diagnostics::log_samples!(out.diagnostics);
        if let Some(cause) = out.discontinuity {
            playout.before_gap(events);
            events.push_back(WebRtcClientEvent::RtpDiscontinuity {
                video: self.video,
                cause,
            });
        }
        if !self.video
            && self.remote_ssrc.is_none()
            && out
                .frames
                .iter()
                .any(|item| matches!(item.frame, media_core::MediaFrame::Audio { .. }))
        {
            // A preceding telephone event can initialize the sequence
            // window without establishing an unannounced primary source.
            self.remote_ssrc = self.ingest.primary_ssrc();
        }
        for item in out.frames {
            let frame_seq = tap_seq.next_frame_seq();
            frame_lineage(now, frame_seq, &item, tap);
            let frame = item.frame;
            playout.push(
                SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame,
                },
                self.ingest.primary_ssrc(),
                item.rtp_timestamp,
                events,
            );
        }
        for ev in out.dtmf_events {
            let frame_seq = tap_seq.next_frame_seq();
            playout.push(
                SequencedMediaFrame {
                    frame_seq,
                    received_at: now,
                    frame: rtp_adapter::engine::RtpIngestTrackEngine::dtmf_event_to_frame(
                        ev.event,
                        ev.timestamp_nano,
                    ),
                },
                self.ingest.primary_ssrc(),
                None,
                events,
            );
        }
    }
}

impl<T: WireTap> WebRtcClientEngine<T> {
    /// At a clean EOF no retransmission can fill a gap. Release complete AUs
    /// from the bounded reorder windows through the usual lineage and A/V path.
    pub(super) fn finish_whep_ingest(&mut self, now: Instant) {
        let ClientMedia::Play(rx) = &mut self.media else {
            return;
        };
        for track in rx.video.iter_mut().chain(&mut rx.audio) {
            loop {
                let out = track.ingest.finish();
                let more = out.more;
                track.emit(
                    now,
                    out,
                    &mut self.tap,
                    &mut self.tap_seq,
                    &mut self.playout,
                    &mut self.events,
                );
                if !more {
                    break;
                }
            }
        }
    }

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
                track.emit(
                    now,
                    out,
                    &mut self.tap,
                    &mut self.tap_seq,
                    &mut self.playout,
                    &mut self.events,
                );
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

    /// Only validated RED parity and pure RTP padding may take this path.
    /// They share the primary sequence space but cannot establish a source.
    fn handle_whep_non_media(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
    ) -> WebRtcClientResult<()> {
        let pt = packet.header.payload_type();
        let (video, local) = if let Some(v) = &self.negotiated.video
            && (pt == v.payload_type
                || matches!(self.negotiated.video_fec,
                    Some(NegotiatedVideoFec::RedUlpFec { red_pt, .. }) if pt == red_pt))
        {
            (true, v.ssrc)
        } else if let Some(a) = &self.negotiated.audio
            && (pt == a.payload_type
                || self
                    .negotiated
                    .audio_fec
                    .is_some_and(|fec| pt == fec.red_pt)
                || a.telephone_event
                    .as_ref()
                    .is_some_and(|event| pt == event.payload_type))
        {
            (false, a.ssrc)
        } else {
            return Ok(());
        };
        let remote = packet.header.ssrc;
        let Some(track) = self.media.receive_track(video) else {
            return Ok(());
        };
        if track.ingest.primary_ssrc().is_none() {
            track.early_padding.defer(now, track.remote_ssrc, packet);
            return Ok(());
        }
        if track.ingest.primary_ssrc() != Some(remote) {
            return Ok(());
        }
        match track.ingest.repair_slot(packet.header.sequence_number) {
            RepairSlot::OutsideWindow => return Ok(()),
            RepairSlot::Vacant => {
                self.push_whep_non_media(now, video, packet.clone())?;
            }
            // A late probe can still settle its outstanding NACK.
            RepairSlot::Expired | RepairSlot::Occupied => {}
        }
        self.mux_engine.record_incoming_primary(&packet, now);
        self.mux_engine
            .record_remote_rtp_for_receiver(local, &packet, now);
        Ok(())
    }

    fn push_whep_non_media(
        &mut self,
        now: Instant,
        video: bool,
        packet: RtpTrivialPacket,
    ) -> WebRtcClientResult<bool> {
        let Some(track) = self.media.receive_track(video) else {
            return Ok(false);
        };
        let seq = packet.header.sequence_number;
        let input = T::ENABLED.then(|| RtpInput {
            unit: probe_unit(&packet),
            ssrc: packet.header.ssrc,
            seq,
        });
        let result = track.ingest.push_repair(now, packet);
        self.finish_whep_repair(now, video, seq, result, input, |_, _| {})
    }

    /// A newly admitted packet can confirm an earlier padding probe. Release
    /// that probe before recording the triggering sequence or emitting frames.
    fn finish_whep_repair(
        &mut self,
        now: Instant,
        video: bool,
        seq: u16,
        result: RtpAdapterResult<RtpIngestOutput>,
        input: Option<RtpInput>,
        before_admission: impl FnOnce(&mut T, TapRtpSource),
    ) -> WebRtcClientResult<bool> {
        let Some(track) = self.media.receive_track(video) else {
            return Ok(false);
        };
        let accepted = result
            .as_ref()
            .ok()
            .and_then(RtpIngestOutput::accepted_ssrc);
        let mut released = Vec::new();
        if accepted.is_some() && !track.early_padding.is_empty() {
            let local = if video {
                self.negotiated.video.as_ref().map(|v| v.ssrc)
            } else {
                self.negotiated.audio.as_ref().map(|a| a.ssrc)
            };
            if let Some(local) = local {
                released =
                    track.resolve_padding(now, local, seq, &mut self.mux_engine, &mut self.tap)?;
            }
        }
        if let Some(input) = input {
            track.lineage.observe_admission(
                now,
                input,
                result.as_ref().ok().and_then(|out| out.admission),
                &mut self.tap,
                before_admission,
            );
        }
        for output in std::iter::once(result?).chain(released) {
            track.emit(
                now,
                output,
                &mut self.tap,
                &mut self.tap_seq,
                &mut self.playout,
                &mut self.events,
            );
        }
        Ok(accepted.is_some())
    }

    fn push_whep_fec(
        &mut self,
        now: Instant,
        local: u32,
        trigger: TapUnitId,
        recovered: Vec<RtpTrivialPacket>,
    ) -> WebRtcClientResult<()> {
        for mut packet in recovered {
            let Some(video) = self.media.receive_track(true) else {
                return Ok(());
            };
            let (remote, seq) = (packet.header.ssrc, packet.header.sequence_number);
            if video.remote_ssrc != Some(remote)
                || !self
                    .mux_engine
                    .admit_repair(remote, seq, video.ingest.repair_slot(seq))
            {
                continue;
            }
            let input = T::ENABLED.then(|| RtpInput::recovered_by(trigger, &mut packet));
            let out = video.ingest.push_rtp(now, packet.clone())?;
            if out.accepted_ssrc() == Some(remote) {
                if let Some(rx) = video.fec_rx.as_mut() {
                    rx.commit_recovery(&packet);
                }
                self.mux_engine.mark_fec_repaired(local, remote, seq);
            }
            self.finish_whep_repair(now, true, seq, Ok(out), input, |_, _| {})?;
        }
        Ok(())
    }

    fn push_whep_parity(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
    ) -> WebRtcClientResult<()> {
        let (remote, seq) = (packet.header.ssrc, packet.header.sequence_number);
        if let Some(video) = self.media.receive_track(true)
            && video.ingest.primary_ssrc() == Some(remote)
            && self
                .mux_engine
                .admit_repair(remote, seq, video.ingest.repair_slot(seq))
            && self.push_whep_non_media(now, true, packet)?
        {
            self.mux_engine.observe_primary_sequence(remote, seq, now);
        }
        Ok(())
    }

    fn flush_early_whep_parity(&mut self, now: Instant) -> WebRtcClientResult<()> {
        if let Some(video) = self.media.receive_track(true)
            && video.ingest.primary_ssrc().is_some()
            && let Some(rx) = video.fec_rx.as_mut()
        {
            for repair in rx.take_deferred_parity() {
                // The original wire packet already contributed to RTCP.
                self.push_whep_parity(now, repair)?;
            }
        }
        Ok(())
    }

    /// Only Opus negotiates audio RED. One datagram therefore contains a
    /// complete primary AU. Stage that datagram (including any older blocks)
    /// until the primary itself is known to decode on a new source.
    fn handle_whep_audio_red(
        &mut self,
        now: Instant,
        mut wire: RtpTrivialPacket,
        unit_id: TapUnitId,
    ) -> WebRtcClientResult<()> {
        let ClientMedia::Play(rx) = &mut self.media else {
            return Ok(());
        };
        let (Some(a), Some(audio)) = (&self.negotiated.audio, &mut rx.audio) else {
            return Ok(());
        };
        let remote = wire.header.ssrc;
        let input = T::ENABLED.then(|| RtpInput::tag(Some(unit_id), &mut wire));
        let batch = match receive_opus_red(
            now,
            &wire,
            a.payload_type,
            AudioStart::InBand,
            &mut audio.ingest,
            &mut audio.fec_rx,
        ) {
            Ok(Some(batch)) => batch,
            Ok(None) => return Ok(()),
            Err(AudioRedError::Ingest(error)) => {
                if let Some(input) = input {
                    audio
                        .lineage
                        .observe_admission(now, input, None, &mut self.tap, |_, _| {});
                }
                return Err(error.into());
            }
            Err(AudioRedError::Packet(error)) => {
                if let Some(count) = rx.fec_failures.record_at(now) {
                    log_failure!(
                        WARN,
                        "whep.fec",
                        &error,
                        error.diagnostic_or("rtp.fec_packet"),
                        "WHEP dropped malformed audio RED packet",
                        ssrc = remote,
                        pt = wire.header.payload_type(),
                        sequence = wire.header.sequence_number,
                        count = count
                    );
                }
                return Ok(());
            }
        };
        if batch.switched {
            audio.remote_ssrc = Some(remote);
        }
        if batch.fec_packets > 0 {
            self.mux_engine
                .record_fec_packet_rx(a.ssrc, batch.fec_packets, batch.fec_bytes);
        }
        for packet in batch.packets {
            let receipt = packet.is_primary_receipt(remote);
            let (is_primary, seq, out) = (packet.primary, packet.sequence, packet.output);
            let mut released = Vec::new();
            if out.accepted_ssrc().is_some() {
                released =
                    audio.resolve_padding(now, a.ssrc, seq, &mut self.mux_engine, &mut self.tap)?;
                if !is_primary {
                    self.mux_engine.record_fec_repaired(a.ssrc, 1);
                }
            }
            if receipt {
                self.mux_engine.record_primary_receipt(a.ssrc, &wire, now);
            }
            // The RED transaction has committed. Each older Opus block was
            // present verbatim in this same wire unit, at its own sequence.
            if let Some(input) = input {
                audio.lineage.observe_admission(
                    now,
                    RtpInput { seq, ..input },
                    out.admission,
                    &mut self.tap,
                    |_, _| {},
                );
            }
            for output in std::iter::once(out).chain(released) {
                audio.emit(
                    now,
                    output,
                    &mut self.tap,
                    &mut self.tap_seq,
                    &mut self.playout,
                    &mut self.events,
                );
            }
        }
        Ok(())
    }

    pub(super) fn handle_incoming_whep_rtp(
        &mut self,
        now: Instant,
        mut rtp_pkt: RtpTrivialPacket,
        is_rtx: bool,
        unit_id: TapUnitId,
    ) -> WebRtcClientResult<()> {
        let ClientMedia::Play(rx) = &mut self.media else {
            return Ok(());
        };
        let Some(ext) = self
            .negotiated
            .extmap
            .inbound_extensions(rtp_pkt.header.extension())
        else {
            return Ok(());
        };
        if let Some(seq) = ext.twcc {
            rx.twcc.on_packet(seq, now);
        }
        if !rx.accepts_source(&self.negotiated, now, &rtp_pkt, ext.mid.as_deref(), is_rtx) {
            return Ok(());
        }

        if is_rtx {
            let (Some(v), Some(video)) = (&self.negotiated.video, &mut rx.video) else {
                return Ok(());
            };
            // A declared FID can send a padding probe or an early repair.
            // Without it, only a real hole in the current reorder window links
            // the first repair to this generation of the primary.
            let learn = v
                .rtx
                .and_then(|r| r.remote_ssrc)
                .or(rx.learned_rtx)
                .is_none();
            let rtx_ssrc = rtp_pkt.header.ssrc;
            let rtx_seq = rtp_pkt.header.sequence_number;
            let mut rejected = None;
            let result = if !rtp_pkt.payload.is_empty() && rtp_pkt.payload.len() < size_of::<u16>()
            {
                // Keep a malformed OSN out of RTCP counters, but report its wire outcome.
                InboundRtxResult::Malformed
            } else {
                if learn {
                    let Some(source) = video.ingest.primary_ssrc() else {
                        return Ok(());
                    };
                    let RtxUnwrapOutcome::Recovered { original_seq, .. } =
                        unwrap_rtx_packet(&rtp_pkt, v.payload_type, source)
                    else {
                        return Ok(());
                    };
                    if !video.ingest.is_missing_sequence(original_seq) {
                        return Ok(());
                    }
                }
                self.mux_engine.process_inbound_rtx(
                    v.ssrc,
                    video.remote_ssrc,
                    v.payload_type,
                    &rtp_pkt,
                    now,
                    |osn| {
                        let slot = video.ingest.repair_slot(osn);
                        if T::ENABLED && slot != RepairSlot::Vacant {
                            rejected = Some((osn, slot));
                        }
                        slot
                    },
                )
            };
            let recovered = |recovered_seq, repaired_gap| {
                move |tap: &mut T, source| {
                    tap.on_event(
                        now,
                        TapEvent::Qos(TapQosEvent::RtxRecovered {
                            source,
                            rtx_ssrc,
                            rtx_seq,
                            recovered_seq,
                            repaired_gap,
                        }),
                    );
                }
            };
            match result {
                InboundRtxResult::Recovered {
                    original_seq,
                    mut packet,
                    repaired_gap,
                } => {
                    let first = video.ingest.primary_ssrc().is_none();
                    let input = T::ENABLED.then(|| RtpInput::tag(Some(unit_id), &mut packet));
                    let result = video.ingest.push_rtp(now, packet);
                    if learn
                        && result
                            .as_ref()
                            .is_ok_and(|out| out.accepted_ssrc().is_some())
                    {
                        rx.learned_rtx = Some(rtx_ssrc);
                    }
                    self.finish_whep_repair(
                        now,
                        true,
                        original_seq,
                        result,
                        input,
                        recovered(original_seq, repaired_gap),
                    )?;
                    if first {
                        self.flush_early_whep_parity(now)?;
                    }
                }
                InboundRtxResult::Discarded => {
                    // Decapsulation succeeded. The mux already checked this slot
                    // and may have retired a NACK, but did not repair the gap.
                    if let (Some((seq, slot)), Some(ssrc)) = (rejected, video.remote_ssrc)
                        && let Some(admission) = RtpAdmission::rejected_repair(ssrc, slot)
                    {
                        video.lineage.observe_admission(
                            now,
                            RtpInput {
                                unit: Some(unit_id),
                                ssrc,
                                seq,
                            },
                            Some(admission),
                            &mut self.tap,
                            recovered(seq, false),
                        );
                    }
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

        if rtp_pkt.is_padding_only() {
            if T::ENABLED {
                RtpInput::tag(Some(unit_id), &mut rtp_pkt);
            }
            return self.handle_whep_non_media(now, rtp_pkt);
        }

        let pt = rtp_pkt.header.payload_type();

        // Handle inbound FlexFEC-03 parity packets.
        if let Some(NegotiatedVideoFec::FlexFec { payload_type, .. }) = self.negotiated.video_fec
            && pt == payload_type
            && let (Some(v), Some(video)) = (&self.negotiated.video, &mut rx.video)
            && let Some(fec_rx) = video.fec_rx.as_mut()
        {
            if video.remote_ssrc.is_none() {
                return Ok(());
            }
            let raw_len = rtp_pkt.encoded_len() as u64;
            match FlexFecPacket::decode_exact(rtp_pkt.payload.clone())
                .and_then(|fec| fec_rx.stage_flexfec(fec, raw_len))
            {
                Ok(recovered) => {
                    self.mux_engine.record_fec_packet_rx(v.ssrc, 1, raw_len);
                    self.push_whep_fec(now, v.ssrc, unit_id, recovered)?;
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

        if let (Some(fec), Some(a)) = (self.negotiated.audio_fec, &self.negotiated.audio)
            && (pt == a.payload_type || pt == fec.red_pt)
        {
            return self.handle_whep_audio_red(now, rtp_pkt, unit_id);
        }

        // The wire packet alone contributes to the receive rate and RR. Its
        // RED primary and recovered media take the common reorder path below.
        let wire = rtp_pkt.clone();
        // Handle inbound video RED/ULPFEC encapsulation.
        let remote = rtp_pkt.header.ssrc;
        let mut replacement_fec = None;
        let (rtp_pkt, red_recovered) =
            if let Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) =
                self.negotiated.video_fec
                && pt == red_pt
                && let (Some(v), Some(video)) = (&self.negotiated.video, &mut rx.video)
            {
                let input = match PreparedRed::video(&rtp_pkt, v.payload_type, ulpfec_pt) {
                    Ok(input) => input,
                    Err(error) => {
                        if let Some(count) = rx.fec_failures.record_at(now) {
                            log_failure!(
                                WARN,
                                "whep.fec",
                                &error,
                                error.diagnostic_or("rtp.fec_packet"),
                                "WHEP dropped malformed video RED packet",
                                ssrc = remote,
                                pt = pt,
                                sequence = rtp_pkt.header.sequence_number,
                                count = count
                            );
                        }
                        return Ok(());
                    }
                };
                if video.remote_ssrc != Some(remote) {
                    if !input.has_primary() {
                        return Ok(());
                    }
                    replacement_fec = self.negotiated.extmap.video_fec_receiver(
                        self.negotiated.video_fec,
                        Some(remote),
                        v.payload_type,
                    );
                }
                let Some(fec_rx) = replacement_fec.as_mut().or(video.fec_rx.as_mut()) else {
                    return Ok(());
                };
                let before = fec_rx.stats();
                let (primary, recovered) = match fec_rx.stage_red(input) {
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
                let Some(primary) = primary else {
                    if T::ENABLED {
                        RtpInput::tag(Some(unit_id), &mut rtp_pkt);
                    }
                    let first = video.ingest.primary_ssrc().is_none();
                    if video.ingest.repair_slot(rtp_pkt.header.sequence_number)
                        != RepairSlot::OutsideWindow
                    {
                        self.mux_engine
                            .record_primary_receipt(v.ssrc, &rtp_pkt, now);
                    }
                    if first && recovered.is_empty() {
                        // A known SSRC can send parity ahead of the first primary.
                        // Save its position without starting the window at that seq.
                        fec_rx.defer_parity(rtp_pkt);
                        return Ok(());
                    }
                    self.push_whep_fec(now, v.ssrc, unit_id, recovered)?;
                    if first {
                        self.flush_early_whep_parity(now)?;
                    }
                    return self.push_whep_parity(now, rtp_pkt);
                };
                (primary, Some(recovered))
            } else {
                (rtp_pkt, None)
            };

        let pt = rtp_pkt.header.payload_type();
        let (local_ssrc, track, primary_pt, clock_rate, video_recovered) =
            if let (Some(v), Some(video)) = (&self.negotiated.video, &mut rx.video)
                && pt == v.payload_type
            {
                // A RED primary has already been cached, including when no
                // pending parity was unlocked by this packet.
                let recovered = if let Some(recovered) = red_recovered {
                    recovered
                } else {
                    if video.remote_ssrc != Some(remote) && video.fec_rx.is_some() {
                        replacement_fec = self.negotiated.extmap.video_fec_receiver(
                            self.negotiated.video_fec,
                            Some(remote),
                            v.payload_type,
                        );
                    }
                    replacement_fec
                        .as_mut()
                        .or(video.fec_rx.as_mut())
                        .map(|fec| fec.stage_media_packet(&rtp_pkt))
                        .unwrap_or_default()
                };
                (v.ssrc, video, v.payload_type, v.clock_rate, recovered)
            } else if let (Some(a), Some(audio)) = (&self.negotiated.audio, &mut rx.audio)
                && (pt == a.payload_type || audio.ingest.telephone_event_pt() == Some(pt))
            {
                (a.ssrc, audio, a.payload_type, a.clock_rate, Vec::new())
            } else {
                return Ok(());
            };
        let is_video = track.video;
        let mut repaired = smallvec::SmallVec::<[u16; 4]>::new();
        let first = is_video && track.ingest.primary_ssrc().is_none();
        let mut switched = false;
        // Early parity may recover a packet *after* the first primary.
        // Feed both in sequence order before polling the NACK timer.
        for (primary, mut packet) in ordered_with_primary(rtp_pkt, video_recovered) {
            let seq = packet.header.sequence_number;
            // A new source has its own empty window. Its first RED batch may
            // reconstruct the packet immediately preceding the wire primary.
            let starts_source = track.ingest.primary_ssrc() != Some(remote);
            if !primary
                && !starts_source
                && !self
                    .mux_engine
                    .admit_repair(remote, seq, track.ingest.repair_slot(seq))
            {
                continue;
            }
            let candidate = (!primary).then(|| packet.clone());
            let input = T::ENABLED.then(|| {
                if primary {
                    RtpInput::tag(Some(unit_id), &mut packet)
                } else {
                    RtpInput::recovered_by(unit_id, &mut packet)
                }
            });
            let result = track.ingest.push_rtp(now, packet);
            let admission = result.as_ref().ok().and_then(|out| out.admission);
            let accepted = result
                .as_ref()
                .is_ok_and(|out| out.accepted_ssrc() == Some(remote));
            // A late packet from a retired SSRC must not redirect feedback,
            // move the FEC cache or change the SSRC used to unwrap RTX.
            if accepted && pt == primary_pt && track.remote_ssrc != Some(remote) {
                switched = true;
                if is_video {
                    if let Some(previous) = track.remote_ssrc {
                        self.mux_engine.remove_track(previous);
                    }
                    if let Some(learned) = rx.learned_rtx.take() {
                        rx.retired_rtx.retire(learned, now, VIDEO_GAP_WAIT);
                        if let Some(rtx) = self.negotiated.video.as_ref().and_then(|v| v.rtx) {
                            self.mux_engine.configure_inbound_rtx(
                                local_ssrc,
                                rtx.payload_type,
                                rtx.remote_ssrc,
                            );
                        }
                    }
                }
                track.remote_ssrc = Some(remote);
                if let Some(receiver) = replacement_fec.take() {
                    track.fec_rx = Some(receiver);
                }
                if is_video && !self.mux_engine.has_track(remote) {
                    self.mux_engine
                        .add_track(remote, u64::from(clock_rate), 2_000_000, None, 1);
                    if self.negotiated.video_fec.is_some() {
                        self.mux_engine.set_nack_holdoff(remote, FEC_NACK_HOLDOFF);
                    }
                }
            }
            let mut released = Vec::new();
            if accepted {
                released = track.resolve_padding(
                    now,
                    local_ssrc,
                    seq,
                    &mut self.mux_engine,
                    &mut self.tap,
                )?;
                if let Some(packet) = candidate
                    && let Some(rx) = track.fec_rx.as_mut()
                {
                    rx.commit_recovery(&packet);
                    if starts_source {
                        // A recovered packet may be the first accepted media in
                        // this batch. The wire primary can reveal a later gap.
                        self.mux_engine.mark_fec_repaired(local_ssrc, remote, seq);
                    } else {
                        repaired.push(seq);
                    }
                }
            }
            if primary
                && let Some(RtpAdmission::Reorder { ssrc, decision }) = admission
                && ssrc == remote
                && track.remote_ssrc == Some(remote)
            {
                self.mux_engine
                    .record_reordered_primary(local_ssrc, &wire, decision, now);
            }
            if let Some(input) = input {
                track
                    .lineage
                    .observe_admission(now, input, admission, &mut self.tap, |_, _| {});
            }
            for output in std::iter::once(result?).chain(released) {
                track.emit(
                    now,
                    output,
                    &mut self.tap,
                    &mut self.tap_seq,
                    &mut self.playout,
                    &mut self.events,
                );
            }
        }
        // An older repair can precede the primary that reveals the gap.
        for seq in repaired {
            self.mux_engine.mark_fec_repaired(local_ssrc, remote, seq);
        }
        let active_video = is_video && track.remote_ssrc == Some(remote);
        if first {
            self.flush_early_whep_parity(now)?;
        }
        if active_video && switched {
            self.request_initial_keyframe(now);
        }
        if active_video && self.mux_engine.has_pending_loss(remote) {
            self.maybe_send_video_nack(now)?;
        }
        Ok(())
    }
}
