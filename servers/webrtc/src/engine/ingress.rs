//! WHIP demultiplexing, per-RID recovery and media timestamp alignment.
use std::{collections::VecDeque, time::Instant};

use rtp_adapter::{
    RtpIngestOutput, RtpIngestTrackEngine,
    engine::RtpSourceRetirement,
    errors::RtpAdapterResult,
    opus_red::{AudioRedError, AudioStart, receive_opus_red},
    sdp::RtpTrackSpec,
};
use rtp_formats::{
    codec::{
        flexfec::FlexFecPacket,
        rtx::{RtxUnwrapOutcome, unwrap_rtx_packet},
    },
    packet::{
        RtpTrivialPacket,
        sequencer::{RepairSlot, RtpBufferItem, RtpBufferedSequencer},
    },
    payload_types::RtpVideoCodec,
};
use rtp_session::{
    fec::{FecReceiver, PreparedRed, ordered_with_primary},
    mux::{InboundRtxResult, RtpMuxedEngine},
    twcc::TwccReceiver,
};
use sdp_formats::session::SDPMediaType;
use stream_center::gop::MediaFrame;
use webrtc_proto::peer::EarlyPadding;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, FailureCount};

use super::{WebRtcPeerEngine, WebRtcPeerEvent, sync::WhipSync, tracks::InboundVideoLayer};
use crate::{
    negotiate::{NegotiatedSession, NegotiatedTelephoneEvent, NegotiatedVideoFec, SessionRole},
    obs::SimulcastLayerSample,
};

const FEC_NACK_HOLDOFF: std::time::Duration = std::time::Duration::from_millis(15);

pub(super) const AUDIO_GAP_WAIT: std::time::Duration = std::time::Duration::from_millis(120);

pub(super) struct WhipIngress {
    pub(super) sync: WhipSync,
    retired_sources: RtpSourceRetirement,
    pub(super) video_layers: Vec<InboundVideoLayer>,
    pub(super) remote_video_ssrc: Option<u32>,
    pub(super) remote_audio_ssrc: Option<u32>,
    pub(super) has_video_fec: bool,
    pub(super) audio_fec_rx: Option<FecReceiver>,
    pub(super) fec_failures: FailureCount,
    pub(super) twcc_receiver: TwccReceiver,
    audio: Option<InboundAudio>,
    rejected_audio: FailureCount,
    session_media_epoch: Option<Instant>,
    initial_remb_sent: bool,
}

/// A reorder window may release several packets at once. A rejected packet
/// does not invalidate other complete access units from the same drain.
struct Depacketized {
    ready: Vec<RtpBufferItem>,
    rejected: bool,
}

fn depacketize(
    sequencer: &mut dyn RtpBufferedSequencer,
    packet: RtpTrivialPacket,
    failures: &mut FailureCount,
    video_layer: Option<usize>,
    diagnostics: &mut super::PeerDiagnostics,
) -> Depacketized {
    let sequence = packet.header.sequence_number;
    let ssrc = packet.header.ssrc;
    let pt = packet.header.payload_type();
    let timestamp = packet.header.timestamp;
    let result = sequencer.enqueue(packet);
    if let Err(error) = &result
        && let Some(count) = failures.record()
    {
        diagnostics.push(super::PeerDiagnostic::Depacketize {
            report: yams_diagnostics::DiagnosticReport::capture(error)
                .with_fallback(error.diagnostic_or("rtp.rejected")),
            ssrc,
            pt,
            trigger_sequence: sequence,
            trigger_timestamp: timestamp,
            video_layer,
            count,
        });
    }
    Depacketized {
        ready: sequencer.try_dump(),
        rejected: result.is_err(),
    }
}

type AudioReader = Box<RtpIngestTrackEngine>;

/// A fragmented first AU may need several packets. Keep one prospective SSRC
/// alongside the current source. Only a complete, validated AU can replace it.
struct InboundAudio {
    spec: RtpTrackSpec,
    telephone_event: Option<NegotiatedTelephoneEvent>,
    active: Option<AudioReader>,
    candidate: Option<AudioReader>,
    early_padding: EarlyPadding,
}

impl InboundAudio {
    fn reader(
        spec: &RtpTrackSpec,
        te: Option<&NegotiatedTelephoneEvent>,
    ) -> RtpAdapterResult<AudioReader> {
        let mut reader = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &spec.map,
            spec.fmtp.as_ref(),
            64,
            AUDIO_GAP_WAIT,
        )?;
        if let Some(te) = te {
            reader = reader.with_telephone_event_pt(te.payload_type, te.clock_rate);
        }
        Ok(Box::new(reader))
    }

    fn new(
        spec: RtpTrackSpec,
        telephone_event: Option<NegotiatedTelephoneEvent>,
        events: &mut VecDeque<WebRtcPeerEvent>,
    ) -> RtpAdapterResult<Self> {
        let mut reader = Self::reader(&spec, telephone_event.as_ref())?;
        if let Some(config) = reader.take_initial_config() {
            events.push_back(WebRtcPeerEvent::IngressMediaFrame(config));
        }
        Ok(Self {
            spec,
            telephone_event,
            active: None,
            candidate: Some(reader),
            early_padding: EarlyPadding::new(AUDIO_GAP_WAIT),
        })
    }

    fn candidate_reader(&mut self, source: Option<u32>) -> RtpAdapterResult<&mut AudioReader> {
        if self.candidate.as_ref().is_none_or(|r| {
            source.is_some_and(|ssrc| r.primary_ssrc().is_some_and(|id| id != ssrc))
        }) {
            let mut reader = Self::reader(&self.spec, self.telephone_event.as_ref())?;
            // The SDP configuration was announced at session setup.
            reader.take_initial_config();
            self.candidate = Some(reader);
        }
        Ok(self
            .candidate
            .as_mut()
            .expect("one prospective audio source"))
    }

    fn next_timeout(&self) -> Option<Instant> {
        self.active
            .iter()
            .chain(&self.candidate)
            .filter_map(|r| r.poll_timeout())
            .min()
    }

    fn push(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
        offset: u64,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        let ssrc = packet.header.ssrc;
        if let Some(reader) = &mut self.active
            && reader.primary_ssrc() == Some(ssrc)
        {
            return if packet.is_padding_only() {
                reader.push_repair(now, packet)
            } else {
                reader.push_rtp(now, packet)
            };
        }
        if packet.payload.is_empty()
            && !(packet.is_padding_only()
                && self
                    .candidate
                    .as_ref()
                    .is_some_and(|r| r.primary_ssrc() == Some(ssrc)))
        {
            return Ok(RtpIngestOutput::default());
        }
        let reader = self.candidate_reader(Some(ssrc))?;
        reader.set_timestamp_offset_ns(offset);
        let out = if packet.is_padding_only() {
            reader.push_repair(now, packet)?
        } else {
            reader.push_rtp(now, packet)?
        };
        if !out.frames.is_empty() {
            self.active = self.candidate.take();
        } else if !out.rejected_packets.is_empty() {
            self.candidate = None;
        }
        Ok(out)
    }
}

impl WhipIngress {
    pub(super) fn new(
        now: Instant,
        negotiated: &NegotiatedSession,
        mux: &mut RtpMuxedEngine,
        events: &mut VecDeque<WebRtcPeerEvent>,
    ) -> RtpAdapterResult<Self> {
        let mut video_layers = Vec::new();
        let has_video_fec =
            negotiated.role == SessionRole::WhipPublish && negotiated.video_fec.is_some();
        if negotiated.role == SessionRole::WhipPublish
            && let Some(v) = &negotiated.video
        {
            if v.simulcast_layers.is_empty() {
                video_layers.push(InboundVideoLayer::register(
                    mux,
                    v,
                    0,
                    None,
                    v.remote_ssrc,
                    v.rtx.and_then(|rtx| rtx.remote_ssrc),
                    negotiated,
                ));
            } else {
                for (idx, layer) in v.simulcast_layers.iter().enumerate() {
                    video_layers.push(InboundVideoLayer::register(
                        mux,
                        v,
                        idx,
                        Some(layer.rid.clone()),
                        layer.ssrc,
                        layer.rtx_ssrc,
                        negotiated,
                    ));
                }
            }
            for ssrc in video_layers.iter().filter_map(|layer| layer.primary_ssrc) {
                mux.add_track(ssrc, 90_000, 2_000_000, None, 256);
                mux.set_track_codec(ssrc, v.payload_type, v.codec.as_sdp_name());
                if has_video_fec {
                    mux.set_nack_holdoff(ssrc, FEC_NACK_HOLDOFF);
                }
            }
        }
        let mut audio = None;
        if negotiated.role == SessionRole::WhipPublish
            && let Some(a) = &negotiated.audio
        {
            let spec = RtpTrackSpec::negotiated(
                a.codec,
                a.payload_type,
                a.clock_rate,
                a.channels,
                a.fmtp.as_deref(),
            )?;
            audio = Some(InboundAudio::new(spec, a.telephone_event.clone(), events)?);
        }
        Ok(Self {
            sync: WhipSync::new(negotiated, &video_layers),
            retired_sources: RtpSourceRetirement::default(),
            video_layers,
            remote_video_ssrc: negotiated.video.as_ref().and_then(|v| v.remote_ssrc),
            remote_audio_ssrc: negotiated.audio.as_ref().and_then(|a| a.remote_ssrc),
            has_video_fec,
            audio_fec_rx: None,
            fec_failures: FailureCount::default(),
            twcc_receiver: TwccReceiver::with_epoch(now),
            audio,
            rejected_audio: FailureCount::default(),
            session_media_epoch: None,
            initial_remb_sent: false,
        })
    }

    fn receive_audio(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
        events: &mut VecDeque<WebRtcPeerEvent>,
        diagnostics: &mut super::PeerDiagnostics,
    ) {
        let Some(audio) = &mut self.audio else { return };
        let ssrc = packet.header.ssrc;
        if self.retired_sources.contains(ssrc, now) {
            return;
        }
        let offset = self.session_media_epoch.map_or(0, |epoch| {
            now.saturating_duration_since(epoch).as_nanos() as u64
        });
        let output = audio.push(now, packet, offset);
        self.deliver_audio(now, ssrc, output, events, diagnostics);
    }

    fn deliver_audio(
        &mut self,
        now: Instant,
        ssrc: u32,
        output: RtpAdapterResult<RtpIngestOutput>,
        events: &mut VecDeque<WebRtcPeerEvent>,
        diagnostics: &mut super::PeerDiagnostics,
    ) {
        match output {
            Ok(out) => {
                // The adapter sampled the packet failures at the rejection point.
                // Preserve that bounded batch until the session can log it once.
                for _ in &out.rejected_packets {
                    let _ = self.rejected_audio.record();
                }
                if !out.diagnostics.samples().is_empty() || out.diagnostics.omitted() != 0 {
                    diagnostics.push(super::PeerDiagnostic::AudioSamples(out.diagnostics));
                }
                // Telephone events share the audio sequence space and clock, but
                // cannot establish or replace the publisher's primary SSRC.
                if !out.frames.is_empty() {
                    self.session_media_epoch.get_or_insert(now);
                    if let Some(previous) = self.remote_audio_ssrc.replace(ssrc)
                        && previous != ssrc
                    {
                        self.retired_sources.retire(previous, now, AUDIO_GAP_WAIT);
                    }
                    for item in out.frames {
                        self.sync.push(
                            now,
                            Some(ssrc),
                            item.rtp_timestamp,
                            item.frame,
                            events,
                            diagnostics,
                        );
                    }
                }
                for ev in out.dtmf_events {
                    self.sync.push(
                        now,
                        Some(ssrc),
                        None,
                        RtpIngestTrackEngine::dtmf_event_to_frame(ev.event, ev.timestamp_nano),
                        events,
                        diagnostics,
                    );
                }
            }
            Err(error) => {
                if let Some(count) = self.rejected_audio.record() {
                    diagnostics.push(super::PeerDiagnostic::AudioInput {
                        ssrc,
                        report: yams_diagnostics::DiagnosticReport::capture(&error)
                            .with_fallback(error.diagnostic_or("rtp.ingest")),
                        count,
                    });
                }
            }
        }
    }

    fn poll_audio(
        &mut self,
        now: Instant,
        events: &mut VecDeque<WebRtcPeerEvent>,
        diagnostics: &mut super::PeerDiagnostics,
    ) {
        for candidate in [false, true] {
            let Some(audio) = &mut self.audio else { return };
            let reader = if candidate {
                &mut audio.candidate
            } else {
                &mut audio.active
            };
            let Some(reader) = reader
                .as_mut()
                .filter(|r| r.poll_timeout().is_some_and(|at| at <= now))
            else {
                continue;
            };
            let Some(ssrc) = reader.primary_ssrc() else {
                continue;
            };
            let output = reader.poll_watchdog(now);
            if candidate && output.as_ref().is_ok_and(|out| !out.frames.is_empty()) {
                audio.active = audio.candidate.take();
            }
            self.deliver_audio(now, ssrc, output, events, diagnostics);
        }
    }

    pub(super) fn next_gap_timeout(&self) -> Option<Instant> {
        self.video_layers
            .iter()
            .filter_map(InboundVideoLayer::next_timeout)
            .chain(self.audio.as_ref().and_then(InboundAudio::next_timeout))
            .min()
    }

    pub(super) fn simulcast_samples(&self) -> Vec<SimulcastLayerSample> {
        if self.video_layers.iter().all(|l| l.layer_id.is_none()) {
            return Vec::new();
        }
        self.video_layers
            .iter()
            .map(|l| SimulcastLayerSample {
                rid: l.rid.clone(),
                paused: l.paused,
                local_rx_ssrc: l.local_rx_ssrc,
                remote_ssrc: l.primary_ssrc,
                remote_rtx_ssrc: l.rtx_ssrc,
                width: l.width,
                height: l.height,
            })
            .collect()
    }
}

impl WebRtcPeerEngine {
    pub(super) fn poll_ingress_gaps(&mut self, now: Instant) {
        self.ingress.sync.expire(now, &mut self.events);
        self.ingress
            .poll_audio(now, &mut self.events, &mut self.diagnostics);
        for idx in 0..self.ingress.video_layers.len() {
            let packets = self.ingress.video_layers[idx].poll_gap(now);
            if !packets.is_empty() {
                self.feed_layer_sequencer(now, idx, packets);
            }
        }
    }

    fn negotiated_rid_index(&self, rid: &str) -> Option<usize> {
        // Internal names ("main" or SIM fallback labels) are not wire RIDs.
        let video = self.negotiated.video.as_ref()?;
        if !video.rids.iter().any(|declared| declared.id == rid) {
            return None;
        }
        self.ingress
            .video_layers
            .iter()
            .position(|layer| layer.rid == rid)
    }

    fn resolve_rtx_layer_index(
        &mut self,
        packet: &RtpTrivialPacket,
        repaired_rid: Option<&str>,
        media_pt: u8,
    ) -> Option<usize> {
        let ssrc = packet.header.ssrc;
        let layers = &self.ingress.video_layers;
        if self.ingress.remote_audio_ssrc == Some(ssrc)
            || layers.iter().any(|l| l.primary_ssrc == Some(ssrc))
            || (!packet.payload.is_empty() && packet.payload.len() < size_of::<u16>())
        {
            return None;
        }
        if let Some(idx) = layers.iter().position(|l| l.rtx_ssrc == Some(ssrc)) {
            return repaired_rid
                .is_none_or(|rid| self.negotiated_rid_index(rid) == Some(idx))
                .then_some(idx);
        }
        let idx = if let Some(rid) = repaired_rid {
            // A negotiated repaired RID may identify an auxiliary stream
            // even when its first packet is a padding probe. A stale OSN
            // cannot establish a new association for the current source.
            let idx = self.negotiated_rid_index(rid)?;
            let layer = &layers[idx];
            if let Some(primary) = layer.primary_ssrc
                && let RtxUnwrapOutcome::Recovered { original_seq, .. } =
                    unwrap_rtx_packet(packet, media_pt, primary)
                && !layer.can_accept_repair(original_seq)
            {
                return None;
            }
            idx
        } else {
            // Without FID or a repaired RID, require an actual outstanding
            // OSN on the single media stream before learning its RTX SSRC.
            let [layer] = layers.as_slice() else {
                return None;
            };
            let RtxUnwrapOutcome::Recovered { original_seq, .. } =
                unwrap_rtx_packet(packet, media_pt, layer.primary_ssrc?)
            else {
                return None;
            };
            if !layer.is_missing_sequence(original_seq) {
                return None;
            }
            0
        };
        let layer = &mut self.ingress.video_layers[idx];
        if layer.rtx_ssrc.is_some() {
            return None;
        }
        layer.rtx_ssrc = Some(ssrc);
        self.mux_engine.configure_inbound_rtx(
            layer.local_rx_ssrc,
            packet.header.payload_type(),
            Some(ssrc),
        );
        Some(idx)
    }

    fn bind_primary(&mut self, now: Instant, idx: usize, ssrc: u32) -> Option<usize> {
        let layer = &mut self.ingress.video_layers[idx];
        if let Some(previous) = layer.primary_ssrc
            && previous != ssrc
        {
            let track = self.negotiated.video.as_ref()?;
            let fid = if track.simulcast_layers.is_empty() {
                track.rtx.and_then(|rtx| rtx.remote_ssrc)
            } else {
                track.simulcast_layers.get(idx)?.rtx_ssrc
            };
            // A late packet from the old source cannot undo the replacement
            // while the new layer is still assembling its first access unit.
            self.ingress
                .retired_sources
                .retire(previous, now, InboundVideoLayer::GAP_WAIT);
            if let Some(repair) = layer.rtx_ssrc.filter(|id| Some(*id) != fid) {
                self.ingress
                    .retired_sources
                    .retire(repair, now, InboundVideoLayer::GAP_WAIT);
            }
            self.mux_engine.remove_track(previous);
            *layer = InboundVideoLayer::register(
                &mut self.mux_engine,
                track,
                idx,
                layer.layer_id.clone(),
                Some(ssrc),
                fid,
                &self.negotiated,
            );
        }
        layer.primary_ssrc = Some(ssrc);
        layer.paused = false;
        Some(idx)
    }

    pub(super) fn resolve_primary_layer_index(
        &mut self,
        now: Instant,
        ssrc: u32,
        rid_ext: Option<&str>,
    ) -> Option<usize> {
        let layers = &self.ingress.video_layers;
        if let Some(idx) = layers.iter().position(|l| l.primary_ssrc == Some(ssrc)) {
            return rid_ext
                .is_none_or(|rid| self.negotiated_rid_index(rid) == Some(idx))
                .then_some(idx);
        }
        let idx = if let Some(rid) = rid_ext {
            // Only the offer/answer can add layers and allocate receivers.
            self.negotiated_rid_index(rid)?
        } else if layers.len() == 1 && layers[0].layer_id.is_none() {
            0
        } else {
            let mut unbound = layers
                .iter()
                .enumerate()
                .filter(|(_, l)| l.primary_ssrc.is_none() && !l.paused);
            let (idx, _) = unbound.next()?;
            if unbound.next().is_some() {
                return None;
            }
            idx
        };
        self.bind_primary(now, idx, ssrc)
    }

    /// Probe packets occupy the primary sequence space even when their PT
    /// is RED. Route by an existing source only; never interpret padding as
    /// a RED block or let it replace a primary or a simulcast binding.
    fn receive_padding(&mut self, now: Instant, pkt: RtpTrivialPacket, mid: Option<&str>) {
        let pt = pkt.header.payload_type();
        let ssrc = pkt.header.ssrc;
        if let Some(video) = &self.negotiated.video
            && mid.is_none_or(|id| id == video.mid)
            && (pt == video.payload_type
                || matches!(self.negotiated.video_fec,
                Some(NegotiatedVideoFec::RedUlpFec { red_pt, .. }) if pt == red_pt))
            && let Some(idx) = self
                .ingress
                .video_layers
                .iter()
                .position(|layer| layer.primary_ssrc == Some(ssrc))
        {
            let layer = &mut self.ingress.video_layers[idx];
            if !layer.continuity.has_primary() {
                layer.early_padding.defer(now, layer.primary_ssrc, pkt);
                return;
            }
            let local = layer.local_rx_ssrc;
            match layer.repair_slot(pkt.header.sequence_number) {
                RepairSlot::OutsideWindow => return,
                RepairSlot::Vacant => {
                    self.push_layer_rtp_packet(now, idx, pkt.clone());
                }
                // A late probe can still settle its outstanding NACK.
                RepairSlot::Expired | RepairSlot::Occupied => {}
            }
            self.mux_engine.record_incoming_primary(&pkt, now);
            self.mux_engine
                .record_remote_rtp_for_receiver(local, &pkt, now);
        } else if let Some(audio) = &self.negotiated.audio
            && mid.is_none_or(|id| id == audio.mid)
            && (pt == audio.payload_type
                || audio
                    .telephone_event
                    .as_ref()
                    .is_some_and(|te| pt == te.payload_type)
                || self
                    .negotiated
                    .audio_fec
                    .as_ref()
                    .is_some_and(|fec| pt == fec.red_pt))
            && let Some(rx) = self.ingress.audio.as_mut()
        {
            let Some(reader) = rx
                .active
                .iter()
                .chain(&rx.candidate)
                .find(|reader| reader.primary_ssrc() == Some(ssrc))
            else {
                if rx.active.is_none() {
                    rx.early_padding
                        .defer(now, self.ingress.remote_audio_ssrc, pkt);
                }
                return;
            };
            if reader.can_accept_repair(pkt.header.sequence_number) {
                self.receive_plain_audio(now, audio.ssrc, pkt);
            }
        }
    }

    fn receive_plain_audio(&mut self, now: Instant, local: u32, pkt: RtpTrivialPacket) {
        let deferred = self
            .ingress
            .audio
            .as_ref()
            .is_some_and(|a| !a.early_padding.is_empty());
        if deferred {
            self.ingress
                .receive_audio(now, pkt.clone(), &mut self.events, &mut self.diagnostics);
            self.flush_audio_padding(now, local, pkt.header.ssrc, pkt.header.sequence_number);
        }
        self.mux_engine
            .record_remote_rtp_for_receiver(local, &pkt, now);
        if !deferred {
            self.ingress
                .receive_audio(now, pkt, &mut self.events, &mut self.diagnostics);
        }
    }

    fn flush_audio_padding(&mut self, now: Instant, local: u32, ssrc: u32, sequence: u16) {
        let Some(audio) = &mut self.ingress.audio else {
            return;
        };
        let Some(reader) = audio
            .active
            .iter()
            .chain(&audio.candidate)
            .find(|reader| reader.primary_ssrc() == Some(ssrc))
        else {
            return;
        };
        let probes = audio
            .early_padding
            .take_missing(now, ssrc, sequence, |seq| reader.is_missing_sequence(seq));
        for (arrival, packet) in probes {
            self.mux_engine
                .record_remote_rtp_for_receiver(local, &packet, arrival);
            self.ingress
                .receive_audio(now, packet, &mut self.events, &mut self.diagnostics);
        }
    }

    fn receive_whip_audio_red(
        &mut self,
        now: Instant,
        wire: RtpTrivialPacket,
        local: u32,
        media_pt: u8,
    ) {
        let ssrc = wire.header.ssrc;
        let Some(audio) = self.ingress.audio.as_mut() else {
            return;
        };
        let reader = if let Some(active) = audio.active.as_mut() {
            active
        } else {
            // An invalid telephone event may have discarded the first
            // prospective reader. The next media packet can still start it.
            match audio.candidate_reader(None) {
                Ok(reader) => reader,
                Err(error) => {
                    self.ingress.deliver_audio(
                        now,
                        ssrc,
                        Err(error),
                        &mut self.events,
                        &mut self.diagnostics,
                    );
                    return;
                }
            }
        };
        let offset_ns = self.ingress.session_media_epoch.map_or(0, |epoch| {
            now.saturating_duration_since(epoch).as_nanos() as u64
        });
        let batch = match receive_opus_red(
            now,
            &wire,
            media_pt,
            AudioStart::Announced { offset_ns },
            reader,
            &mut self.ingress.audio_fec_rx,
        ) {
            Ok(Some(batch)) => batch,
            Ok(None) => return,
            Err(AudioRedError::Ingest(error)) => {
                self.ingress.deliver_audio(
                    now,
                    ssrc,
                    Err(error),
                    &mut self.events,
                    &mut self.diagnostics,
                );
                return;
            }
            Err(AudioRedError::Packet(error)) => {
                if let Some(count) = self.ingress.fec_failures.record() {
                    self.diagnostics
                        .push(super::PeerDiagnostic::AudioRedPacket {
                            report: yams_diagnostics::DiagnosticReport::capture(&error)
                                .with_fallback(error.diagnostic_or("rtp.fec_packet")),
                            ssrc,
                            pt: wire.header.payload_type(),
                            sequence: wire.header.sequence_number,
                            count,
                        });
                }
                return;
            }
        };
        if audio.active.is_none() && batch.packets.iter().any(|p| !p.output.frames.is_empty()) {
            audio.active = audio.candidate.take();
        }
        if batch.fec_packets > 0 {
            self.mux_engine
                .record_fec_packet_rx(local, batch.fec_packets, batch.fec_bytes);
        }
        for packet in batch.packets {
            if packet.output.accepted_ssrc().is_some() {
                if packet.primary {
                    self.flush_audio_padding(now, local, ssrc, packet.sequence);
                } else {
                    self.mux_engine.record_fec_repaired(local, 1);
                    self.obs.on_fec_recovered(1);
                }
            }
            if packet.is_primary_receipt(ssrc) {
                self.mux_engine
                    .record_remote_rtp_for_receiver(local, &wire, now);
            }
            self.ingress.deliver_audio(
                now,
                ssrc,
                Ok(packet.output),
                &mut self.events,
                &mut self.diagnostics,
            );
        }
    }

    pub(super) fn handle_incoming_whip_rtp(&mut self, now: Instant, pkt: RtpTrivialPacket) {
        let Some(ext) = self
            .negotiated
            .extmap
            .inbound_extensions(pkt.header.extension())
        else {
            return;
        };
        if let Some(twcc_seq) = ext.twcc {
            self.obs.on_twcc_pkt_rx();
            self.ingress.twcc_receiver.on_packet(twcc_seq, now);
        }
        let header_mid = ext.mid.as_deref().and_then(|b| std::str::from_utf8(b).ok());
        let header_rid = ext.rid.as_deref().and_then(|b| std::str::from_utf8(b).ok());
        let header_repaired_rid = ext
            .repaired_rid
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok());
        let pt = pkt.header.payload_type();
        let ssrc = pkt.header.ssrc;
        let video = self.negotiated.video.as_ref();
        let audio = self.negotiated.audio.as_ref();
        let layers = &self.ingress.video_layers;
        let (flex_pt, flex_ssrc) = match self.negotiated.video_fec {
            Some(NegotiatedVideoFec::FlexFec {
                payload_type,
                remote_ssrc,
                ..
            }) => (Some(payload_type), remote_ssrc),
            _ => (None, None),
        };
        if self.ingress.retired_sources.contains(ssrc, now)
            || audio.is_some_and(|a| a.ssrc == ssrc)
            || layers.iter().any(|l| l.local_rx_ssrc == ssrc)
            || video.and_then(|v| v.rtx).is_some_and(|r| r.ssrc == ssrc)
            || (flex_pt != Some(pt)
                && (flex_ssrc == Some(ssrc)
                    || video.is_some_and(|v| {
                        v.simulcast_layers.iter().any(|l| l.fec_ssrc == Some(ssrc))
                    })))
        {
            return;
        }
        // RFC 4588 uses its own sequence space. An RTX padding probe can
        // precede the first media packet (FID) or supply the initial
        // repaired RID binding. Never put it in the primary reorder window.
        if let Some(video) = &self.negotiated.video
            && let Some(rtx) = video.rtx
            && pt == rtx.payload_type
        {
            let video_pt = video.payload_type;
            if header_mid.is_none_or(|mid| mid == video.mid)
                && let Some(layer_idx) =
                    self.resolve_rtx_layer_index(&pkt, header_repaired_rid, video_pt)
            {
                let layer = &self.ingress.video_layers[layer_idx];
                match self.mux_engine.process_inbound_rtx(
                    layer.local_rx_ssrc,
                    layer.primary_ssrc,
                    video_pt,
                    &pkt,
                    now,
                    |osn| layer.repair_slot(osn),
                ) {
                    InboundRtxResult::PaddingProbe => {
                        self.obs.on_rtx_rx(true);
                    }
                    InboundRtxResult::Discarded => self.obs.on_rtx_rx(false),
                    InboundRtxResult::Malformed => {}
                    InboundRtxResult::Recovered {
                        packet: recovered_pkt,
                        ..
                    } => {
                        self.obs.on_rtx_rx(false);
                        self.push_layer_rtp_packet(now, layer_idx, recovered_pkt);
                    }
                }
            }
            return;
        }

        if layers.iter().any(|l| l.rtx_ssrc == Some(ssrc)) {
            return;
        }
        let on_video = layers.iter().any(|l| l.primary_ssrc == Some(ssrc));
        let on_audio = self.ingress.remote_audio_ssrc == Some(ssrc);
        let is_video_pt = video.is_some_and(|v| v.payload_type == pt)
            || matches!(self.negotiated.video_fec,
                Some(NegotiatedVideoFec::RedUlpFec { red_pt, .. }) if red_pt == pt)
            || flex_pt == Some(pt);
        if (is_video_pt && on_audio)
            || (!is_video_pt && on_video)
            || (flex_pt == Some(pt)
                && (on_video || video.is_none_or(|v| header_mid.is_some_and(|m| m != v.mid))))
            || (is_video_pt
                && header_rid.is_some_and(|rid| {
                    self.negotiated_rid_index(rid)
                        .is_none_or(|idx| on_video && layers[idx].primary_ssrc != Some(ssrc))
                }))
        {
            return;
        }
        if pkt.is_padding_only() {
            self.receive_padding(now, pkt, header_mid);
            return;
        }

        // Route inbound FlexFEC-03 repair packets to the matching per-layer FecReceiver.
        if let Some(NegotiatedVideoFec::FlexFec { payload_type, .. }) = self.negotiated.video_fec
            && pt == payload_type
            && self.ingress.has_video_fec
        {
            let fec = match FlexFecPacket::decode_exact(pkt.payload.clone()) {
                Ok(fec) => fec,
                Err(error) => {
                    if let Some(count) = self.ingress.fec_failures.record() {
                        self.diagnostics.push(super::PeerDiagnostic::FlexFec {
                            report: yams_diagnostics::DiagnosticReport::capture(&error)
                                .with_fallback(error.diagnostic_or("rtp.fec_packet")),
                            ssrc: pkt.header.ssrc,
                            pt,
                            sequence: pkt.header.sequence_number,
                            count,
                        });
                    }
                    return;
                }
            };
            let protected_ssrc = fec.protected_ssrc;
            let Some(layer_idx) = self
                .ingress
                .video_layers
                .iter()
                .position(|l| l.primary_ssrc == Some(protected_ssrc))
            else {
                let any_bound = self
                    .ingress
                    .video_layers
                    .iter()
                    .any(|l| l.primary_ssrc.is_some());
                if any_bound && let Some(count) = self.ingress.fec_failures.record() {
                    self.diagnostics
                        .push(super::PeerDiagnostic::UnknownMediaSsrc {
                            protected_ssrc,
                            pt,
                            sequence: pkt.header.sequence_number,
                            count,
                        });
                }
                return;
            };
            let expected = self.negotiated.video.as_ref().and_then(|v| {
                if v.simulcast_layers.is_empty() {
                    flex_ssrc
                } else {
                    v.simulcast_layers.get(layer_idx).and_then(|l| l.fec_ssrc)
                }
            });
            if expected.is_some_and(|id| id != ssrc) {
                return;
            }
            let local_rx_ssrc = self.ingress.video_layers[layer_idx].local_rx_ssrc;
            let raw_len = pkt.encoded_len() as u64;
            let Some(fec_rx) = self.ingress.video_layers[layer_idx].fec_rx.as_mut() else {
                return;
            };
            match fec_rx.stage_flexfec(fec, raw_len) {
                Ok(recovered) => {
                    self.mux_engine
                        .record_fec_packet_rx(local_rx_ssrc, 1, raw_len);
                    for rec in recovered {
                        self.push_layer_fec(now, layer_idx, rec);
                    }
                }
                Err(error) => {
                    if let Some(count) = self.ingress.fec_failures.record() {
                        self.diagnostics
                            .push(super::PeerDiagnostic::RejectedFlexFec {
                                report: yams_diagnostics::DiagnosticReport::capture(&error)
                                    .with_fallback(error.diagnostic_or("rtp.fec_packet")),
                                ssrc: pkt.header.ssrc,
                                protected_ssrc,
                                pt,
                                sequence: pkt.header.sequence_number,
                                count,
                            });
                    }
                }
            }
            return;
        }

        // Unwrap inbound video RED/ULPFEC per media layer when negotiated.
        let (pkt, red_video) = if let Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) =
            self.negotiated.video_fec
            && pt == red_pt
            && self.ingress.has_video_fec
        {
            let Some(video) = &self.negotiated.video else {
                return;
            };
            if header_mid.is_some_and(|mid| mid != video.mid)
                || self.ingress.remote_audio_ssrc == Some(pkt.header.ssrc)
                || self
                    .ingress
                    .video_layers
                    .iter()
                    .any(|l| l.rtx_ssrc == Some(pkt.header.ssrc))
            {
                return;
            }
            let input = match PreparedRed::video(&pkt, video.payload_type, ulpfec_pt) {
                Ok(input) => input,
                Err(error) => {
                    if let Some(count) = self.ingress.fec_failures.record() {
                        self.diagnostics.push(super::PeerDiagnostic::VideoRed {
                            report: yams_diagnostics::DiagnosticReport::capture(&error)
                                .with_fallback(error.diagnostic_or("rtp.fec_packet")),
                            ssrc: pkt.header.ssrc,
                            pt,
                            sequence: pkt.header.sequence_number,
                            count,
                        });
                    }
                    return;
                }
            };
            let layer_idx = match self
                .ingress
                .video_layers
                .iter()
                .position(|l| l.primary_ssrc == Some(pkt.header.ssrc))
            {
                Some(idx) => {
                    if header_rid.is_some_and(|rid| self.negotiated_rid_index(rid) != Some(idx)) {
                        return;
                    }
                    idx
                }
                None => {
                    // A repair must never replace a source and its reorder window.
                    if !input.has_primary() {
                        return;
                    }
                    let Some(idx) =
                        self.resolve_primary_layer_index(now, pkt.header.ssrc, header_rid)
                    else {
                        return;
                    };
                    idx
                }
            };
            let local_rx_ssrc = self.ingress.video_layers[layer_idx].local_rx_ssrc;
            let Some(fec_rx) = self.ingress.video_layers[layer_idx].fec_rx.as_mut() else {
                return;
            };
            let before = fec_rx.stats();
            match fec_rx.stage_red(input) {
                Ok((primary, recovered)) => {
                    let after = fec_rx.stats();
                    let pkt_delta = after.fec_packets_rx.saturating_sub(before.fec_packets_rx);
                    let byte_delta = after.fec_bytes_rx.saturating_sub(before.fec_bytes_rx);
                    if pkt_delta > 0 {
                        self.mux_engine
                            .record_fec_packet_rx(local_rx_ssrc, pkt_delta, byte_delta);
                    }
                    let Some(primary) = primary else {
                        if self.ingress.video_layers[layer_idx]
                            .repair_slot(pkt.header.sequence_number)
                            != RepairSlot::OutsideWindow
                        {
                            self.mux_engine
                                .record_primary_receipt(local_rx_ssrc, &pkt, now);
                        }
                        for rec in recovered {
                            self.push_layer_fec(now, layer_idx, rec);
                        }
                        // This validated RED parity packet shares the primary
                        // sequence space, unlike a FlexFEC repair stream.
                        self.push_layer_parity(now, layer_idx, pkt);
                        return;
                    };
                    (primary, Some((layer_idx, recovered, Some(pkt))))
                }
                Err(error) => {
                    if let Some(count) = self.ingress.fec_failures.record() {
                        self.diagnostics.push(super::PeerDiagnostic::Ulpfec {
                            report: yams_diagnostics::DiagnosticReport::capture(&error)
                                .with_fallback(error.diagnostic_or("rtp.fec_packet")),
                            ssrc: pkt.header.ssrc,
                            pt,
                            sequence: pkt.header.sequence_number,
                            count,
                        });
                    }
                    return;
                }
            }
        } else {
            (pkt, None)
        };

        if let Some(af) = self.negotiated.audio_fec
            && red_video.is_none()
            && let Some(a) = self.negotiated.audio.as_ref()
            && (pt == af.red_pt || pt == a.payload_type)
        {
            if header_mid.is_none_or(|mid| mid == a.mid) && !on_video {
                self.receive_whip_audio_red(now, pkt, a.ssrc, a.payload_type);
            }
            return;
        }

        let pt = pkt.header.payload_type();
        let ssrc = pkt.header.ssrc;

        let is_video = self
            .negotiated
            .video
            .as_ref()
            .is_some_and(|v| v.payload_type == pt && header_mid.is_none_or(|m| m == v.mid));
        let audio = self
            .negotiated
            .audio
            .as_ref()
            .filter(|a| !is_video && header_mid.is_none_or(|m| m == a.mid));
        let is_dtmf = audio
            .and_then(|a| a.telephone_event.as_ref())
            .is_some_and(|te| te.payload_type == pt);
        if is_dtmf
            && let Some(expected_ssrc) = self.ingress.remote_audio_ssrc
            && expected_ssrc != ssrc
        {
            if let Some(count) = self.ingress.rejected_audio.record() {
                self.diagnostics.push(super::PeerDiagnostic::DtmfSsrc {
                    ssrc,
                    expected_ssrc,
                    count,
                });
            }
            return;
        }
        let local_audio_ssrc = audio
            .filter(|a| a.payload_type == pt || is_dtmf)
            .map(|a| a.ssrc);

        if is_video && let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) {
            // on_red_packet already cached the decoded primary and retried
            // pending repairs, even when it returned zero recovered packets.
            let (layer_idx, recovered, wire) = if let Some(decoded) = red_video {
                decoded
            } else {
                let Some(idx) = self.resolve_primary_layer_index(now, ssrc, header_rid) else {
                    return;
                };
                let recovered = self.ingress.video_layers[idx]
                    .fec_rx
                    .as_mut()
                    .map(|rx| rx.stage_media_packet(&pkt))
                    .unwrap_or_default();
                (idx, recovered, None)
            };
            let local_rx_ssrc = self.ingress.video_layers[layer_idx].local_rx_ssrc;
            if self.ingress.remote_video_ssrc.is_none() || layer_idx == 0 {
                self.ingress.remote_video_ssrc = Some(ssrc);
            }
            if !self.mux_engine.has_track(ssrc) {
                let codec_label = self
                    .negotiated
                    .video
                    .as_ref()
                    .map_or(RtpVideoCodec::H264, |v| v.codec)
                    .as_sdp_name();
                self.mux_engine
                    .add_track(ssrc, 90_000, 2_000_000, None, 256);
                self.mux_engine.set_track_codec(ssrc, pt, codec_label);
                if self.negotiated.video_fec.is_some() {
                    self.mux_engine.set_nack_holdoff(ssrc, FEC_NACK_HOLDOFF);
                }
            }
            let wire = wire.as_ref().unwrap_or(&pkt);
            let layer = &self.ingress.video_layers[layer_idx];
            // On startup, the first *admitted* media might be an older
            // recovery. Let it anchor loss before observing the wire primary.
            let startup = !layer.continuity.has_primary() && !recovered.is_empty();
            let delayed = if !startup && layer.early_padding.is_empty() {
                self.mux_engine.record_incoming_primary(wire, now);
                self.mux_engine
                    .record_remote_rtp_for_receiver(local_rx_ssrc, wire, now);
                None
            } else {
                // RTCP probation needs to see confirmed padding before the
                // wire packet that exposed its slot.
                if !startup {
                    self.mux_engine.observe_primary_sequence(
                        ssrc,
                        wire.header.sequence_number,
                        now,
                    );
                }
                Some(wire.clone())
            };
            for (primary, packet) in ordered_with_primary(pkt, recovered) {
                if primary {
                    if startup {
                        self.mux_engine.observe_primary_sequence(
                            ssrc,
                            packet.header.sequence_number,
                            now,
                        );
                    }
                    self.push_layer_rtp_packet(now, layer_idx, packet);
                } else {
                    self.push_layer_fec(now, layer_idx, packet);
                }
            }
            if let Some(wire) = delayed {
                self.mux_engine
                    .record_primary_receipt(local_rx_ssrc, &wire, now);
            }
            if !self.ingress.initial_remb_sent && self.send_initial_remb(now, local_v_ssrc) {
                self.ingress.initial_remb_sent = true;
            }
            if self.mux_engine.has_pending_loss(ssrc) {
                let _ = self.maybe_send_layer_nack(now, layer_idx);
            }
        } else if let Some(local_a_ssrc) = local_audio_ssrc {
            self.receive_plain_audio(now, local_a_ssrc, pkt);
        }
    }

    fn push_layer_parity(&mut self, now: Instant, layer_idx: usize, packet: RtpTrivialPacket) {
        let layer = &mut self.ingress.video_layers[layer_idx];
        if !layer.continuity.has_primary() {
            if let Some(rx) = layer.fec_rx.as_mut() {
                rx.defer_parity(packet);
            }
            return;
        }
        let (remote, seq) = (packet.header.ssrc, packet.header.sequence_number);
        if layer.primary_ssrc == Some(remote)
            && self
                .mux_engine
                .admit_repair(remote, seq, layer.repair_slot(seq))
            && self.push_layer_rtp_packet(now, layer_idx, packet)
        {
            self.mux_engine.observe_primary_sequence(remote, seq, now);
        }
    }

    fn push_layer_fec(&mut self, now: Instant, layer_idx: usize, packet: RtpTrivialPacket) {
        let layer = &self.ingress.video_layers[layer_idx];
        let (remote, seq) = (packet.header.ssrc, packet.header.sequence_number);
        if layer.primary_ssrc != Some(remote)
            || !self
                .mux_engine
                .admit_repair(remote, seq, layer.repair_slot(seq))
        {
            return;
        }
        if self.push_layer_rtp_packet(now, layer_idx, packet.clone()) {
            let layer = &mut self.ingress.video_layers[layer_idx];
            if let Some(rx) = layer.fec_rx.as_mut() {
                rx.commit_recovery(&packet);
            }
            self.mux_engine
                .mark_fec_repaired(layer.local_rx_ssrc, remote, seq);
            self.obs.on_fec_recovered(1);
        }
    }

    fn push_layer_rtp_packet(
        &mut self,
        now: Instant,
        layer_idx: usize,
        pkt: RtpTrivialPacket,
    ) -> bool {
        let layer = &mut self.ingress.video_layers[layer_idx];
        let first = !layer.continuity.has_primary();
        let (ssrc, sequence) = (pkt.header.ssrc, pkt.header.sequence_number);
        let (accepted, mut ordered) = layer.enqueue(now, pkt, &mut self.diagnostics);
        if accepted {
            for (arrival, probe) in layer.take_early_padding(now, ssrc, sequence) {
                let (inserted, released) = layer.enqueue(now, probe.clone(), &mut self.diagnostics);
                if inserted {
                    self.mux_engine.record_incoming_primary(&probe, arrival);
                    self.mux_engine.record_remote_rtp_for_receiver(
                        layer.local_rx_ssrc,
                        &probe,
                        arrival,
                    );
                }
                ordered.extend(released);
            }
        }
        self.feed_layer_sequencer(now, layer_idx, ordered);
        let layer = &mut self.ingress.video_layers[layer_idx];
        if first
            && layer.continuity.has_primary()
            && let Some(rx) = layer.fec_rx.as_mut()
        {
            let mut deferred = rx.take_deferred_parity().peekable();
            if deferred.peek().is_some() {
                // A first FEC candidate commits its recovery counter only
                // after this method returns. Earlier parity must not select
                // the feedback origin in the meantime.
                self.mux_engine
                    .observe_primary_sequence(ssrc, sequence, now);
            }
            for repair in deferred {
                self.push_layer_parity(now, layer_idx, repair);
            }
        }
        accepted
    }

    pub(super) fn feed_layer_sequencer(
        &mut self,
        now: Instant,
        layer_idx: usize,
        packets: Vec<RtpTrivialPacket>,
    ) {
        for pkt in packets {
            let layer_tag = self.ingress.video_layers[layer_idx].layer_id.clone();
            let (items, started) = {
                let layer = &mut self.ingress.video_layers[layer_idx];
                if layer
                    .continuity
                    .gap_before(pkt.header.sequence_number)
                    .is_some()
                {
                    layer.first_fragment = None;
                }
                if !layer.continuity.admit(&pkt, layer.video_sequencer.as_mut()) {
                    continue;
                }
                // Keep the first fragment's arrival time only for this candidate
                // timestamp. RTX and primary packets share this ordered path.
                let timestamp = pkt.header.timestamp;
                let marker = pkt.header.marker;
                let started = layer
                    .first_fragment
                    .filter(|(ts, _)| *ts == timestamp)
                    .map_or(now, |(_, at)| at);
                let pending = layer.ts_anchor.is_none() && !marker && !pkt.payload.is_empty();
                let drain = depacketize(
                    layer.video_sequencer.as_mut(),
                    pkt,
                    &mut layer.rejected_packets,
                    Some(layer_idx),
                    &mut self.diagnostics,
                );
                layer.first_fragment = (pending && !drain.rejected).then_some((timestamp, started));
                (drain.ready, started)
            };
            for item in items {
                let config = match rtp_adapter::extract_inband_video_config(
                    &item,
                    self.ingress.video_layers[layer_idx]
                        .last_config_sig
                        .as_deref(),
                ) {
                    Ok(config) => config,
                    Err(error) => {
                        if let Some(count) =
                            self.ingress.video_layers[layer_idx].rejected_units.record()
                        {
                            self.diagnostics.push(super::PeerDiagnostic::Configuration {
                                report: yams_diagnostics::DiagnosticReport::capture(&error)
                                    .with_fallback(error.diagnostic_or("rtp.configuration")),
                                video_layer: layer_idx,
                                rtp_timestamp: item.rtp_timestamp(),
                                count,
                            });
                        }
                        continue;
                    }
                };
                if let Some((sig, config_frame)) = config {
                    if let MediaFrame::VideoConfig { ref config, .. } = config_frame
                        && let Some((w, h)) = config.dimensions()
                    {
                        self.ingress.video_layers[layer_idx].width = Some(w);
                        self.ingress.video_layers[layer_idx].height = Some(h);
                    }
                    self.ingress.video_layers[layer_idx].last_config_sig = Some(sig);
                    self.obs.on_sps_pps_updated();
                    self.ingress.sync.push(
                        now,
                        self.ingress.video_layers[layer_idx].primary_ssrc,
                        None,
                        config_frame.with_video_layer(layer_tag.clone()),
                        &mut self.events,
                        &mut self.diagnostics,
                    );
                }
                let layer = &mut self.ingress.video_layers[layer_idx];
                let timestamp = item.rtp_timestamp();
                let clock = layer.ts_anchor.get_or_insert_with(|| {
                    let epoch = *self.ingress.session_media_epoch.get_or_insert(started);
                    rtp_adapter::RtpMediaClock::new(
                        timestamp,
                        started.saturating_duration_since(epoch).as_nanos() as u64,
                    )
                });
                let Some(frame) = clock.frame(item, 90_000) else {
                    continue;
                };
                if !layer.continuity.accept_frame(&frame) {
                    continue;
                }
                let frame = frame.with_video_layer(layer_tag.clone());
                self.ingress.sync.push(
                    now,
                    layer.primary_ssrc,
                    Some(timestamp),
                    frame,
                    &mut self.events,
                    &mut self.diagnostics,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rtp_formats::{codec::vp8::RtpVp8Sequencer, header::RtpHeaderBuilder};
    use tokio_util::bytes::Bytes;

    use super::*;
    use wire_codec::WireEncode;

    #[test]
    fn only_valid_opus_can_establish_or_replace_the_whip_clock() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let now = Instant::now();
        let mut ingress = WhipIngress {
            sync: WhipSync::default(),
            retired_sources: RtpSourceRetirement::default(),
            video_layers: vec![],
            remote_video_ssrc: None,
            remote_audio_ssrc: Some(42),
            has_video_fec: false,
            audio_fec_rx: None,
            fec_failures: FailureCount::default(),
            twcc_receiver: TwccReceiver::with_epoch(now),
            audio: Some(
                InboundAudio::new(
                    RtpTrackSpec::negotiated(
                        rtp_formats::payload_types::RtpAudioCodec::Opus,
                        111,
                        48_000,
                        Some(2),
                        None,
                    )
                    .unwrap(),
                    None,
                    &mut VecDeque::new(),
                )
                .unwrap(),
            ),
            rejected_audio: FailureCount::default(),
            session_media_epoch: None,
            initial_remb_sent: false,
        };
        let mut events = VecDeque::new();
        let mut diagnostics = crate::engine::PeerDiagnostics::default();
        let packet = |ssrc, sequence, timestamp, payload| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(111u8.try_into().unwrap())
                    .ssrc(ssrc)
                    .sequence_number(sequence)
                    .timestamp(timestamp)
                    .build(),
                Bytes::from_static(payload),
            )
        };
        ingress.receive_audio(
            now,
            packet(42, 1, 48_000, &[0x03]),
            &mut events,
            &mut diagnostics,
        );
        ingress.receive_audio(
            now,
            packet(42, 2, 48_960, &[]),
            &mut events,
            &mut diagnostics,
        );
        assert!(ingress.session_media_epoch.is_none());
        assert!(events.is_empty());
        ingress.receive_audio(
            now,
            packet(42, 8, 0, &[0xfc, 1]),
            &mut events,
            &mut diagnostics,
        );
        ingress.receive_audio(
            now,
            packet(7, 1, 48_000, &[0x03]),
            &mut events,
            &mut diagnostics,
        );
        assert_eq!(ingress.remote_audio_ssrc, Some(42));
        ingress.receive_audio(
            now,
            packet(42, 9, 960, &[0xfc, 2]),
            &mut events,
            &mut diagnostics,
        );
        ingress.receive_audio(
            now + std::time::Duration::from_millis(55),
            packet(7, 2, 59_000, &[0xfc, 3]),
            &mut events,
            &mut diagnostics,
        );
        assert_eq!(ingress.remote_audio_ssrc, Some(7));
        let pts: Vec<_> = events
            .into_iter()
            .map(|event| {
                let WebRtcPeerEvent::IngressMediaFrame(frame) = event else {
                    panic!("expected media")
                };
                frame.get_presentation_timestamp_ns()
            })
            .collect();
        assert_eq!(pts, [0, 20_000_000, 55_000_000]);
        assert_eq!(ingress.rejected_audio.total(), 2);
        assert!(!logs.contents().contains("rtp.depacketize"));
        crate::session::report_peer_diagnostics(&mut diagnostics);
        let output = logs.contents();
        assert_eq!(output.matches("rtp.depacketize").count(), 2, "{output}");
        for expected in [
            "ssrc=7",
            "pt=111",
            "sequence=1",
            "rtp_timestamp=48000",
            "rtp.opus_frame",
            "wire.unexpected_eof",
            "needed=1",
            "remaining=0",
        ] {
            assert!(output.contains(expected), "{output}");
        }
    }

    #[test]
    fn buffered_whip_release_reports_the_error_and_delivers_the_good_frame() {
        let mut sequencer = RtpVp8Sequencer::new(16, 2);
        let mut failures = FailureCount::default();
        let packet = |sequence, payload| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(Default::default())
                    .sequence_number(sequence)
                    .timestamp(u32::from(sequence))
                    .marker(true)
                    .build(),
                Bytes::from_static(payload),
            )
        };
        let mut diagnostics = crate::engine::PeerDiagnostics::default();
        let bad = packet(5, &[0x80]);
        let good = packet(6, &[0x10, 0x31, 0, 0, 0x55]);
        assert!(
            depacketize(
                &mut sequencer,
                bad,
                &mut failures,
                Some(0),
                &mut diagnostics
            )
            .ready
            .is_empty()
        );
        assert_eq!(failures.total(), 0);
        let Depacketized { ready, rejected } = depacketize(
            &mut sequencer,
            good,
            &mut failures,
            Some(0),
            &mut diagnostics,
        );
        assert!(rejected);
        assert_eq!(failures.total(), 1);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].get_sequence_number(), 6);
        assert!(sequencer.try_dump().is_empty());
    }

    fn whip_simulcast(t0: Instant, use_flex: bool, codec: RtpVideoCodec) -> WebRtcPeerEngine {
        whip_peer(t0, use_flex, codec, |_| {})
    }

    fn whip_peer(
        t0: Instant,
        use_flex: bool,
        codec: RtpVideoCodec,
        configure: impl FnOnce(&mut NegotiatedSession),
    ) -> WebRtcPeerEngine {
        use webrtc_formats::sdp_extension::rfc8830::MsidSemantic;

        use crate::negotiate::{
            NegotiatedAudioFec, NegotiatedExtMap, NegotiatedSimulcastLayer, NegotiatedTrack,
            NegotiatedVideoFec,
        };
        use rtp_formats::payload_types::RtpAudioCodec;

        let video_fec = if use_flex {
            NegotiatedVideoFec::FlexFec {
                payload_type: 118,
                ssrc: 0x9000,
                remote_ssrc: Some(0x9001),
                repair_window_us: 200_000,
            }
        } else {
            NegotiatedVideoFec::RedUlpFec {
                red_pt: 116,
                ulpfec_pt: 117,
            }
        };
        let mut negotiated = crate::negotiate::NegotiatedSession {
            role: SessionRole::WhipPublish,
            local_cname: "test-whip".into(),
            local_ice: crate::negotiate::LocalIce {
                bundle_tag: "0".into(),
                attributes: Default::default(),
            },
            remote_ufrag: "u".into(),
            remote_pwd: "p".into(),
            remote_fingerprint: None,
            remote_candidates: vec![],
            dtls_setup: webrtc_formats::sdp_extension::rfc8122::SetupRole::Passive,
            transport_cc: false,
            rtcp_rsize: true,
            extmap: NegotiatedExtMap::default(),
            msid_semantic: MsidSemantic::wms_empty(),
            video: Some(NegotiatedTrack {
                mid: "0".into(),
                payload_type: 96,
                remote_source: None,
                clock_rate: 90_000,
                channels: None,
                ssrc: 0x5000,
                remote_ssrc: Some(0x1111),
                codec,
                fmtp: None,
                rtx: None,
                telephone_event: None,
                msids: vec![],
                rids: vec![],
                simulcast: None,
                simulcast_layers: vec![
                    NegotiatedSimulcastLayer {
                        rid: "l".into(),
                        paused: false,
                        max_width: None,
                        max_height: None,
                        max_br: None,
                        ssrc: Some(0x1111),
                        rtx_ssrc: None,
                        fec_ssrc: use_flex.then_some(0x9001),
                    },
                    NegotiatedSimulcastLayer {
                        rid: "h".into(),
                        paused: false,
                        max_width: None,
                        max_height: None,
                        max_br: None,
                        ssrc: Some(0x2222),
                        rtx_ssrc: None,
                        fec_ssrc: use_flex.then_some(0x9002),
                    },
                ],
            }),
            audio: Some(NegotiatedTrack {
                mid: "1".into(),
                payload_type: 111,
                remote_source: None,
                clock_rate: 48_000,
                channels: Some(2),
                ssrc: 0x6000,
                remote_ssrc: Some(0x3333),
                codec: RtpAudioCodec::Opus,
                fmtp: None,
                rtx: None,
                telephone_event: None,
                msids: vec![],
                rids: vec![],
                simulcast: None,
                simulcast_layers: vec![],
            }),
            video_fec: Some(video_fec),
            audio_fec: Some(NegotiatedAudioFec { red_pt: 63 }),
            datachannel: None,
            answer_sdp: String::new(),
        };
        configure(&mut negotiated);
        open_whip_peer(t0, negotiated)
    }

    fn open_whip_peer(t0: Instant, negotiated: NegotiatedSession) -> WebRtcPeerEngine {
        use crate::{
            cert::ServerCertificate,
            ice::{IceAgent, IceAgentConfig, IceRole},
            obs::WebRtcSessionObs,
            types::IceMode,
        };
        use rtp_session::clock::ClockAnchor;
        use std::time::{Duration, UNIX_EPOCH};

        let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
        let cert = ServerCertificate::generate().unwrap();
        let ice = IceAgent::new(t0, IceAgentConfig::default());
        let hub = observability::ObservabilityHub::noop();
        let obs = WebRtcSessionObs::register(
            &hub,
            "sim-fec".into(),
            "live/sim".into(),
            IceMode::Lite,
            IceRole::Controlled,
            &negotiated,
            &[],
            8080,
        );
        let mut engine = WebRtcPeerEngine::new(
            "sim-fec".into(),
            anchor,
            ice,
            cert.dtls_cert,
            negotiated,
            (vec![], None),
            obs,
        )
        .unwrap();
        while engine.pop_event().is_some() {}
        engine
    }

    fn whip_rtx_peer(now: Instant, fid: Option<u32>) -> WebRtcPeerEngine {
        whip_rtx_layers(now, fid, fid.is_none())
    }

    fn whip_rtx_layers(now: Instant, fid: Option<u32>, simulcast: bool) -> WebRtcPeerEngine {
        whip_peer(now, false, RtpVideoCodec::H264, |session| {
            session.extmap.mid = Some(1);
            session.extmap.repaired_rtp_stream_id = Some(11);
            session.video_fec = None;
            let video = session.video.as_mut().unwrap();
            video.rtx = Some(crate::negotiate::NegotiatedRtx {
                payload_type: 103,
                remote_source: None,
                ssrc: 0x5001,
                remote_ssrc: fid,
                rtx_time_ms: Some(3000),
            });
            if simulcast {
                use webrtc_formats::sdp_extension::rfc8851::Rid;
                video.rids = vec![Rid::send("l"), Rid::send("h")];
            } else {
                video.simulcast_layers.clear();
            }
        })
    }

    fn rtx_probe(ssrc: u32, mid: &'static [u8], rid: Option<&'static [u8]>) -> RtpTrivialPacket {
        use rtp_formats::header::{RtpHeaderExtension, RtpHeaderExtensionEntry};

        let mut entries = vec![RtpHeaderExtensionEntry {
            id: 1,
            payload: Bytes::from_static(mid),
        }];
        if let Some(rid) = rid {
            entries.push(RtpHeaderExtensionEntry {
                id: 11,
                payload: Bytes::from_static(rid),
            });
        }
        let header = RtpHeaderBuilder::new(103u8.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(11)
            .extension(RtpHeaderExtension::from_entries(&entries).unwrap())
            .build();
        RtpTrivialPacket::new(header, Bytes::new()).with_padding(16)
    }

    fn assert_rtx_probes(
        engine: &WebRtcPeerEngine,
        now: Instant,
        index: usize,
        primary: u32,
        rtx: Option<u32>,
        count: u64,
    ) {
        let layer = &engine.ingress.video_layers[index];
        assert_eq!(layer.primary_ssrc, Some(primary));
        assert_eq!(layer.rtx_ssrc, rtx);
        let track = engine
            .mux_engine
            .inspect_inbound_track(layer.local_rx_ssrc, layer.primary_ssrc, now)
            .unwrap();
        assert_eq!(track.rtx_ssrc, rtx);
        assert_eq!(track.rtx_packets_rx, count);
        assert_eq!(track.rtx_padding_pkts, count);
        assert_eq!(track.rtx_repaired_pkts, 0);
    }

    #[test]
    fn whip_rtx_padding_counts_static_fid_before_first_media() {
        let now = Instant::now();
        let mut engine = whip_rtx_peer(now, Some(0x4444));
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x4444, b"0", None));
        assert_rtx_probes(&engine, now, 0, 0x1111, Some(0x4444), 1);
        // A matching SSRC cannot override the wrong MID. An unknown probe
        // cannot replace a negotiated FID, even on a single video track.
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x4444, b"1", None));
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x5555, b"0", None));
        assert_rtx_probes(&engine, now, 0, 0x1111, Some(0x4444), 1);
        assert!(!engine.ingress.video_layers[0].continuity.has_primary());
        assert!(engine.ingress.session_media_epoch.is_none());
        assert!(engine.ingress.next_gap_timeout().is_none());
        assert!(engine.pop_event().is_none());
    }

    #[test]
    fn whip_rtx_padding_binds_repaired_rid_without_filling_a_primary_gap() {
        let now = Instant::now();
        let mut engine = whip_rtx_peer(now, None);
        let media = |seq| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(96u8.try_into().unwrap())
                    .ssrc(0x1111)
                    .sequence_number(seq)
                    .timestamp(u32::from(seq) * 900)
                    .marker(true)
                    .build(),
                Bytes::from_static(&[0x65, 0x88, 0x84, 0, 0x10]),
            )
        };
        engine.handle_incoming_whip_rtp(now, media(10));
        while engine.pop_event().is_some() {}
        engine.handle_incoming_whip_rtp(now, media(12));
        let gap = engine
            .ingress
            .next_gap_timeout()
            .expect("missing primary 11");
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x4444, b"0", Some(b"l")));
        assert_rtx_probes(&engine, now, 0, 0x1111, Some(0x4444), 1);
        assert_rtx_probes(&engine, now, 1, 0x2222, None, 0);
        assert_eq!(engine.ingress.next_gap_timeout(), Some(gap));
        assert!(engine.pop_event().is_none());

        // The RTX sequence 11 is unrelated to the missing media sequence 11.
        engine.handle_incoming_whip_rtp(now, media(11));
        for _ in 0..2 {
            let Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { frame_info, .. })) =
                engine.pop_event()
            else {
                panic!("expected both reordered primary frames");
            };
            assert_eq!(frame_info.layer_id.as_deref(), Some("l"));
        }
        assert!(engine.ingress.next_gap_timeout().is_none());
        assert!(engine.pop_event().is_none());
    }

    #[test]
    fn whip_rtx_padding_rejects_conflicting_sources_and_layers() {
        let now = Instant::now();
        let mut engine = whip_rtx_peer(now, None);
        for probe in [
            rtx_probe(0x4444, b"1", Some(b"l")),
            rtx_probe(0x1111, b"0", Some(b"l")),
            rtx_probe(0x2222, b"0", Some(b"l")),
            rtx_probe(0x3333, b"0", Some(b"l")),
            rtx_probe(0x4444, b"0", Some(b"unknown")),
        ] {
            engine.handle_incoming_whip_rtp(now, probe);
            assert_rtx_probes(&engine, now, 0, 0x1111, None, 0);
            assert_rtx_probes(&engine, now, 1, 0x2222, None, 0);
        }
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x4444, b"0", Some(b"l")));
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x5555, b"0", Some(b"l")));
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x4444, b"0", Some(b"h")));
        assert_rtx_probes(&engine, now, 0, 0x1111, Some(0x4444), 1);
        assert_rtx_probes(&engine, now, 1, 0x2222, None, 0);
        assert_eq!(engine.ingress.remote_audio_ssrc, Some(0x3333));
        assert!(engine.ingress.next_gap_timeout().is_none());
        assert!(engine.pop_event().is_none());
    }

    fn whip_packet(ssrc: u32, pt: u8, sequence: u16, payload: &'static [u8]) -> RtpTrivialPacket {
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(sequence)
            .timestamp(u32::from(sequence) * 900)
            .marker(true)
            .build();
        let packet = RtpTrivialPacket::new(header, Bytes::from_static(payload));
        if payload.is_empty() {
            packet.with_padding(8)
        } else {
            packet
        }
    }

    fn whip_rtcp(
        engine: &mut WebRtcPeerEngine,
        now: Instant,
        compound: rtp_formats::rtcp::compound_packet::RtcpCompoundPacket,
    ) {
        let raw = compound.encode_to_bytes().unwrap();
        engine
            .handle_media(
                now,
                webrtc_proto::peer::ReceivedMedia {
                    transport_id: crate::transport::TransportId::UdpV4,
                    src_addr: "127.0.0.1:5004".parse().unwrap(),
                    is_rtcp: true,
                    raw_len: raw.len(),
                    plaintext: Ok(raw.to_vec()),
                },
            )
            .unwrap();
    }

    fn whip_sr(engine: &mut WebRtcPeerEngine, now: Instant, ssrc: u32, ts: u32, cname: &str) {
        whip_sr_at_ntp(engine, now, ssrc, ts, cname, 10u64 << 32);
    }

    fn whip_sr_at_ntp(
        engine: &mut WebRtcPeerEngine,
        now: Instant,
        ssrc: u32,
        ts: u32,
        cname: &str,
        ntp: u64,
    ) {
        use rtp_formats::rtcp::{
            RtcpPacket, compound_packet::RtcpCompoundPacket, sdes::RtcpSourceDescriptionPacket,
            sender_report::RtcpSenderReport,
        };
        let compound = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::SenderReport(
                RtcpSenderReport::builder()
                    .ssrc(ssrc)
                    .ntp(ntp.into())
                    .rtp_timestamp(ts)
                    .build(),
            ))
            .packet(RtcpPacket::SourceDescription(
                RtcpSourceDescriptionPacket::builder()
                    .cname(ssrc, cname.to_owned())
                    .unwrap()
                    .build()
                    .unwrap(),
            ))
            .build()
            .unwrap();
        whip_rtcp(engine, now, compound);
    }

    fn whip_opus(seq: u16) -> RtpTrivialPacket {
        let mut packet = whip_packet(0x3333, 111, seq, &[0xfc, 1]);
        packet.header.timestamp = u32::from(seq - 1) * 960;
        packet
    }

    fn whip_sample_times(engine: &mut WebRtcPeerEngine) -> Vec<(bool, u64)> {
        std::iter::from_fn(|| engine.pop_event())
            .filter_map(|event| match event {
                WebRtcPeerEvent::IngressMediaFrame(frame)
                    if matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. }) =>
                {
                    let pts = frame.get_presentation_timestamp_ns();
                    assert_eq!(frame.get_decode_timestamp_ns(), pts);
                    Some((frame.is_video(), pts))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn whip_sr_aligns_first_accepted_units_across_rtp_wrap_before_or_after_rtcp() {
        use std::time::Duration;
        let now = Instant::now();
        for early in [true, false] {
            let mut engine = whip_rtx_layers(now, Some(0x4444), false);
            let reports = |engine: &mut WebRtcPeerEngine, at| {
                // The first audio sample is 1,200 ticks after the SR at
                // 48 kHz, irrespective of its 80 ms network arrival lag.
                whip_sr(engine, at, 0x3333, 0u32.wrapping_sub(1_200), "pair");
                whip_sr(engine, at, 0x1111, 900, "pair");
            };
            if early {
                reports(&mut engine, now);
            }
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
            assert_eq!(whip_sample_times(&mut engine), [(true, 0)]);
            let later = now + Duration::from_millis(80);
            engine.handle_incoming_whip_rtp(later, whip_opus(1));
            if !early {
                reports(&mut engine, later + Duration::from_millis(10));
            }
            engine.handle_incoming_whip_rtp(later + Duration::from_millis(20), whip_opus(2));
            assert_eq!(
                whip_sample_times(&mut engine),
                [(false, 25_000_000), (false, 45_000_000)],
                "early={early}"
            );
        }
    }

    #[test]
    fn whip_sr_rejects_a_late_sample_before_zero_without_rebasing_following_audio() {
        use std::time::Duration;

        let now = Instant::now();
        let later = now + Duration::from_millis(80);
        let mut engine = whip_rtx_layers(now, Some(0x4444), false);
        whip_sr(&mut engine, now, 0x1111, 900, "pair");
        whip_sr(&mut engine, now, 0x3333, 0, "pair");
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
        engine.handle_incoming_whip_rtp(later, whip_opus(1));
        assert_eq!(whip_sample_times(&mut engine), [(true, 0), (false, 0)]);

        // The adapter's 80 ms arrival offset can represent this earlier
        // sample. The common SR timeline has already committed zero.
        let mut early = whip_opus(2);
        early.header.timestamp = 0u32.wrapping_sub(960);
        engine.handle_incoming_whip_rtp(later + Duration::from_millis(20), early);
        engine.handle_incoming_whip_rtp(later + Duration::from_millis(40), whip_opus(3));
        assert_eq!(whip_sample_times(&mut engine), [(false, 40_000_000)]);
        let (omitted, mut samples) = engine.diagnostics().drain();
        assert_eq!(omitted, 0);
        assert!(matches!(
            samples.next(),
            Some(crate::engine::PeerDiagnostic::MediaTimeRange {
                ssrc: 0x3333,
                count: 1
            })
        ));
        assert!(samples.next().is_none());
    }

    #[test]
    fn whip_sr_same_origin_allows_only_the_two_rtp_clocks_rounding_error() {
        use std::time::Duration;
        let now = Instant::now();
        let later = now + Duration::from_millis(80);
        for (video_ticks, audio_ticks, ntp_delta, expected) in [
            // Same report instant at 80.1 ms and 80.044 ms. The independently
            // rounded clocks put the first audio AU just below/above zero.
            (7_209, 3_845, 0, 0),
            (7_204, 3_842, 0, 0),
            // Separate reports 80 ms apart: 32.32 truncation loses one ns.
            (0, 3_840, (80u64 << 32) / 1_000, 0),
            // More than the two half ticks: retain the arrival timeline.
            (7_200, 3_841, 0, 80_000_000),
        ] {
            let mut engine = whip_rtx_layers(now, Some(0x4444), false);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
            engine.handle_incoming_whip_rtp(later, whip_opus(1));
            whip_sr(&mut engine, later, 0x1111, 900 + video_ticks, "pair");
            whip_sr_at_ntp(
                &mut engine,
                later,
                0x3333,
                audio_ticks,
                "pair",
                (10u64 << 32) + ntp_delta,
            );
            engine.handle_incoming_whip_rtp(later + Duration::from_millis(20), whip_opus(2));
            assert_eq!(
                whip_sample_times(&mut engine),
                [(true, 0), (false, expected), (false, expected + 20_000_000)],
                "video={video_ticks}, audio={audio_ticks}, NTP delta={ntp_delta}"
            );
        }
    }

    #[test]
    fn whip_sr_preserves_aggregated_aac_au_times_at_the_negotiated_rate() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_common::audio::AudioConfig;
        use rtp_adapter::sdp::RtpMediaParameters;
        use rtp_formats::payload_types::RtpAudioCodec;
        use std::time::Duration;

        let now = Instant::now();
        let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
            session.video.as_mut().unwrap().simulcast_layers.clear();
            session.audio_fec = None;
            let audio = session.audio.as_mut().unwrap();
            let config = AudioConfig::from(AudioSpecificConfig::parse(&[0x12, 0x10]).unwrap());
            let offer = RtpMediaParameters::from_audio_config(&config).unwrap();
            audio.codec = RtpAudioCodec::Mpeg4Generic;
            audio.clock_rate = 44_100;
            audio.fmtp = Some(offer.fmtp.unwrap().params);
        });
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
        let later = now + Duration::from_millis(90);
        // Two RFC 3640 AUs in the same packet, separated by 1,024 ticks.
        let packet = whip_packet(0x3333, 111, 1, &[0, 32, 0, 8, 0, 8, 0xe0, 0xe0]);
        engine.handle_incoming_whip_rtp(later, packet);
        whip_sr(&mut engine, later, 0x1111, 900, "pair");
        whip_sr(&mut engine, later, 0x3333, 900 - 441, "pair");
        assert_eq!(
            whip_sample_times(&mut engine),
            [
                (true, 0),
                (false, 10_000_000),
                (false, 10_000_000 + 1_024_000_000_000 / 44_100)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn whip_simultaneous_audio_already_delivered_still_belongs_to_the_first_gop() {
        use std::time::Duration;
        use stream_center::{
            events::{PublishRequest, SubscribeRequest},
            stream_center::StreamCenter,
            stream_source::{PlayProtocol, PublishProtocol},
        };
        use stream_types::StreamIdentifier;
        use tokio::time::timeout;
        use tokio_util::sync::CancellationToken;

        let mut center = StreamCenter::new();
        let handle = center.handle();
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(async move { center.run_until(shutdown.cancelled()).await });
        let id = StreamIdentifier::new("live".into(), "pair".into()).unwrap();
        let publisher = handle
            .publish(PublishRequest::new(PublishProtocol::WebRTC, id.clone()))
            .await
            .unwrap();
        let request =
            || SubscribeRequest::current(PlayProtocol::WebRTC, id.clone(), Default::default());
        let mut live = handle.subscribe(request()).await.unwrap();
        let now = Instant::now();
        let mut engine = whip_rtx_layers(now, Some(0x4444), false);
        whip_sr(&mut engine, now, 0x3333, 0, "pair");
        whip_sr(&mut engine, now, 0x1111, 900, "pair");
        engine.handle_incoming_whip_rtp(now, whip_opus(1));

        // An existing subscriber has already consumed the first Opus AU.
        // Neither withholding audio nor changing its committed order is possible.
        while let Some(event) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame) = event {
                publisher.send(frame).await.unwrap();
            }
        }
        let first = timeout(Duration::from_secs(2), live.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(first, MediaFrame::Audio { .. }));
        assert_eq!(first.get_decode_timestamp_ns(), 0);
        assert_eq!(live.delivery_stats().last_sequence, 1);
        engine.handle_incoming_whip_rtp(now + Duration::from_millis(80), whip_rtx_primary(1));
        while let Some(event) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame) = event {
                publisher.send(frame).await.unwrap();
            }
        }
        let key = timeout(Duration::from_secs(2), live.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(key.is_video_key_frame());
        assert_eq!(key.get_decode_timestamp_ns(), 0);
        assert_eq!(live.delivery_stats().last_sequence, 2);
        assert!(live.is_empty());

        let mut late = handle.subscribe(request()).await.unwrap();
        assert!(late.selected_layer().is_none());
        assert_eq!(late.delivery_stats().last_sequence, 2);
        let replay_len = late.delivery_stats().replay_frames;

        // Freeze the first GOP, then cross the sequence barrier before
        // draining it. A new keyframe must not replace the frozen replay.
        let next = now + Duration::from_millis(100);
        engine.handle_incoming_whip_rtp(next, whip_rtx_primary(2));
        engine.handle_incoming_whip_rtp(next, whip_opus(2));
        while let Some(event) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame) = event {
                publisher.send(frame).await.unwrap();
            }
        }
        for (video, pts) in [(true, 10_000_000), (false, 20_000_000)] {
            let frame = timeout(Duration::from_secs(2), live.recv())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(
                (frame.is_video_key_frame(), frame.get_decode_timestamp_ns()),
                (video, pts)
            );
        }
        assert_eq!(live.delivery_stats().last_sequence, 4);
        assert!(live.is_empty());
        let stats = late.delivery_stats();
        assert_eq!(
            (stats.last_sequence, stats.replay_frames, stats.live_frames),
            (4, replay_len, 2)
        );
        let drain = |sub: &mut stream_center::events::Subscription| {
            (0..sub.len())
                .map(|_| sub.try_recv().unwrap().unwrap())
                .filter(|frame| {
                    matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. })
                })
                .map(|frame| (frame.is_video_key_frame(), frame.get_decode_timestamp_ns()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            drain(&mut late),
            [
                (true, 0),
                (false, 0),
                (true, 10_000_000),
                (false, 20_000_000)
            ]
        );
        assert!(late.is_empty());
        let mut latest = handle.subscribe(request()).await.unwrap();
        assert_eq!(latest.delivery_stats().last_sequence, 4);
        assert_eq!(
            drain(&mut latest),
            [(true, 10_000_000), (false, 20_000_000)]
        );
        latest.close().await.unwrap();
        late.close().await.unwrap();
        live.close().await.unwrap();
        publisher.close().await.unwrap();
        stop.cancel();
        task.await.unwrap().unwrap();
    }

    #[test]
    fn whip_sr_anchors_audio_immediately_and_moves_only_the_uncommitted_video() {
        use std::time::Duration;
        let now = Instant::now();
        let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
            let video = session.video.as_mut().unwrap();
            video.simulcast_layers.clear();
            video.remote_ssrc = None;
            session.audio.as_mut().unwrap().remote_ssrc = None;
            session.audio_fec = None;
        });
        // A report must not claim an unannounced source.
        whip_sr(&mut engine, now, 0x7777, 0, "pair");
        whip_sr(&mut engine, now, 0x3333, 0, "pair");
        assert_eq!(engine.ingress.remote_audio_ssrc, None);
        assert_eq!(engine.ingress.video_layers[0].primary_ssrc, None);
        engine.handle_incoming_whip_rtp(now, whip_opus(1));
        let later = now + Duration::from_millis(20);
        engine.handle_incoming_whip_rtp(later, whip_rtx_primary(1));
        assert_eq!(
            engine.ingress.sync.deadline(),
            Some(later + InboundVideoLayer::GAP_WAIT)
        );
        engine.handle_incoming_whip_rtp(later, whip_opus(2));
        engine.handle_incoming_whip_rtp(later, whip_rtx_primary(2));
        assert_eq!(
            whip_sample_times(&mut engine),
            [(false, 0), (false, 20_000_000)]
        );
        whip_sr(
            &mut engine,
            later,
            0x1111,
            900u32.wrapping_sub(4_500),
            "pair",
        );
        engine.handle_incoming_whip_rtp(later, whip_rtx_primary(3));
        assert_eq!(
            whip_sample_times(&mut engine),
            [(true, 50_000_000), (true, 60_000_000), (true, 70_000_000)]
        );
        assert!(engine.ingress.sync.deadline().is_none());
    }

    #[test]
    fn whip_sr_missing_unrelated_or_late_reports_release_the_original_prefix_once() {
        use std::time::Duration;
        let now = Instant::now();
        let later = now + Duration::from_millis(80);
        for report in [None, Some((0x3333, "other")), Some((0x4444, "pair"))] {
            let mut engine = whip_rtx_layers(now, Some(0x4444), false);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
            whip_sr(&mut engine, now, 0x1111, 900, "pair");
            if let Some((source, name)) = report {
                whip_sr(&mut engine, now, source, 0, name);
            }
            engine.handle_incoming_whip_rtp(later, whip_opus(1));
            let deadline = engine.ingress.sync.deadline().unwrap();
            assert_eq!(deadline, later + AUDIO_GAP_WAIT);
            assert!(engine.poll_timeout().is_some_and(|at| at <= deadline));
            engine.handle_incoming_whip_rtp(later + Duration::from_millis(20), whip_opus(2));
            assert_eq!(engine.ingress.sync.deadline(), Some(deadline));
            engine.poll_ingress_gaps(deadline - Duration::from_nanos(1));
            assert_eq!(whip_sample_times(&mut engine), [(true, 0)]);
            // At the deadline, expiry wins even if an SR and timer race.
            if report.is_none() {
                engine.handle_timeout(deadline).unwrap();
            }
            whip_sr(&mut engine, deadline, 0x3333, 0, "pair");
            engine.poll_ingress_gaps(deadline);
            engine.handle_incoming_whip_rtp(deadline, whip_opus(3));
            assert_eq!(
                whip_sample_times(&mut engine),
                [
                    (false, 80_000_000),
                    (false, 100_000_000),
                    (false, 120_000_000)
                ]
            );
            assert_eq!(engine.ingress.sync.deadline(), None);
        }
    }

    #[test]
    fn whip_sr_dtmf_padding_and_rejected_packets_cannot_choose_the_first_sample() {
        use rtp_formats::codec::telephone_event::TelephoneEventFmtp;
        use std::time::Duration;
        let now = Instant::now();
        let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
            session.video.as_mut().unwrap().simulcast_layers.clear();
            session.audio_fec = None;
            session.audio.as_mut().unwrap().telephone_event = Some(NegotiatedTelephoneEvent {
                payload_type: 101,
                clock_rate: 48_000,
                events: TelephoneEventFmtp::implicit_dtmf(),
            });
        });
        whip_sr(&mut engine, now, 0x3333, 0, "pair");
        whip_sr(&mut engine, now, 0x1111, 900, "pair");
        engine.handle_incoming_whip_rtp(now, whip_packet(0x1111, 96, 0, &[]));
        engine.handle_incoming_whip_rtp(now, whip_packet(0x3333, 111, 0, &[0x03]));
        engine.handle_incoming_whip_rtp(now, whip_packet(0x3333, 101, 1, &[5, 0x8a, 0, 160]));
        assert!(matches!(
            engine.pop_event(),
            Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Metadata { metadata, .. }))
                if metadata.dtmf.is_some()
        ));
        assert!(engine.ingress.session_media_epoch.is_none());
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
        engine.handle_incoming_whip_rtp(now + Duration::from_millis(80), whip_opus(2));
        assert_eq!(
            whip_sample_times(&mut engine),
            [(true, 0), (false, 20_000_000)]
        );
    }

    #[test]
    fn whip_sr_cname_change_cannot_reassociate_a_waiting_sample() {
        use std::time::Duration;
        let now = Instant::now();
        let mut engine = whip_rtx_layers(now, Some(0x4444), false);
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
        let later = now + Duration::from_millis(80);
        engine.handle_incoming_whip_rtp(later, whip_opus(1));
        whip_sr(&mut engine, later, 0x1111, 900, "first");
        whip_sr(&mut engine, later, 0x3333, 0, "replacement");
        assert_eq!(whip_sample_times(&mut engine), [(true, 0)]);
        whip_sr(&mut engine, later, 0x1111, 900, "replacement");
        assert_eq!(whip_sample_times(&mut engine), [(false, 80_000_000)]);
        assert_eq!(engine.ingress.sync.deadline(), None);
    }

    fn whip_bye(engine: &mut WebRtcPeerEngine, now: Instant, ssrc: u32) {
        use rtp_formats::rtcp::{
            RtcpPacket, bye::RtcpByePacket, compound_packet::RtcpCompoundPacket,
        };
        let bye = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::Bye(
                RtcpByePacket::builder().ssrc(ssrc).build().unwrap(),
            ))
            .build_reduced()
            .unwrap();
        whip_rtcp(engine, now, bye);
    }

    #[test]
    fn whip_sr_committed_translation_survives_anchor_exit_but_not_a_new_media_clock() {
        use std::time::Duration;
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let mut engine = whip_rtx_layers(now, Some(0x4444), false);
        whip_sr(&mut engine, now, 0x1111, 900, "pair");
        whip_sr(&mut engine, now, 0x3333, 0u32.wrapping_sub(2_400), "pair");
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
        engine.handle_incoming_whip_rtp(at(10), whip_opus(1));
        assert_eq!(
            whip_sample_times(&mut engine),
            [(true, 0), (false, 50_000_000)]
        );
        // Revoking the +40 ms translation here would move audio backwards.
        whip_bye(&mut engine, at(20), 0x1111);
        whip_sr(&mut engine, at(20), 0x3333, 0, "replacement");
        engine.handle_incoming_whip_rtp(at(30), whip_opus(2));
        let mut video = whip_rtx_primary(1);
        video.header.ssrc = 0x5555;
        engine.handle_incoming_whip_rtp(at(80), video);
        engine.handle_incoming_whip_rtp(at(90), whip_opus(3));
        let mut audio = whip_opus(1);
        audio.header.ssrc = 0x6666;
        engine.handle_incoming_whip_rtp(at(110), audio);
        assert_eq!(
            whip_sample_times(&mut engine),
            [
                (false, 70_000_000),
                (true, 80_000_000),
                (false, 90_000_000),
                (false, 110_000_000),
            ]
        );
    }

    #[test]
    fn whip_sr_a_leading_picture_before_zero_cannot_be_clamped_to_the_first_picture() {
        use std::time::Duration;
        let now = Instant::now();
        let mut engine = whip_rtx_layers(now, Some(0x4444), false);
        whip_sr(&mut engine, now, 0x1111, 900, "pair");
        whip_sr(&mut engine, now, 0x3333, 0, "pair");
        engine.handle_incoming_whip_rtp(now, whip_opus(1));
        let later = now + Duration::from_millis(80);
        engine.handle_incoming_whip_rtp(later, whip_rtx_primary(1));
        let mut leading = whip_rtx_primary(2);
        leading.header.timestamp = 0;
        engine.handle_incoming_whip_rtp(later, leading);
        engine.handle_incoming_whip_rtp(later, whip_rtx_primary(3));
        assert_eq!(
            whip_sample_times(&mut engine),
            [(false, 0), (true, 0), (true, 20_000_000)]
        );
    }

    #[test]
    fn whip_sr_a_full_prefix_or_normal_end_releases_every_accepted_unit_once() {
        use media_core::delivery::DeliveryPolicy;
        use std::time::Duration;
        let now = Instant::now();
        let later = now + Duration::from_millis(80);
        let limit = u16::try_from(DeliveryPolicy::live().limits().max_frames()).unwrap();
        for count in [2, limit + 1] {
            let mut engine = whip_rtx_layers(now, Some(0x4444), false);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
            assert_eq!(whip_sample_times(&mut engine), [(true, 0)]);
            for seq in 1..=count {
                engine.handle_incoming_whip_rtp(later, whip_opus(seq));
                if seq <= limit {
                    assert!(engine.pop_event().is_none());
                }
            }
            if count <= limit {
                engine.ingress.sync.finish(&mut engine.events);
            }
            assert_eq!(engine.ingress.sync.deadline(), None);
            engine.ingress.sync.finish(&mut engine.events);
            let times = whip_sample_times(&mut engine);
            assert_eq!(times.len(), usize::from(count));
            for (i, sample) in times.into_iter().enumerate() {
                assert_eq!(sample, (false, 80_000_000 + 20_000_000 * i as u64));
            }
        }
    }

    #[test]
    fn whip_sr_unbound_report_expiry_does_not_consume_the_media_sync_window() {
        use std::time::Duration;
        let now = Instant::now();
        let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
            session.audio.as_mut().unwrap().remote_ssrc = None;
            session.video.as_mut().unwrap().simulcast_layers.clear();
        });
        whip_sr(&mut engine, now, 0x7777, 0, "unrelated");
        let expiry = engine.ingress.sync.deadline().unwrap();
        let start = expiry - Duration::from_millis(10);
        engine.handle_incoming_whip_rtp(start, whip_rtx_primary(1));
        whip_sr(&mut engine, start, 0x1111, 900, "pair");
        // This distinct candidate is only five ms old when 0x7777 expires.
        whip_sr(
            &mut engine,
            start + Duration::from_millis(5),
            0x3333,
            0,
            "pair",
        );
        engine.poll_ingress_gaps(expiry);
        let later = start + Duration::from_millis(80);
        engine.handle_incoming_whip_rtp(later, whip_opus(1));
        assert_eq!(whip_sample_times(&mut engine), [(true, 0), (false, 0)]);
    }

    #[test]
    fn whip_sr_rejects_origins_before_committed_zero_and_stale_early_reports() {
        use std::time::Duration;
        let now = Instant::now();
        for stale in [false, true] {
            let mut engine = whip_rtx_layers(now, Some(0x4444), false);
            whip_sr(&mut engine, now, 0x1111, 900, "pair");
            // A positive SR timestamp projects the first audio AU before zero.
            whip_sr(
                &mut engine,
                now,
                0x3333,
                if stale { 0 } else { 1_200 },
                "pair",
            );
            let start = if stale {
                engine.ingress.sync.deadline().unwrap()
            } else {
                now
            };
            engine.handle_incoming_whip_rtp(start, whip_rtx_primary(1));
            engine.handle_incoming_whip_rtp(start + Duration::from_millis(80), whip_opus(1));
            if stale {
                engine.poll_ingress_gaps(engine.ingress.sync.deadline().unwrap());
            }
            assert_eq!(
                whip_sample_times(&mut engine),
                [(true, 0), (false, 80_000_000)]
            );
            assert_eq!(engine.ingress.sync.deadline(), None);
        }
    }

    #[test]
    fn whip_sr_bye_or_replacement_releases_waiting_units_without_reusing_the_old_clock() {
        use std::time::Duration;
        let now = Instant::now();
        for bye in [false, true] {
            let mut engine = whip_rtx_layers(now, Some(0x4444), false);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
            whip_sr(&mut engine, now, 0x1111, 900, "pair");
            engine.handle_incoming_whip_rtp(now + Duration::from_millis(80), whip_opus(1));
            let later = now + Duration::from_millis(100);
            whip_bye(&mut engine, later, 0x4444);
            assert_eq!(whip_sample_times(&mut engine), [(true, 0)]);
            if bye {
                whip_bye(&mut engine, later, 0x3333);
                assert_eq!(whip_sample_times(&mut engine), [(false, 80_000_000)]);
            }
            let mut replacement = whip_opus(1);
            replacement.header.ssrc = 0x5555;
            engine.handle_incoming_whip_rtp(later, replacement);
            whip_sr(&mut engine, later, 0x3333, 0, "pair");
            whip_sr(&mut engine, later, 0x5555, 0, "pair");
            let mut expected = vec![(false, 100_000_000)];
            if !bye {
                expected.insert(0, (false, 80_000_000));
            }
            assert_eq!(whip_sample_times(&mut engine), expected);
            assert_eq!(engine.ingress.sync.deadline(), None);
        }
    }

    #[test]
    fn whip_sr_audio_only_silent_peer_and_simulcast_never_block_or_duplicate_audio() {
        use std::time::Duration;
        let now = Instant::now();
        let mut audio_only = whip_peer(now, false, RtpVideoCodec::H264, |session| {
            session.video = None;
            session.video_fec = None;
        });
        audio_only.handle_incoming_whip_rtp(now, whip_opus(1));
        assert_eq!(whip_sample_times(&mut audio_only), [(false, 0)]);
        assert_eq!(audio_only.ingress.sync.deadline(), None);

        let mut silent = whip_rtx_layers(now, Some(0x4444), false);
        silent.handle_incoming_whip_rtp(now, whip_opus(1));
        assert_eq!(whip_sample_times(&mut silent), [(false, 0)]);
        let end = silent.ingress.sync.deadline().unwrap();
        silent.poll_ingress_gaps(end);
        assert_eq!(silent.ingress.sync.deadline(), None);
        silent.handle_incoming_whip_rtp(end, whip_opus(2));
        assert_eq!(whip_sample_times(&mut silent), [(false, 20_000_000)]);

        let mut multi = whip_simulcast(now, false, RtpVideoCodec::H264);
        multi.handle_incoming_whip_rtp(now, whip_rtx_primary(1));
        let mut other_layer = whip_rtx_primary(1);
        other_layer.header.ssrc = 0x2222;
        multi.handle_incoming_whip_rtp(now, other_layer);
        whip_sr(&mut multi, now, 0x1111, 900, "pair");
        whip_sr(&mut multi, now, 0x3333, 0, "pair");
        multi.handle_incoming_whip_rtp(now + Duration::from_millis(80), whip_opus(1));
        assert_eq!(
            whip_sample_times(&mut multi),
            [(true, 0), (true, 0), (false, 80_000_000)]
        );
        assert_eq!(multi.ingress.sync.deadline(), None);
    }

    #[test]
    fn whip_early_padding_waits_for_media_on_the_announced_layer() {
        let now = Instant::now();
        let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
        for (ssrc, pt, red_pt, payload) in [
            (0x1111, 96, 116, &[0x65, 0x88, 0x84, 0, 0x10][..]),
            (0x3333, 111, 63, &[0xfc, 2][..]),
        ] {
            for seq in [90, 11, 11] {
                engine.handle_incoming_whip_rtp(now, whip_packet(ssrc, red_pt, seq, &[]));
            }
            if ssrc == 0x1111 {
                assert!(!engine.ingress.video_layers[0].continuity.has_primary());
            } else {
                assert!(engine.ingress.audio.as_ref().unwrap().active.is_none());
            }
            assert_eq!(engine.ingress.next_gap_timeout(), None);
            for seq in [10, 12] {
                engine.handle_incoming_whip_rtp(now, whip_packet(ssrc, pt, seq, payload));
                assert_eq!(engine.ingress.next_gap_timeout(), None);
                assert!(!engine.mux_engine.has_pending_loss(ssrc));
            }
            let local = if ssrc == 0x1111 { 0x5000 } else { 0x6000 };
            let rr = engine
                .mux_engine
                .inspect_inbound_track(local, Some(ssrc), now)
                .unwrap();
            assert_eq!(
                (rr.extended_max_seq, rr.packets_rx, rr.cumulative_lost),
                (12, 2, 0)
            );
            assert_eq!((rr.rtx_repaired_pkts, rr.fec_repaired_pkts), (0, 0));
        }
        let (mut video, mut audio) = (0, 0);
        while let Some(event) = engine.pop_event() {
            match event {
                WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }) => video += 1,
                WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. }) => audio += 1,
                _ => {}
            }
        }
        assert_eq!((video, audio), (2, 2));
        assert_eq!(engine.ingress.fec_failures.total(), 0);
    }

    #[test]
    fn whip_early_padding_can_be_confirmed_by_padding_without_resetting_the_window() {
        let now = Instant::now();
        let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
        for (ssrc, pt, payload) in [
            (0x1111, 96, &[0x65, 0x88, 0x84, 0, 0x10][..]),
            (0x3333, 111, &[0xfc, 2][..]),
        ] {
            for packet in [
                whip_packet(ssrc, pt, 11, &[]),
                whip_packet(ssrc, pt, 10, payload),
                whip_packet(ssrc, pt, 12, &[]),
            ] {
                engine.handle_incoming_whip_rtp(now, packet);
            }
            assert_eq!(engine.ingress.next_gap_timeout(), None);
            assert!(!engine.mux_engine.has_pending_loss(ssrc));
            for seq in [30_000, 50_000] {
                engine.handle_incoming_whip_rtp(now, whip_packet(ssrc, pt, seq, &[]));
            }
            engine.handle_incoming_whip_rtp(now, whip_packet(ssrc, pt, 13, payload));
            assert_eq!(engine.ingress.next_gap_timeout(), None);
        }
        let mut samples = 0;
        while let Some(event) = engine.pop_event() {
            if matches!(
                event,
                WebRtcPeerEvent::IngressMediaFrame(
                    MediaFrame::Audio { .. } | MediaFrame::Video { .. }
                )
            ) {
                samples += 1;
            }
        }
        assert_eq!(samples, 4);
    }

    #[test]
    fn whip_early_padding_requires_an_announced_source_for_plain_audio() {
        let now = Instant::now();
        for announced in [true, false] {
            let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
                session.audio_fec = None;
                session.audio.as_mut().unwrap().remote_ssrc = announced.then_some(0x3333);
            });
            engine.handle_incoming_whip_rtp(now, whip_packet(0x3333, 111, 11, &[]));
            assert_eq!(
                engine.ingress.remote_audio_ssrc,
                announced.then_some(0x3333)
            );
            assert_eq!(engine.ingress.next_gap_timeout(), None);
            for seq in [10, 12] {
                engine.handle_incoming_whip_rtp(now, whip_packet(0x3333, 111, seq, &[0xfc, 2]));
            }
            assert_eq!(engine.ingress.next_gap_timeout().is_none(), announced);
            if !announced {
                engine.handle_incoming_whip_rtp(now, whip_packet(0x3333, 111, 11, &[0xfc, 2]));
                assert_eq!(engine.ingress.next_gap_timeout(), None);
            }
            let mut samples = 0;
            while let Some(event) = engine.pop_event() {
                if matches!(
                    event,
                    WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. })
                ) {
                    samples += 1;
                }
            }
            assert_eq!(samples, if announced { 2 } else { 3 });
        }
    }

    #[test]
    fn whip_early_padding_only_suppresses_its_own_nack() {
        let now = Instant::now();
        let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
        let idr = &[0x65, 0x88, 0x84, 0, 0x10];
        for pkt in [
            whip_packet(0x2222, 96, 11, &[]),
            whip_packet(0x1111, 96, 12, &[]),
            whip_packet(0x1111, 96, 10, idr),
            whip_packet(0x1111, 96, 13, idr),
        ] {
            engine.handle_incoming_whip_rtp(now, pkt);
        }
        assert!(engine.ingress.next_gap_timeout().is_some());
        let nack = engine
            .mux_engine
            .build_nack_at(0x5000, 0x1111, now + FEC_NACK_HOLDOFF)
            .unwrap();
        assert_eq!(nack.lost_sequence_numbers(), [11]);
        engine.handle_incoming_whip_rtp(now + FEC_NACK_HOLDOFF, whip_packet(0x1111, 96, 11, idr));
        assert_eq!(engine.ingress.next_gap_timeout(), None);
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
    }

    #[test]
    fn continuity_whip_primary_and_red_padding_advance_only_their_own_sequence() {
        let now = Instant::now();
        let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
        let packet = whip_packet;
        for (ssrc, pt, red_pt, payload) in [
            (0x1111, 96, 116, &[0x65, 0x88, 0x84, 0, 0x10][..]),
            (0x3333, 111, 63, &[0xfc, 2][..]),
        ] {
            for p in [
                packet(ssrc, red_pt, 90, &[]),
                packet(ssrc, pt, 10, payload),
                packet(0x8888, pt, 11, &[]),
                packet(ssrc, pt, 13, payload),
                packet(ssrc, pt, 12, &[]),
                packet(ssrc, red_pt, 11, &[]),
            ] {
                engine.handle_incoming_whip_rtp(now, p);
            }
        }
        let (mut video, mut audio) = (0, 0);
        while let Some(event) = engine.pop_event() {
            match event {
                WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }) => video += 1,
                WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. }) => audio += 1,
                _ => {}
            }
        }
        assert_eq!((video, audio), (2, 2));
        assert_eq!(engine.ingress.fec_failures.total(), 0);
        assert_eq!(engine.ingress.video_layers.len(), 2);
        assert_eq!(engine.ingress.remote_audio_ssrc, Some(0x3333));
        assert_eq!(engine.ingress.next_gap_timeout(), None);
    }

    fn whip_parity(flex: bool, seq: u16, protected: &[&RtpTrivialPacket]) -> RtpTrivialPacket {
        use rtp_formats::codec::{
            flexfec::generate_flexfec, red::wrap_red_packet, ulpfec::generate_ulpfec,
        };

        let (pt, source) = if flex { (118u8, 0x9001) } else { (117, 0x1111) };
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(source)
            .sequence_number(seq)
            .timestamp(protected[0].header.timestamp)
            .build();
        if flex {
            let payload = generate_flexfec(0x1111, protected)
                .unwrap()
                .encode_to_bytes()
                .unwrap();
            RtpTrivialPacket::new(header, payload)
        } else {
            let payload = generate_ulpfec(protected)
                .unwrap()
                .encode_to_bytes()
                .unwrap();
            wrap_red_packet(
                &RtpTrivialPacket::new(header, payload),
                116u8.try_into().unwrap(),
                &[],
            )
            .unwrap()
        }
    }

    fn check_whip_repair_startup(rtx: bool, genuine_gap: bool) {
        let now = Instant::now();
        let mut engine = if rtx {
            whip_rtx_peer(now, Some(0x4444))
        } else {
            whip_simulcast(now, true, RtpVideoCodec::H264)
        };
        let repair = |seq, wire| {
            if rtx {
                whip_rtx_repair(seq, wire)
            } else {
                whip_parity(true, wire, &[&whip_rtx_primary(seq)])
            }
        };
        engine.handle_incoming_whip_rtp(now, repair(10, 1));
        assert_eq!(
            engine
                .mux_engine
                .inspect_inbound_track(0x5000, Some(0x1111), now)
                .unwrap()
                .packets_rx,
            0
        );
        if genuine_gap {
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(12));
            assert!(engine.ingress.next_gap_timeout().is_some());
            let nack = engine
                .mux_engine
                .build_nack_at(0x5000, 0x1111, now + FEC_NACK_HOLDOFF)
                .expect("only sequence 11 is missing");
            assert_eq!(nack.lost_sequence_numbers(), [11]);
            engine.handle_incoming_whip_rtp(now + FEC_NACK_HOLDOFF, repair(11, 2));
        } else {
            engine.handle_incoming_whip_rtp(now, repair(12, 2));
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(11));
        }
        engine.handle_incoming_whip_rtp(now + FEC_NACK_HOLDOFF, whip_rtx_primary(13));
        assert!(!engine.mux_engine.has_pending_loss(0x1111), "rtx={rtx}");
        assert_eq!(engine.ingress.next_gap_timeout(), None);
        let mut pts = Vec::new();
        while let Some(event) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. }) = event {
                pts.push(frame.get_presentation_timestamp_ms());
            }
        }
        assert_eq!(pts, [0, 10, 20, 30]);
    }

    #[test]
    fn whip_repair_startup_detects_the_next_real_gap() {
        for rtx in [false, true] {
            check_whip_repair_startup(rtx, true);
        }
    }

    #[test]
    fn whip_repair_startup_remembers_subsequent_early_repairs() {
        for rtx in [false, true] {
            check_whip_repair_startup(rtx, false);
        }
    }

    #[test]
    fn whip_repair_startup_detects_gaps_before_the_first_wire_primary() {
        let now = Instant::now();
        for flex in [true, false] {
            let mut engine = whip_simulcast(now, flex, RtpVideoCodec::H264);
            let media = whip_rtx_primary;
            if flex {
                engine
                    .handle_incoming_whip_rtp(now, whip_parity(true, 1, &[&media(10), &media(12)]));
                engine.handle_incoming_whip_rtp(now, media(12));
            } else {
                engine.handle_incoming_whip_rtp(
                    now,
                    whip_parity(false, 13, &[&media(11), &media(12)]),
                );
                engine.handle_incoming_whip_rtp(now, whip_parity(false, 14, &[&media(10)]));
            }
            assert!(engine.ingress.next_gap_timeout().is_some());
            let nack = engine
                .mux_engine
                .build_nack_at(0x5000, 0x1111, now + FEC_NACK_HOLDOFF)
                .expect("media before the first wire primary starts feedback");
            let expected: &[u16] = if flex { &[11] } else { &[11, 12] };
            assert_eq!(nack.lost_sequence_numbers(), expected);
            engine.handle_incoming_whip_rtp(now + FEC_NACK_HOLDOFF, media(11));
            assert_eq!(engine.ingress.next_gap_timeout(), None);
            assert!(!engine.mux_engine.has_pending_loss(0x1111));
        }
    }

    #[test]
    fn whip_repair_startup_orders_a_parity_only_chain_before_delivery() {
        let now = Instant::now();
        for flex in [true, false] {
            for base in [10u16, u16::MAX] {
                let mut engine = whip_simulcast(now, flex, RtpVideoCodec::H264);
                let media = |i: u16| {
                    let mut packet = whip_rtx_primary(base.wrapping_add(i));
                    packet.header.timestamp = 9000 + u32::from(i) * 900;
                    packet
                };
                let (a, b) = (media(0), media(1));
                let repair_seq = if flex { 50 } else { base.wrapping_add(2) };
                let mut next = media(2);
                if !flex {
                    next.header.sequence_number = base.wrapping_add(4);
                }
                // A pure parity batch reconstructs b before a, with no wire
                // primary to use as the first media sequence. Originals are late.
                for packet in [
                    whip_parity(flex, repair_seq, &[&a, &b]),
                    whip_parity(flex, repair_seq.wrapping_add(1), &[&b]),
                    a,
                    b,
                    next,
                ] {
                    engine.handle_incoming_whip_rtp(now, packet);
                }
                let mut pts = Vec::new();
                while let Some(event) = engine.pop_event() {
                    if let WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. }) =
                        event
                    {
                        pts.push(frame.get_presentation_timestamp_ms());
                    }
                }
                assert_eq!(pts, [0, 10, 20], "flex={flex}, base={base}");
                let layer = &engine.ingress.video_layers[0];
                assert_eq!(layer.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 2);
                assert_eq!(engine.ingress.next_gap_timeout(), None);
                assert!(!engine.mux_engine.has_pending_loss(0x1111));
            }
        }
    }

    #[test]
    fn whip_pending_padding_preserves_first_primary_before_flexfec_recovery() {
        let now = Instant::now();
        let mut engine = whip_simulcast(now, true, RtpVideoCodec::H264);
        let first = whip_rtx_primary(10);
        let lost = whip_rtx_primary(11);
        for packet in [
            whip_packet(0x1111, 96, 13, &[]),
            whip_parity(true, 1, &[&first, &lost]),
            first,
            whip_rtx_primary(12),
        ] {
            engine.handle_incoming_whip_rtp(now, packet);
        }
        let layer = &engine.ingress.video_layers[0];
        assert_eq!(layer.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 1);
        assert_eq!(engine.ingress.next_gap_timeout(), None);
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
        let mut pts = Vec::new();
        while let Some(event) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. }) = event {
                pts.push(frame.get_presentation_timestamp_ms());
            }
        }
        assert_eq!(pts, [0, 10, 20]);
    }

    #[test]
    fn whip_pending_padding_preserves_first_primary_before_deferred_red_parity() {
        let now = Instant::now();
        let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
        for packet in [
            whip_packet(0x1111, 96, 14, &[]),
            whip_parity(false, 13, &[&whip_rtx_primary(11), &whip_rtx_primary(12)]),
            whip_rtx_primary(10),
        ] {
            engine.handle_incoming_whip_rtp(now, packet);
        }
        assert!(engine.ingress.next_gap_timeout().is_some());
        let nack = engine
            .mux_engine
            .build_nack_at(0x5000, 0x1111, now + FEC_NACK_HOLDOFF)
            .expect("both protected media packets are still missing");
        assert_eq!(nack.lost_sequence_numbers(), [11, 12]);
        engine.handle_incoming_whip_rtp(now + FEC_NACK_HOLDOFF, whip_rtx_primary(11));
        assert_eq!(engine.ingress.next_gap_timeout(), None);
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
        let stats = engine
            .mux_engine
            .inspect_inbound_track(0x5000, Some(0x1111), now + FEC_NACK_HOLDOFF)
            .unwrap();
        assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 1));
    }

    #[test]
    fn whip_fec_and_rtx_release_early_padding_after_a_rejected_primary() {
        let now = Instant::now();
        for rtx in [false, true] {
            let mut engine = if rtx {
                whip_rtx_peer(now, Some(0x4444))
            } else {
                whip_simulcast(now, true, RtpVideoCodec::H264)
            };
            engine.handle_incoming_whip_rtp(now, whip_packet(0x1111, 96, 11, &[]));
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(10));
            // The late packet is within the reset threshold but far from
            // the deferred probe. Its rejection must not evict that probe.
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(65050));
            assert!(!engine.ingress.video_layers[0].early_padding.is_empty());
            let repair = if rtx {
                whip_rtx_repair(12, 1)
            } else {
                whip_parity(true, 1, &[&whip_rtx_primary(12)])
            };
            engine.handle_incoming_whip_rtp(now, repair);
            assert!(engine.ingress.video_layers[0].early_padding.is_empty());
            assert_eq!(engine.ingress.next_gap_timeout(), None);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(13));
            assert!(!engine.mux_engine.has_pending_loss(0x1111));
            let mut pts = Vec::new();
            while let Some(event) = engine.pop_event() {
                if let WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. }) = event
                {
                    pts.push(frame.get_presentation_timestamp_ms());
                }
            }
            assert_eq!(pts, [0, 20, 30]);
        }
    }

    #[test]
    fn whip_fec_stale_recovery_cannot_reset_the_primary_window() {
        let now = Instant::now();
        for flex in [true, false] {
            let mut engine = whip_simulcast(now, flex, RtpVideoCodec::H264);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(513));
            // The WHIP cursor is 514. Sequence 1 lies beyond the reset threshold.
            engine.handle_incoming_whip_rtp(now, whip_parity(flex, 514, &[&whip_rtx_primary(1)]));
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(if flex { 514 } else { 515 }));
            assert!(engine.ingress.next_gap_timeout().is_none(), "flex={flex}");
            let layer = &engine.ingress.video_layers[0];
            let stats = layer.fec_rx.as_ref().unwrap().stats();
            assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 0));
        }
    }

    #[test]
    fn whip_fec_watchdog_expiry_only_counts_received_parity() {
        let now = Instant::now();
        for flex in [true, false] {
            let mut engine = whip_simulcast(now, flex, RtpVideoCodec::H264);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(10));
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(12));
            let deadline = engine.ingress.next_gap_timeout().unwrap();
            engine.poll_ingress_gaps(deadline);
            while engine.pop_event().is_some() {}
            assert!(engine.mux_engine.has_pending_loss(0x1111));
            engine.handle_incoming_whip_rtp(
                deadline,
                whip_parity(flex, 13, &[&whip_rtx_primary(11)]),
            );
            assert!(engine.pop_event().is_none());
            assert!(!engine.mux_engine.has_pending_loss(0x1111));
            let layer = &engine.ingress.video_layers[0];
            let stats = engine
                .mux_engine
                .inspect_inbound_track(layer.local_rx_ssrc, layer.primary_ssrc, deadline)
                .unwrap();
            assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 0));
            assert_eq!(layer.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 0);
        }
    }

    #[test]
    fn whip_fec_old_red_parity_cannot_reset_even_when_deferred() {
        let now = Instant::now();
        for (early, first) in [(false, 513), (true, 513), (true, 10)] {
            let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
            let parity = whip_parity(
                false,
                1,
                &[&whip_rtx_primary(65534), &whip_rtx_primary(65535)],
            );
            let anchor = whip_rtx_primary(first);
            for packet in if early {
                [parity, anchor]
            } else {
                [anchor, parity]
            } {
                engine.handle_incoming_whip_rtp(now, packet);
            }
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(first + 1));
            assert!(engine.ingress.next_gap_timeout().is_none(), "early={early}");
            assert!(!engine.mux_engine.has_pending_loss(0x1111), "first={first}");
            let layer = &engine.ingress.video_layers[0];
            let stats = layer.fec_rx.as_ref().unwrap().stats();
            assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 0));
        }
    }

    #[test]
    fn whip_fec_skipped_or_occupied_positions_preserve_the_real_gap() {
        let now = Instant::now();
        for flex in [true, false] {
            for skipped in [true, false] {
                let mut engine = whip_simulcast(now, flex, RtpVideoCodec::H264);
                engine.handle_incoming_whip_rtp(now, whip_rtx_primary(10));
                engine.handle_incoming_whip_rtp(now, whip_rtx_primary(13));
                let deadline = engine.ingress.next_gap_timeout().unwrap();
                if skipped {
                    assert!(
                        engine.ingress.video_layers[0]
                            .abandon(now, &[12])
                            .is_empty()
                    );
                } else {
                    engine.handle_incoming_whip_rtp(now, whip_packet(0x1111, 96, 12, &[]));
                }
                engine
                    .handle_incoming_whip_rtp(now, whip_parity(flex, 14, &[&whip_rtx_primary(12)]));
                assert_eq!(engine.ingress.next_gap_timeout(), Some(deadline));
                assert!(engine.mux_engine.has_pending_loss(0x1111));
                let layer = &engine.ingress.video_layers[0];
                assert_eq!(layer.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 0);
                engine
                    .handle_incoming_whip_rtp(now, whip_parity(flex, 15, &[&whip_rtx_primary(11)]));
                assert_eq!(engine.ingress.next_gap_timeout(), None);
                assert!(!engine.mux_engine.has_pending_loss(0x1111));
                let layer = &engine.ingress.video_layers[0];
                let stats = layer.fec_rx.as_ref().unwrap().stats();
                assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (2, 1));
                let mut pts = Vec::new();
                while let Some(event) = engine.pop_event() {
                    if let WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. }) =
                        event
                    {
                        pts.push(frame.get_presentation_timestamp_ms());
                    }
                }
                if skipped {
                    // H.264 cannot prove that 13 starts an intact access unit.
                    assert_eq!(pts, [0, 10]);
                } else {
                    assert_eq!(pts, [0, 10, 30]);
                }
            }
        }
    }

    #[test]
    fn whip_red_early_parity_and_embedded_repair_keep_h264_in_order() {
        use rtp_formats::codec::{red::wrap_red_packet, ulpfec::generate_ulpfec};

        let now = Instant::now();
        let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
        let red_pt = 116u8.try_into().unwrap();
        let packet = |pt: u8, seq, ts, marker, payload| {
            let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
                .ssrc(0x1111)
                .sequence_number(seq)
                .timestamp(ts)
                .marker(marker)
                .build();
            RtpTrivialPacket::new(header, payload)
        };
        let first = packet(
            96,
            10,
            9000,
            false,
            Bytes::from_static(&[0x7c, 0x85, 0x88, 0x84]),
        );
        let last = packet(
            96,
            11,
            9000,
            true,
            Bytes::from_static(&[0x7c, 0x45, 0, 0x10]),
        );
        let parity = generate_ulpfec(&[&first, &last])
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let early = wrap_red_packet(&packet(117, 12, 9000, false, parity), red_pt, &[]).unwrap();
        engine.handle_incoming_whip_rtp(now, early);
        assert!(!engine.ingress.video_layers[0].continuity.has_primary());
        assert!(engine.pop_event().is_none());

        let idr = Bytes::from_static(&[0x65, 0x88, 0x84, 0, 0x10]);
        let bare = packet(96, 13, 10800, true, idr.clone());
        let lost = packet(96, 14, 12600, true, idr.clone());
        let final_packet = packet(96, 15, 14400, true, idr);
        let embedded = generate_ulpfec(&[&bare, &lost])
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        for pkt in [
            wrap_red_packet(&first, red_pt, &[]).unwrap(),
            last, // Original after FEC must not produce a second frame.
            bare,
            wrap_red_packet(&final_packet, red_pt, &[(117, 1800, &embedded)]).unwrap(),
        ] {
            engine.handle_incoming_whip_rtp(now, pkt);
        }

        let mut pts = Vec::new();
        while let Some(event) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. }) = event {
                assert!(frame.is_video_key_frame());
                pts.push(frame.get_presentation_timestamp_ms());
            }
        }
        assert_eq!(pts, [0, 20, 40, 60]);
        assert!(engine.ingress.next_gap_timeout().is_none());
        let layer = &engine.ingress.video_layers[0];
        let stats = layer.fec_rx.as_ref().unwrap().stats();
        assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (2, 2));
        assert_eq!(layer.rejected_packets.total(), 0);
        assert_eq!(engine.ingress.fec_failures.total(), 0);
    }

    #[test]
    fn whip_binding_late_previous_video_cannot_discard_the_new_sources_first_fragment() {
        use rtp_formats::codec::red::wrap_red_packet;
        use rtp_formats::header::{RtpHeaderExtension, RtpHeaderExtensionEntry};
        use std::time::Duration;
        let now = Instant::now();
        for use_red in [false, true] {
            for simulcast in [false, true] {
                let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
                    session.extmap.rtp_stream_id = Some(4);
                    let video = session.video.as_mut().unwrap();
                    if simulcast {
                        use webrtc_formats::sdp_extension::rfc8851::Rid;
                        // Wire RIDs must be negotiated even for a known SSRC.
                        video.rids = vec![Rid::send("l"), Rid::send("h")];
                    } else {
                        video.simulcast_layers.clear();
                    }
                });
                let packet = |ssrc, seq, ts, marker, payload| {
                    let mut header = RtpHeaderBuilder::new(96u8.try_into().unwrap())
                        .ssrc(ssrc)
                        .sequence_number(seq)
                        .timestamp(ts)
                        .marker(marker)
                        .build();
                    if simulcast {
                        let ext = RtpHeaderExtension::from_entries(&[RtpHeaderExtensionEntry {
                            id: 4,
                            payload: Bytes::from_static(b"l"),
                        }])
                        .unwrap();
                        header.set_extension(ext);
                    }
                    let pkt = RtpTrivialPacket::new(header, Bytes::from_static(payload));
                    if use_red {
                        wrap_red_packet(&pkt, 116u8.try_into().unwrap(), &[]).unwrap()
                    } else {
                        pkt
                    }
                };
                let idr = &[0x65, 0x88, 0x84, 0, 0x10][..];
                engine.handle_incoming_whip_rtp(now, packet(0x1111, 10, 9000, true, idr));
                assert!(
                    matches!(
                        engine.pop_event(),
                        Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }))
                    ),
                    "initial IDR missing for RED={use_red}, simulcast={simulcast}"
                );
                engine.handle_incoming_whip_rtp(
                    now,
                    packet(0x4444, 50, 10_800, false, &[0x7c, 0x85, 0x88, 0x84]),
                );
                engine.handle_incoming_whip_rtp(
                    now + Duration::from_millis(10),
                    packet(0x1111, 11, 10_800, true, idr),
                );
                assert_eq!(engine.ingress.video_layers[0].primary_ssrc, Some(0x4444));
                assert!(!engine.mux_engine.has_track(0x1111));
                assert!(engine.pop_event().is_none());
                engine.handle_incoming_whip_rtp(
                    now + Duration::from_millis(20),
                    packet(0x4444, 51, 10_800, true, &[0x7c, 0x45, 0, 0x10]),
                );
                let Some(WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. })) =
                    engine.pop_event()
                else {
                    panic!(
                        "replacement FU did not survive late source for RED={use_red}, simulcast={simulcast}"
                    )
                };
                assert!(frame.is_video_key_frame());
                assert_eq!(frame.video_layer(), simulcast.then_some("l"));
                assert!(engine.pop_event().is_none());
                if simulcast {
                    assert_eq!(engine.ingress.video_layers[1].primary_ssrc, Some(0x2222));
                }
                engine.handle_incoming_whip_rtp(
                    now + Duration::from_millis(201),
                    packet(0x1111, 12, 12_600, true, idr),
                );
                assert_eq!(engine.ingress.video_layers[0].primary_ssrc, Some(0x1111));
                assert!(matches!(
                    engine.pop_event(),
                    Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }))
                ));
            }
        }
    }

    #[test]
    fn whip_rr_counts_late_original_opus_after_red_once_per_wire_packet() {
        use rtp_formats::codec::red::wrap_red_packet;

        let now = Instant::now();
        let mut engine = whip_simulcast(now, false, RtpVideoCodec::H264);
        let opus = |seq| {
            let mut packet = whip_packet(0x3333, 111, seq, &[0xfc, 0xff, 0xfe]);
            packet.header.timestamp = u32::from(seq) * 960;
            packet
        };
        let red = wrap_red_packet(
            &opus(13),
            63u8.try_into().unwrap(),
            &[(111, 960, &opus(12).payload)],
        )
        .unwrap();
        let bytes = (opus(11).encoded_len() + red.encoded_len()) as u64;
        let rr = |engine: &WebRtcPeerEngine| {
            engine
                .mux_engine
                .inspect_inbound_track(0x6000, Some(0x3333), now)
                .unwrap()
        };
        for packet in [opus(10), opus(11), red] {
            engine.handle_incoming_whip_rtp(now, packet);
        }
        let before = rr(&engine);
        assert_eq!(
            (before.packets_rx, before.cumulative_lost, before.bytes_rx),
            (2, 1, bytes)
        );
        assert_eq!(before.fec_repaired_pkts, 1);
        engine.handle_incoming_whip_rtp(now, whip_packet(0x3333, 127, 12, &[1]));
        assert_eq!(rr(&engine).packets_rx, 2);
        engine.handle_incoming_whip_rtp(now, opus(12));
        let after = rr(&engine);
        assert_eq!((after.packets_rx, after.cumulative_lost), (3, 0));
        assert_eq!(after.bytes_rx, bytes + opus(12).encoded_len() as u64);
        assert_eq!(after.fec_repaired_pkts, 1);
        let frames = std::iter::from_fn(|| engine.pop_event())
            .filter(|event| {
                matches!(
                    event,
                    WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. })
                )
            })
            .count();
        assert_eq!(frames, 4);
    }

    #[test]
    fn whip_binding_audio_red_changes_with_valid_primary_and_retires_old_sources() {
        use rtp_formats::codec::red::wrap_red_packet;
        use rtp_formats::header::{RtpHeaderExtension, RtpHeaderExtensionEntry};
        use std::time::Duration;
        let now = Instant::now();
        for switch_with_red in [true, false] {
            let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |s| s.extmap.mid = Some(1));
            let packet = |ssrc, seq, mid, payload| {
                let header = RtpHeaderBuilder::new(111u8.try_into().unwrap())
                    .ssrc(ssrc)
                    .sequence_number(seq)
                    .timestamp(u32::from(seq) * 960)
                    .extension(
                        RtpHeaderExtension::from_entries(&[RtpHeaderExtensionEntry {
                            id: 1,
                            payload: Bytes::from_static(mid),
                        }])
                        .unwrap(),
                    )
                    .build();
                RtpTrivialPacket::new(header, Bytes::from_static(payload))
            };
            let red = |p| wrap_red_packet(&p, 63u8.try_into().unwrap(), &[]).unwrap();
            let opus = &[0xfc, 0xff, 0xfe][..];
            let active = 0x3333;
            let next = 0x8888;
            engine.handle_incoming_whip_rtp(now, red(packet(active, 10, b"1", opus)));
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. }))
            ));
            engine.handle_incoming_whip_rtp(now, red(packet(next, 48, b"0", opus)));
            engine.handle_incoming_whip_rtp(now, red(packet(0x1111, 48, b"1", opus)));
            let bad = wrap_red_packet(
                &packet(next, 49, b"1", &[0x03]),
                63u8.try_into().unwrap(),
                &[(111, 960, opus)],
            )
            .unwrap();
            engine.handle_incoming_whip_rtp(now, bad);
            assert_eq!(engine.ingress.remote_audio_ssrc, Some(active));
            assert!(engine.pop_event().is_none());
            let first = packet(next, 50, b"1", opus);
            engine.handle_incoming_whip_rtp(now, if switch_with_red { red(first) } else { first });
            assert_eq!(engine.ingress.remote_audio_ssrc, Some(next));
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. }))
            ));
            engine.handle_incoming_whip_rtp(now, red(packet(active, 11, b"1", opus)));
            engine.handle_incoming_whip_rtp(now, packet(active, 12, b"1", opus));
            assert!(engine.pop_event().is_none());
            engine.handle_incoming_whip_rtp(now, red(packet(next, 51, b"1", opus)));
            assert_eq!(engine.ingress.remote_audio_ssrc, Some(next));
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. }))
            ));
            engine.handle_incoming_whip_rtp(
                now + Duration::from_millis(121),
                red(packet(active, 12, b"1", opus)),
            );
            assert_eq!(engine.ingress.remote_audio_ssrc, Some(active));
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. }))
            ));
        }
    }

    #[test]
    fn whip_binding_663_invalid_first_tone_does_not_disable_audio_red() {
        use rtp_formats::codec::{red::wrap_red_packet, telephone_event::TelephoneEventFmtp};
        for bare in [false, true] {
            let now = Instant::now();
            let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
                session.audio.as_mut().unwrap().telephone_event = Some(NegotiatedTelephoneEvent {
                    payload_type: 101,
                    clock_rate: 48_000,
                    events: TelephoneEventFmtp::implicit_dtmf(),
                });
            });
            let packet = |pt: u8, seq, payload| {
                RtpTrivialPacket::new(
                    RtpHeaderBuilder::new(pt.try_into().unwrap())
                        .ssrc(0x3333)
                        .sequence_number(seq)
                        .timestamp(u32::from(seq) * 960)
                        .build(),
                    Bytes::from_static(payload),
                )
            };
            engine.handle_incoming_whip_rtp(now, packet(101, 9, &[0x01]));
            assert!(engine.pop_event().is_none());
            let opus = packet(111, 10, &[0xfc, 0xff, 0xfe]);
            let wire = if bare {
                opus
            } else {
                wrap_red_packet(&opus, 63u8.try_into().unwrap(), &[]).unwrap()
            };
            engine.handle_incoming_whip_rtp(now, wire);
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Audio { .. }))
            ));
            assert!(engine.pop_event().is_none());
        }
    }

    #[test]
    fn whip_binding_single_negotiated_rid_is_not_a_new_simulcast_layer() {
        use crate::{
            negotiate::{NegotiateParams, WhepMsidConfig, negotiate_sdp},
            types::IceMode,
        };
        use rtp_formats::codec::red::wrap_red_packet;
        use rtp_formats::header::{RtpHeaderExtension, RtpHeaderExtensionEntry};
        let now = Instant::now();
        let offer = concat!(
            "v=0\r\no=- 123 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=group:BUNDLE 0\r\n",
            "m=video 9 UDP/TLS/RTP/SAVPF 96 116 117\r\nc=IN IP4 0.0.0.0\r\n",
            "a=mid:0\r\na=sendonly\r\na=rtcp-mux\r\na=ice-ufrag:pubUfrag\r\n",
            "a=ice-pwd:pubPassword123456789012\r\na=setup:actpass\r\n",
            "a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n",
            "a=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n",
            "a=rtpmap:116 red/90000\r\na=rtpmap:117 ulpfec/90000\r\n",
            "a=extmap:4/sendonly urn:ietf:params:rtp-hdrext:sdes:rtp-stream-id\r\n",
            "a=rid:f send\r\na=ssrc:4369 cname:publisher\r\n",
        );
        let negotiated = negotiate_sdp(NegotiateParams {
            role: SessionRole::WhipPublish,
            offer_sdp: offer,
            local_ufrag: "srvU",
            local_pwd: "srvPassword1234567890123",
            cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig::default(),
        }).unwrap();
        assert!(negotiated.answer_sdp.contains("a=rid:f recv\r\n"));
        assert!(!negotiated.answer_sdp.contains("a=simulcast:"));
        let mut engine = open_whip_peer(now, negotiated);
        let packet = |ssrc, seq, rid| {
            let extension = RtpHeaderExtension::from_entries(&[RtpHeaderExtensionEntry {
                id: 4,
                payload: Bytes::from_static(rid),
            }])
            .unwrap();
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(96u8.try_into().unwrap())
                    .ssrc(ssrc)
                    .sequence_number(seq)
                    .timestamp(u32::from(seq) * 900)
                    .marker(true)
                    .extension(extension)
                    .build(),
                Bytes::from_static(&[0x65, 0x88, 0x84, 0, 0x10]),
            )
        };
        engine.handle_incoming_whip_rtp(now, packet(0x1111, 9, b"z"));
        assert!(engine.pop_event().is_none());
        for (source, seq) in [(0x1111, 10), (0x8888, 40), (0x8888, 41)] {
            let pkt = packet(source, seq, b"f");
            let wire = if seq == 40 {
                wrap_red_packet(&pkt, 116u8.try_into().unwrap(), &[]).unwrap()
            } else {
                pkt
            };
            engine.handle_incoming_whip_rtp(now, wire);
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }))
            ));
            assert_eq!(engine.ingress.video_layers.len(), 1);
            assert_eq!(engine.ingress.video_layers[0].primary_ssrc, Some(source));
            assert!(engine.ingress.video_layers[0].layer_id.is_none());
        }
    }

    #[test]
    fn whip_binding_no_fid_only_learns_an_outstanding_repair() {
        let now = Instant::now();
        let mut engine = whip_rtx_layers(now, None, false);
        let media = |seq| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(96u8.try_into().unwrap())
                    .ssrc(0x1111)
                    .sequence_number(seq)
                    .timestamp(u32::from(seq) * 900)
                    .marker(true)
                    .build(),
                Bytes::from_static(&[0x65, 0x88, 0x84, 0, 0x10]),
            )
        };
        let repair = |ssrc, seq| {
            rtp_formats::codec::rtx::wrap_rtx_packet(
                &media(seq),
                103u8.try_into().unwrap(),
                ssrc,
                1,
            )
        };
        engine.handle_incoming_whip_rtp(now, rtx_probe(0x4444, b"0", None));
        engine.handle_incoming_whip_rtp(now, media(10));
        while engine.pop_event().is_some() {}
        engine.handle_incoming_whip_rtp(now, repair(0x4444, 11));
        assert_eq!(engine.ingress.video_layers[0].rtx_ssrc, None);
        engine.handle_incoming_whip_rtp(now, media(12));
        engine.handle_incoming_whip_rtp(now, repair(0x4444, 10));
        engine.handle_incoming_whip_rtp(now, repair(0x3333, 11));
        assert_eq!(engine.ingress.video_layers[0].rtx_ssrc, None);
        assert!(engine.mux_engine.has_pending_loss(0x1111));
        assert!(engine.pop_event().is_none());
        engine.handle_incoming_whip_rtp(now, repair(0x5555, 11));
        assert_eq!(engine.ingress.video_layers[0].rtx_ssrc, Some(0x5555));
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
        for _ in 0..2 {
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }))
            ));
        }
    }

    fn whip_rtx_primary(seq: u16) -> RtpTrivialPacket {
        RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .ssrc(0x1111)
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 900)
                .marker(true)
                .build(),
            Bytes::from_static(&[0x65, 0x88, 0x84, 0, 0x10]),
        )
    }

    fn whip_rtx_repair(osn: u16, seq: u16) -> RtpTrivialPacket {
        rtp_formats::codec::rtx::wrap_rtx_packet(
            &whip_rtx_primary(osn),
            103u8.try_into().unwrap(),
            0x4444,
            seq,
        )
    }

    #[test]
    fn whip_stale_rtx_cannot_reset_the_primary_reorder_window() {
        let now = Instant::now();
        for fid in [Some(0x4444), None] {
            let mut engine = whip_rtx_layers(now, fid, false);
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(511));
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(513));
            engine.handle_incoming_whip_rtp(now, whip_rtx_repair(512, 1));
            assert!(engine.ingress.next_gap_timeout().is_none());
            assert!(!engine.mux_engine.has_pending_loss(0x1111));
            assert_eq!(engine.ingress.video_layers[0].rtx_ssrc, Some(0x4444));

            // Expected 514. A stale OSN 1 must not reset the cursor to 2
            // and strand the next primary at the edge of the reorder window.
            engine.handle_incoming_whip_rtp(now, whip_rtx_repair(1, 2));
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(514));
            assert!(engine.ingress.next_gap_timeout().is_none(), "fid={fid:?}");
            let mut pts = Vec::new();
            while let Some(event) = engine.pop_event() {
                if let WebRtcPeerEvent::IngressMediaFrame(frame @ MediaFrame::Video { .. }) = event
                {
                    pts.push(frame.get_presentation_timestamp_ms());
                }
            }
            assert_eq!(pts, [0, 10, 20, 30]);
            let layer = &engine.ingress.video_layers[0];
            let stats = engine
                .mux_engine
                .inspect_inbound_track(layer.local_rx_ssrc, layer.primary_ssrc, now)
                .unwrap();
            assert_eq!(stats.rtx_repaired_pkts, 1);
        }
    }

    #[test]
    fn whip_stale_rtx_cannot_claim_a_repaired_rid_before_a_valid_early_repair() {
        let now = Instant::now();
        let mut engine = whip_rtx_peer(now, None);
        let with_rid = |osn, seq| {
            let probe = rtx_probe(0x4444, b"0", Some(b"l"));
            let mut packet = whip_rtx_repair(osn, seq);
            packet
                .header
                .set_extension(probe.header.extension().unwrap().clone());
            packet
        };
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(513));
        engine.handle_incoming_whip_rtp(now, with_rid(1, 1));
        assert_rtx_probes(&engine, now, 0, 0x1111, None, 0);
        engine.handle_incoming_whip_rtp(now, with_rid(514, 2));
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(515));
        let layer = &engine.ingress.video_layers[0];
        assert_eq!(layer.rtx_ssrc, Some(0x4444));
        assert!(engine.ingress.next_gap_timeout().is_none());
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
        let stats = engine
            .mux_engine
            .inspect_inbound_track(layer.local_rx_ssrc, layer.primary_ssrc, now)
            .unwrap();
        assert_eq!((stats.rtx_packets_rx, stats.rtx_repaired_pkts), (1, 0));
        assert_rtx_probes(&engine, now, 1, 0x2222, None, 0);
    }

    #[test]
    fn whip_rr_counts_late_original_after_rtx_without_replaying_video() {
        let now = Instant::now();
        let mut engine = whip_rtx_peer(now, Some(0x4444));
        let rr = |engine: &WebRtcPeerEngine| {
            let layer = &engine.ingress.video_layers[0];
            engine
                .mux_engine
                .inspect_inbound_track(layer.local_rx_ssrc, layer.primary_ssrc, now)
                .unwrap()
        };
        for seq in [10, 11, 13] {
            engine.handle_incoming_whip_rtp(now, whip_rtx_primary(seq));
        }
        engine.handle_incoming_whip_rtp(now, whip_rtx_repair(12, 1));
        let before = rr(&engine);
        assert_eq!((before.packets_rx, before.cumulative_lost), (2, 1));
        assert_eq!((before.rtx_packets_rx, before.rtx_repaired_pkts), (1, 1));
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
        while engine.pop_event().is_some() {}
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(12));
        let after = rr(&engine);
        assert_eq!((after.packets_rx, after.cumulative_lost), (3, 0));
        assert_eq!((after.rtx_packets_rx, after.rtx_repaired_pkts), (1, 1));
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
        assert!(engine.pop_event().is_none());
    }

    #[test]
    fn whip_late_rtx_after_watchdog_only_counts_as_received() {
        let now = Instant::now();
        let mut engine = whip_rtx_peer(now, Some(0x4444));
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(10));
        engine.handle_incoming_whip_rtp(now, whip_rtx_primary(12));
        let deadline = engine.ingress.next_gap_timeout().unwrap();
        engine.poll_ingress_gaps(deadline);
        while engine.pop_event().is_some() {}
        assert!(engine.ingress.next_gap_timeout().is_none());
        assert!(engine.mux_engine.has_pending_loss(0x1111));
        engine.handle_incoming_whip_rtp(deadline, whip_rtx_repair(11, 1));
        assert!(engine.pop_event().is_none());
        assert!(!engine.mux_engine.has_pending_loss(0x1111));
        let layer = &engine.ingress.video_layers[0];
        let stats = engine
            .mux_engine
            .inspect_inbound_track(layer.local_rx_ssrc, layer.primary_ssrc, deadline)
            .unwrap();
        assert_eq!((stats.rtx_packets_rx, stats.rtx_repaired_pkts), (1, 0));
    }

    #[test]
    fn whip_binding_static_fid_does_not_accept_a_different_rtx_source() {
        let now = Instant::now();
        let mut engine = whip_rtx_peer(now, Some(0x4444));
        let media = |seq| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(96u8.try_into().unwrap())
                    .ssrc(0x1111)
                    .sequence_number(seq)
                    .timestamp(u32::from(seq) * 900)
                    .marker(true)
                    .build(),
                Bytes::from_static(&[0x65, 0x88, 0x84, 0, 0x10]),
            )
        };
        let repair = |ssrc| {
            let mut p = rtx_probe(ssrc, b"0", None).with_padding(0);
            p.header.marker = true;
            p.header.timestamp = 9900;
            p.payload = Bytes::from_static(&[0, 11, 0x65, 0x88, 0x84, 0, 0x10]);
            p
        };
        engine.handle_incoming_whip_rtp(now, media(10));
        while engine.pop_event().is_some() {}
        engine.handle_incoming_whip_rtp(now, media(12));
        let pending = engine.ingress.next_gap_timeout().unwrap();
        engine.handle_incoming_whip_rtp(now, repair(0x7777));
        assert_eq!(engine.ingress.video_layers[0].rtx_ssrc, Some(0x4444));
        assert_eq!(engine.ingress.next_gap_timeout(), Some(pending));
        assert!(engine.pop_event().is_none());
        engine.handle_incoming_whip_rtp(now, repair(0x4444));
        assert_eq!(engine.ingress.next_gap_timeout(), None);
        for _ in 0..2 {
            assert!(matches!(
                engine.pop_event(),
                Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }))
            ));
        }
        assert!(engine.pop_event().is_none());
    }

    #[test]
    fn whip_red_requires_a_video_primary_before_replacing_the_source() {
        use rtp_formats::codec::{red::wrap_red_packet, ulpfec::generate_ulpfec};

        let now = Instant::now();
        let mut engine = whip_peer(now, false, RtpVideoCodec::H264, |session| {
            session.video.as_mut().unwrap().simulcast_layers.clear();
        });
        let packet = |ssrc, pt: u8, seq, payload| {
            let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
                .ssrc(ssrc)
                .sequence_number(seq)
                .timestamp(u32::from(seq) * 1800)
                .marker(true)
                .build();
            RtpTrivialPacket::new(header, payload)
        };
        let red =
            |pkt: &RtpTrivialPacket| wrap_red_packet(pkt, 116u8.try_into().unwrap(), &[]).unwrap();
        let idr = Bytes::from_static(&[0x65, 0x88, 0x84, 0, 0x10]);
        let valid = packet(0x4444, 96, 10, idr.clone());
        let parity = generate_ulpfec(&[&valid])
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        for bad in [
            packet(0x4444, 111, 10, Bytes::from_static(&[0xfc, 2])),
            packet(0x4444, 96, 10, Bytes::new()),
            packet(0x4444, 117, 11, parity),
            packet(0x3333, 96, 10, idr),
            packet(0x1111, 111, 10, Bytes::from_static(&[0xfc, 2])),
        ] {
            engine.handle_incoming_whip_rtp(now, red(&bad));
            let layer = &engine.ingress.video_layers[0];
            assert_eq!(layer.primary_ssrc, Some(0x1111));
            assert!(!layer.continuity.has_primary());
            assert_eq!(layer.fec_rx.as_ref().unwrap().stats(), Default::default());
            assert_eq!(engine.ingress.remote_audio_ssrc, Some(0x3333));
            assert!(engine.pop_event().is_none());
        }
        let malformed =
            wrap_red_packet(&valid, 116u8.try_into().unwrap(), &[(117, 0, &[0])]).unwrap();
        engine.handle_incoming_whip_rtp(now, malformed);
        assert_eq!(engine.ingress.video_layers[0].primary_ssrc, Some(0x1111));
        assert!(engine.pop_event().is_none());
        engine.handle_incoming_whip_rtp(now, red(&valid));
        assert_eq!(engine.ingress.video_layers[0].primary_ssrc, Some(0x4444));
        assert!(matches!(
            engine.pop_event(),
            Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { .. }))
        ));
        assert!(engine.pop_event().is_none());
    }

    #[test]
    fn continuity_whip_gap_in_one_layer_discards_the_remaining_idr_slice_only_there() {
        let now = Instant::now();
        let mut engine = whip_simulcast(now, true, RtpVideoCodec::H264);
        let idr = &[0x65, 0x88, 0x84, 0, 0x10][..];
        let delta = &[0x41, 0x9a, 0x24, 0x6c][..];
        let packet = |ssrc, seq, ts, payload| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(96u8.try_into().unwrap())
                    .ssrc(ssrc)
                    .sequence_number(seq)
                    .timestamp(ts)
                    .marker(true)
                    .build(),
                Bytes::from_static(payload),
            )
        };
        for ssrc in [0x1111, 0x2222] {
            engine.handle_incoming_whip_rtp(now, packet(ssrc, 10, 9000, idr));
        }
        while engine.pop_event().is_some() {}
        // Only the second slice of picture 12000 reaches layer l. It is
        // itself a well-formed IDR NAL, so syntax alone cannot reject it.
        for p in [
            packet(0x1111, 12, 12000, idr),
            packet(0x1111, 13, 15000, delta),
            packet(0x1111, 14, 18000, idr),
            packet(0x2222, 11, 12000, delta),
        ] {
            engine.handle_incoming_whip_rtp(now, p);
        }
        engine.poll_ingress_gaps(now + std::time::Duration::from_millis(201));
        let mut layers = Vec::new();
        while let Some(event) = engine.pop_event() {
            if let WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video { frame_info, .. }) = event
            {
                layers.push(frame_info.layer_id.unwrap());
            }
        }
        assert_eq!(layers, ["h", "l"]);
    }

    #[test]
    fn simulcast_fec_isolates_layers_sharing_seq_numbers_avoids_double_count_and_logs_malformed() {
        use rtp_formats::{
            codec::{flexfec::generate_flexfec, red::wrap_red_packet, ulpfec::generate_ulpfec},
            header::{PayloadType, RtpHeaderBuilder},
        };
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);

        let vp8_key = |tag: u8| {
            Bytes::from(vec![
                0x10, 0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, tag,
            ])
        };
        let mk_pkt = |ssrc, pt: u8, seq, ts, marker, payload: Bytes| {
            RtpTrivialPacket::new(
                RtpHeaderBuilder::new(PayloadType::try_from(pt).unwrap())
                    .ssrc(ssrc)
                    .sequence_number(seq)
                    .timestamp(ts)
                    .marker(marker)
                    .build(),
                payload,
            )
        };

        for use_flex in [true, false] {
            let t0 = Instant::now();
            let mut engine = whip_simulcast(t0, use_flex, RtpVideoCodec::Vp8);

            // Both layers share identical seq numbers (10, 11, 12) and timestamps; seq 11 is lost on both!
            let l0 = mk_pkt(0x1111, 96, 10, 90_000, true, vp8_key(0x10));
            let l1 = mk_pkt(0x1111, 96, 11, 93_000, true, vp8_key(0x12));
            let l2 = mk_pkt(0x1111, 96, 12, 96_000, true, vp8_key(0x14));
            let h0 = mk_pkt(0x2222, 96, 10, 90_000, true, vp8_key(0x20));
            let h1 = mk_pkt(0x2222, 96, 11, 93_000, true, vp8_key(0x22));
            let h2 = mk_pkt(0x2222, 96, 12, 96_000, true, vp8_key(0x24));

            for p in [l0.clone(), h0.clone(), l2.clone(), h2.clone()] {
                let raw = p.encode_to_bytes().unwrap();
                let p = RtpMuxedEngine::parse_incoming_rtp(&raw).unwrap().unwrap();
                engine.handle_incoming_whip_rtp(t0, p);
            }

            if use_flex {
                let fec_l = generate_flexfec(0x1111, &[&l0, &l1, &l2])
                    .unwrap()
                    .encode_to_bytes()
                    .unwrap();
                let fec_h = generate_flexfec(0x2222, &[&h0, &h1, &h2])
                    .unwrap()
                    .encode_to_bytes()
                    .unwrap();
                engine.handle_incoming_whip_rtp(t0, mk_pkt(0x9001, 118, 1, 96_000, false, fec_l));
                engine.handle_incoming_whip_rtp(t0, mk_pkt(0x9002, 118, 1, 96_000, false, fec_h));
                // Send malformed FlexFEC packet.
                engine.handle_incoming_whip_rtp(
                    t0,
                    mk_pkt(0x9001, 118, 2, 96_000, false, Bytes::from_static(&[0xFF])),
                );
            } else {
                let ulp_l = generate_ulpfec(&[&l0, &l1, &l2])
                    .unwrap()
                    .encode_to_bytes()
                    .unwrap();
                let ulp_h = generate_ulpfec(&[&h0, &h1, &h2])
                    .unwrap()
                    .encode_to_bytes()
                    .unwrap();
                let red_l = wrap_red_packet(
                    &mk_pkt(0x1111, 117, 13, 96_000, false, ulp_l),
                    PayloadType::try_from(116).unwrap(),
                    &[],
                )
                .unwrap();
                let red_h = wrap_red_packet(
                    &mk_pkt(0x2222, 117, 13, 96_000, false, ulp_h),
                    PayloadType::try_from(116).unwrap(),
                    &[],
                )
                .unwrap();
                engine.handle_incoming_whip_rtp(t0, red_l);
                engine.handle_incoming_whip_rtp(t0, red_h);
                // Pure RED parity occupied sequence 13 on the primary SSRC.
                // Sequence 14 is ordinary media and cannot wait on a watchdog.
                engine.handle_incoming_whip_rtp(
                    t0,
                    mk_pkt(0x2222, 96, 14, 99_000, true, vp8_key(0x26)),
                );
                // Send malformed video RED packet.
                engine.handle_incoming_whip_rtp(
                    t0,
                    mk_pkt(0x1111, 116, 14, 96_000, false, Bytes::from_static(&[0x80])),
                );
            }
            // Send malformed audio RED packet.
            engine.handle_incoming_whip_rtp(
                t0,
                mk_pkt(0x3333, 63, 1, 48_000, false, Bytes::from_static(&[0x80])),
            );

            let mut recovered_by_layer: Vec<(Option<String>, u8)> = Vec::new();
            while let Some(ev) = engine.pop_event() {
                if let WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Video {
                    frame_info,
                    payload: codec_common::video::VideoFrameUnit::Vp8 { frame },
                }) = ev
                {
                    recovered_by_layer.push((frame_info.layer_id, *frame.last().unwrap()));
                }
            }
            assert!(
                recovered_by_layer.contains(&(Some("l".into()), 0x12)),
                "layer l failed to recover exact payload (flex={use_flex}): {recovered_by_layer:?}"
            );
            assert!(
                recovered_by_layer.contains(&(Some("h".into()), 0x22)),
                "layer h failed to recover exact payload (flex={use_flex}): {recovered_by_layer:?}"
            );

            crate::session::report_peer_diagnostics(engine.diagnostics());
            if !use_flex {
                assert!(
                    recovered_by_layer.contains(&(Some("h".into()), 0x26)),
                    "{recovered_by_layer:?}"
                );
            }

            // Verify zero double-counting: 1 parity packet rx and 1 repaired packet per layer!
            for layer in &engine.ingress.video_layers {
                let snap = engine
                    .mux_engine
                    .inspect_inbound_track(layer.local_rx_ssrc, layer.primary_ssrc, t0)
                    .unwrap();
                assert_eq!(snap.fec_packets_rx, 1, "flex={use_flex} rid={}", layer.rid);
                assert_eq!(
                    snap.fec_repaired_pkts, 1,
                    "flex={use_flex} rid={}",
                    layer.rid
                );
            }
        }
        let output = logs.contents();
        assert!(output.contains("whip.fec"), "{output}");
        assert!(output.contains("malformed FlexFEC"), "{output}");
        assert!(output.contains("malformed video RED"), "{output}");
        assert!(output.contains("malformed audio RED"), "{output}");
    }
}
