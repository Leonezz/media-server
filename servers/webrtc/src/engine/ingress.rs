//! WHIP demultiplexing, per-RID recovery and media timestamp alignment.
use std::{collections::VecDeque, time::Instant};

use codec_common::audio::{AudioConfig, AudioFormat, OpusConfig, SampleFormat};
use rtp_formats::{
    codec::opus::{OPUS_RTP_CLOCK_RATE, RtpOpusFmtp, RtpOpusSequencer},
    header::decode_transport_wide_cc,
    packet::{
        RtpTrivialPacket,
        sequencer::{RtpBufferItem, RtpBufferedSequencer},
    },
    payload_types::RtpVideoCodec,
};
use rtp_session::{
    fec::FecReceiver,
    mux::{InboundRtxResult, RtpMuxedEngine},
    twcc::TwccReceiver,
};
use stream_center::gop::MediaFrame;
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, FailureCount, log_failure};

use super::{WebRtcPeerEngine, WebRtcPeerEvent, tracks::InboundVideoLayer};
use crate::{
    negotiate::{NegotiatedSession, NegotiatedVideoFec, SessionRole},
    obs::SimulcastLayerSample,
};

const FEC_NACK_HOLDOFF: std::time::Duration = std::time::Duration::from_millis(15);

pub(super) struct WhipIngress {
    pub(super) video_layers: Vec<InboundVideoLayer>,
    pub(super) remote_video_ssrc: Option<u32>,
    pub(super) remote_audio_ssrc: Option<u32>,
    pub(super) video_fec_rx: Option<FecReceiver>,
    pub(super) audio_fec_rx: Option<FecReceiver>,
    pub(super) twcc_receiver: TwccReceiver,
    audio: Option<(RtpOpusSequencer, rtp_adapter::RtpMediaClock)>,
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
) -> Depacketized {
    let sequence = packet.header.sequence_number;
    let ssrc = packet.header.ssrc;
    let pt = packet.header.payload_type();
    let timestamp = packet.header.timestamp;
    let result = sequencer.enqueue(packet);
    if let Err(error) = &result
        && let Some(count) = failures.record()
    {
        log_failure!(
            DEBUG,
            "whip.depacketize",
            error,
            error.diagnostic_or("rtp.rejected"),
            "WHIP depacketizer rejected a packet",
            ssrc = ssrc,
            pt = pt,
            trigger_sequence = sequence,
            trigger_timestamp = timestamp,
            video_layer = video_layer,
            count = count
        );
    }
    Depacketized {
        ready: sequencer.try_dump(),
        rejected: result.is_err(),
    }
}

impl WhipIngress {
    pub(super) fn new(
        now: Instant,
        negotiated: &NegotiatedSession,
        mux: &mut RtpMuxedEngine,
        events: &mut VecDeque<WebRtcPeerEvent>,
    ) -> Self {
        let mut video_layers = Vec::new();
        if negotiated.role == SessionRole::WhipPublish {
            if let Some(v) = &negotiated.video {
                if v.simulcast_layers.is_empty() {
                    video_layers.push(InboundVideoLayer::register(
                        mux,
                        v,
                        0,
                        None,
                        v.remote_ssrc,
                        v.rtx.and_then(|rtx| rtx.remote_ssrc),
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
                        ));
                    }
                }
                for ssrc in video_layers.iter().filter_map(|layer| layer.primary_ssrc) {
                    mux.add_track(ssrc, 90_000, 2_000_000, None, 256);
                    mux.set_track_codec(ssrc, v.payload_type, v.codec.as_sdp_name());
                    if negotiated.video_fec.is_some() {
                        mux.set_nack_holdoff(ssrc, FEC_NACK_HOLDOFF);
                    }
                }
            }
            if let Some(a) = &negotiated.audio {
                let opus_cfg = a
                    .fmtp
                    .as_deref()
                    .and_then(|s| s.parse::<RtpOpusFmtp>().ok())
                    .map_or_else(OpusConfig::default, |f| f.to_opus_config());
                events.push_back(WebRtcPeerEvent::IngressMediaFrame(
                    MediaFrame::AudioConfig {
                        timestamp_nano: 0,
                        audio_format: AudioFormat {
                            sample_rate: opus_cfg.sample_rate,
                            sample_format: SampleFormat::S16,
                            channels: opus_cfg.channels,
                        },
                        config: Box::new(AudioConfig::Opus(opus_cfg)),
                    },
                ));
            }
        }
        Self {
            video_layers,
            remote_video_ssrc: negotiated.video.as_ref().and_then(|v| v.remote_ssrc),
            remote_audio_ssrc: negotiated.audio.as_ref().and_then(|a| a.remote_ssrc),
            video_fec_rx: (negotiated.role == SessionRole::WhipPublish
                && negotiated.video_fec.is_some())
            .then(|| {
                let mut rx =
                    FecReceiver::new(negotiated.video.as_ref().and_then(|v| v.remote_ssrc));
                if let Some(v) = &negotiated.video {
                    rx.set_media_pt(v.payload_type);
                }
                rx
            }),
            audio_fec_rx: (negotiated.role == SessionRole::WhipPublish
                && negotiated.audio_fec.is_some())
            .then(|| {
                let mut rx =
                    FecReceiver::new(negotiated.audio.as_ref().and_then(|a| a.remote_ssrc));
                if let Some(a) = &negotiated.audio {
                    rx.set_media_pt(a.payload_type);
                }
                rx
            }),
            twcc_receiver: TwccReceiver::with_epoch(now),
            audio: None,
            rejected_audio: FailureCount::default(),
            session_media_epoch: None,
            initial_remb_sent: false,
        }
    }

    fn receive_audio(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
        events: &mut VecDeque<WebRtcPeerEvent>,
    ) {
        let ssrc = packet.header.ssrc;
        let (clock, ready) = if let Some((sequencer, clock)) = self
            .audio
            .as_mut()
            .filter(|_| self.remote_audio_ssrc == Some(ssrc))
        {
            (
                clock,
                depacketize(sequencer, packet, &mut self.rejected_audio, None).ready,
            )
        } else {
            // A padding probe or a corrupt first packet must not set the media
            // epoch, reserve a sequence number or displace a working source.
            let mut sequencer = RtpOpusSequencer::new(256, 1);
            let ready = depacketize(&mut sequencer, packet, &mut self.rejected_audio, None).ready;
            let Some(first) = ready.first() else {
                return;
            };
            let epoch = *self.session_media_epoch.get_or_insert(now);
            let clock = rtp_adapter::RtpMediaClock::new(
                first.rtp_timestamp(),
                now.saturating_duration_since(epoch).as_nanos() as u64,
            );
            self.remote_audio_ssrc = Some(ssrc);
            let (_, clock) = self.audio.insert((sequencer, clock));
            (clock, ready)
        };
        for item in ready {
            if let Some(frame) = clock.frame(item, OPUS_RTP_CLOCK_RATE) {
                events.push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
            }
        }
    }

    pub(super) fn next_gap_timeout(&self) -> Option<Instant> {
        self.video_layers
            .iter()
            .filter_map(InboundVideoLayer::next_timeout)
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
        for idx in 0..self.ingress.video_layers.len() {
            let packets = self.ingress.video_layers[idx].poll_gap(now);
            if !packets.is_empty() {
                self.feed_layer_sequencer(now, idx, packets);
            }
        }
    }

    fn resolve_rtx_layer_index(
        &mut self,
        ssrc: u32,
        repaired_rid: Option<&str>,
        rtx_pt: u8,
    ) -> Option<usize> {
        if let Some(idx) = self
            .ingress
            .video_layers
            .iter()
            .position(|l| l.rtx_ssrc == Some(ssrc))
        {
            return Some(idx);
        }
        if let Some(rid) = repaired_rid
            && let Some(idx) = self.ingress.video_layers.iter().position(|l| l.rid == rid)
        {
            let local_rx_ssrc = self.ingress.video_layers[idx].local_rx_ssrc;
            self.ingress.video_layers[idx].rtx_ssrc = Some(ssrc);
            self.mux_engine
                .configure_inbound_rtx(local_rx_ssrc, rtx_pt, Some(ssrc));
            return Some(idx);
        }
        if self.ingress.video_layers.len() == 1 && self.ingress.video_layers[0].layer_id.is_none() {
            let local_rx_ssrc = self.ingress.video_layers[0].local_rx_ssrc;
            self.ingress.video_layers[0].rtx_ssrc = Some(ssrc);
            self.mux_engine
                .configure_inbound_rtx(local_rx_ssrc, rtx_pt, Some(ssrc));
            return Some(0);
        }
        None
    }

    fn bind_primary(&mut self, idx: usize, ssrc: u32) -> Option<usize> {
        let layer = &mut self.ingress.video_layers[idx];
        if let Some(previous) = layer.primary_ssrc
            && previous != ssrc
        {
            let track = self.negotiated.video.as_ref()?;
            // A replacement source cannot complete the previous source's pending fragments.
            self.mux_engine.remove_track(previous);
            *layer = InboundVideoLayer::register(
                &mut self.mux_engine,
                track,
                idx,
                layer.layer_id.clone(),
                Some(ssrc),
                None,
            );
        }
        layer.primary_ssrc = Some(ssrc);
        layer.paused = false;
        Some(idx)
    }

    fn resolve_primary_layer_index(&mut self, ssrc: u32, rid_ext: Option<&str>) -> Option<usize> {
        if let Some(idx) = self
            .ingress
            .video_layers
            .iter()
            .position(|l| l.primary_ssrc == Some(ssrc))
        {
            return Some(idx);
        }
        if let Some(rid) = rid_ext {
            if let Some(idx) = self.ingress.video_layers.iter().position(|l| l.rid == rid) {
                return self.bind_primary(idx, ssrc);
            }
            if let Some(ref v) = self.negotiated.video {
                let new_idx = self.ingress.video_layers.len();

                self.ingress.video_layers.push(InboundVideoLayer::register(
                    &mut self.mux_engine,
                    v,
                    new_idx,
                    Some(rid.to_owned()),
                    Some(ssrc),
                    None,
                ));
                return Some(new_idx);
            }
        }
        if self.ingress.video_layers.len() == 1 && self.ingress.video_layers[0].layer_id.is_none() {
            return self.bind_primary(0, ssrc);
        }
        let unbound_active: Vec<usize> = self
            .ingress
            .video_layers
            .iter()
            .enumerate()
            .filter_map(|(i, l)| (l.primary_ssrc.is_none() && !l.paused).then_some(i))
            .collect();
        if unbound_active.len() == 1 {
            let idx = unbound_active[0];
            self.ingress.video_layers[idx].primary_ssrc = Some(ssrc);
            return Some(idx);
        }
        None
    }

    pub(super) fn handle_incoming_whip_rtp(&mut self, now: Instant, pkt: RtpTrivialPacket) {
        if let Some(twcc_id) = self.negotiated.extmap.transport_wide_cc
            && let Some(payload) = pkt.header.get_extension_payload(twcc_id)
            && let Some(twcc_seq) = decode_transport_wide_cc(&payload)
        {
            self.obs.on_twcc_pkt_rx();
            self.ingress.twcc_receiver.on_packet(twcc_seq, now);
        }

        let header_mid = self
            .negotiated
            .extmap
            .mid
            .and_then(|mid_id| pkt.header.get_extension_payload(mid_id))
            .and_then(|bytes| std::str::from_utf8(&bytes).ok().map(str::to_owned));
        let header_rid = self
            .negotiated
            .extmap
            .rtp_stream_id
            .and_then(|id| pkt.header.get_extension_payload(id))
            .and_then(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()
                    .map(|s| s.trim_end_matches('\0').to_owned())
            })
            .filter(|s| !s.is_empty());
        let header_repaired_rid = self
            .negotiated
            .extmap
            .repaired_rtp_stream_id
            .and_then(|id| pkt.header.get_extension_payload(id))
            .and_then(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()
                    .map(|s| s.trim_end_matches('\0').to_owned())
            })
            .filter(|s| !s.is_empty());

        let pt = pkt.header.payload_type();

        // Route inbound FlexFEC-03 repair packets before primary media matching.
        if let Some(NegotiatedVideoFec::FlexFec { payload_type, .. }) = self.negotiated.video_fec
            && pt == payload_type
            && let Some(fec_rx) = self.ingress.video_fec_rx.as_mut()
        {
            let allowed_ssrcs: Vec<u32> = self
                .ingress
                .video_layers
                .iter()
                .filter_map(|l| l.primary_ssrc)
                .collect();
            if allowed_ssrcs.is_empty() {
                return;
            }
            if let Ok(recovered) = fec_rx.on_flexfec_packet_for(&pkt, &allowed_ssrcs) {
                if let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) {
                    self.mux_engine
                        .record_fec_rx(local_v_ssrc, pkt.encoded_len() as u64, 0);
                }
                for rec in recovered {
                    let rec_ssrc = rec.header.ssrc;
                    let rec_seq = rec.header.sequence_number;
                    if let Some(layer_idx) = self
                        .ingress
                        .video_layers
                        .iter()
                        .position(|l| l.primary_ssrc == Some(rec_ssrc))
                    {
                        let local_rx_ssrc = self.ingress.video_layers[layer_idx].local_rx_ssrc;
                        self.mux_engine
                            .mark_fec_repaired(local_rx_ssrc, rec_ssrc, rec_seq);
                        self.obs.on_fec_recovered(1);
                        self.push_layer_rtp_packet(now, layer_idx, rec);
                    }
                }
            }
            return;
        }

        // Unwrap inbound video RED/ULPFEC when negotiated.
        let mut red_video_recovered = Vec::new();
        let pkt = if let Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) =
            self.negotiated.video_fec
            && pt == red_pt
            && let Some(fec_rx) = self.ingress.video_fec_rx.as_mut()
        {
            match fec_rx.on_red_packet(&pkt, Some(ulpfec_pt)) {
                Ok((primary, recovered)) => {
                    red_video_recovered = recovered;
                    let Some(primary) = primary else {
                        if let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) {
                            self.mux_engine.record_fec_rx(
                                local_v_ssrc,
                                pkt.encoded_len() as u64,
                                0,
                            );
                        }
                        for rec in red_video_recovered {
                            let rec_ssrc = rec.header.ssrc;
                            let rec_seq = rec.header.sequence_number;
                            if let Some(layer_idx) = self
                                .ingress
                                .video_layers
                                .iter()
                                .position(|l| l.primary_ssrc == Some(rec_ssrc))
                            {
                                let local_rx_ssrc =
                                    self.ingress.video_layers[layer_idx].local_rx_ssrc;
                                self.mux_engine
                                    .mark_fec_repaired(local_rx_ssrc, rec_ssrc, rec_seq);
                                self.obs.on_fec_recovered(1);
                                self.push_layer_rtp_packet(now, layer_idx, rec);
                            }
                        }
                        return;
                    };
                    primary
                }
                Err(_) => return,
            }
        } else {
            pkt
        };

        // Unwrap inbound audio/red when negotiated.
        if let Some(af) = self.negotiated.audio_fec
            && pkt.header.payload_type() == af.red_pt
            && let Some(fec_rx) = self.ingress.audio_fec_rx.as_mut()
        {
            let Ok((primary, recovered)) = fec_rx.on_red_packet(&pkt, None) else {
                return;
            };
            if let Some(local_a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc) {
                for rec in recovered {
                    self.mux_engine
                        .record_fec_rx(local_a_ssrc, rec.payload.len() as u64, 1);
                    self.obs.on_fec_recovered(1);
                    self.ingress.receive_audio(now, rec, &mut self.events);
                }
                if let Some(prim) = primary {
                    self.mux_engine
                        .record_remote_rtp_for_receiver(local_a_ssrc, &prim, now);
                    self.ingress.receive_audio(now, prim, &mut self.events);
                }
            }
            return;
        }

        let pt = pkt.header.payload_type();
        let ssrc = pkt.header.ssrc;

        if let Some((video_pt, rtx)) = self
            .negotiated
            .video
            .as_ref()
            .and_then(|v| v.rtx.map(|r| (v.payload_type, r)))
            && (pt == rtx.payload_type
                || header_repaired_rid.is_some()
                || self
                    .ingress
                    .video_layers
                    .iter()
                    .any(|l| l.rtx_ssrc == Some(ssrc)))
        {
            if let Some(layer_idx) =
                self.resolve_rtx_layer_index(ssrc, header_repaired_rid.as_deref(), rtx.payload_type)
            {
                let local_rx_ssrc = self.ingress.video_layers[layer_idx].local_rx_ssrc;
                let primary_ssrc = self.ingress.video_layers[layer_idx].primary_ssrc;
                match self.mux_engine.process_inbound_rtx(
                    local_rx_ssrc,
                    primary_ssrc,
                    video_pt,
                    &pkt,
                    now,
                ) {
                    InboundRtxResult::PaddingProbe => {
                        self.obs.on_rtx_rx(true);
                    }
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

        let is_video = self.negotiated.video.as_ref().is_some_and(|v| {
            v.payload_type == pt && header_mid.as_deref().is_none_or(|m| m == v.mid)
        });
        let is_audio = !is_video
            && self.negotiated.audio.as_ref().is_some_and(|a| {
                a.payload_type == pt && header_mid.as_deref().is_none_or(|m| m == a.mid)
            });

        if is_video && let Some(local_v_ssrc) = self.negotiated.video.as_ref().map(|v| v.ssrc) {
            let Some(layer_idx) = self.resolve_primary_layer_index(ssrc, header_rid.as_deref())
            else {
                return;
            };
            let local_rx_ssrc = self.ingress.video_layers[layer_idx].local_rx_ssrc;
            if self.ingress.remote_video_ssrc.is_none() || layer_idx == 0 {
                self.ingress.remote_video_ssrc = Some(ssrc);
            }
            self.mux_engine
                .record_remote_rtp_for_receiver(local_rx_ssrc, &pkt, now);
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
                if let Ok(b) = pkt.encode_to_bytes() {
                    let _ = self.mux_engine.on_incoming_rtp(&b, now);
                }
            }
            if let Some(fec_rx) = self.ingress.video_fec_rx.as_mut() {
                red_video_recovered.extend(fec_rx.on_media_packet(&pkt));
            }
            for rec in red_video_recovered {
                let rec_ssrc = rec.header.ssrc;
                let rec_seq = rec.header.sequence_number;
                self.mux_engine
                    .mark_fec_repaired(local_rx_ssrc, rec_ssrc, rec_seq);
                self.obs.on_fec_recovered(1);
                self.push_layer_rtp_packet(now, layer_idx, rec);
            }
            if !self.ingress.initial_remb_sent && self.send_initial_remb(now, local_v_ssrc) {
                self.ingress.initial_remb_sent = true;
            }
            if self.mux_engine.has_pending_loss(ssrc) {
                let _ = self.maybe_send_layer_nack(now, layer_idx);
            }
            self.push_layer_rtp_packet(now, layer_idx, pkt);
        } else if is_audio
            && let Some(local_a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc)
        {
            self.mux_engine
                .record_remote_rtp_for_receiver(local_a_ssrc, &pkt, now);
            self.ingress.receive_audio(now, pkt, &mut self.events);
        }
    }

    fn push_layer_rtp_packet(&mut self, now: Instant, layer_idx: usize, pkt: RtpTrivialPacket) {
        let ordered = self.ingress.video_layers[layer_idx].enqueue(now, pkt);
        self.feed_layer_sequencer(now, layer_idx, ordered);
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
                            log_failure!(
                                WARN,
                                "whip.read_configuration",
                                &error,
                                error.diagnostic_or("rtp.configuration"),
                                "WHIP discarded an access unit with invalid video configuration",
                                video_layer = layer_idx,
                                rtp_timestamp = item.rtp_timestamp(),
                                count = count
                            );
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
                    self.events.push_back(WebRtcPeerEvent::IngressMediaFrame(
                        config_frame.with_video_layer(layer_tag.clone()),
                    ));
                }
                let layer = &mut self.ingress.video_layers[layer_idx];
                let clock = layer.ts_anchor.get_or_insert_with(|| {
                    let epoch = *self.ingress.session_media_epoch.get_or_insert(started);
                    rtp_adapter::RtpMediaClock::new(
                        item.rtp_timestamp(),
                        started.saturating_duration_since(epoch).as_nanos() as u64,
                    )
                });
                let Some(frame) = clock.frame(item, 90_000) else {
                    continue;
                };
                let frame = frame.with_video_layer(layer_tag.clone());
                self.events
                    .push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rtp_formats::{codec::vp8::RtpVp8Sequencer, header::RtpHeaderBuilder};
    use tokio_util::bytes::Bytes;

    use super::*;

    #[test]
    fn only_valid_opus_can_establish_or_replace_the_whip_clock() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let now = Instant::now();
        let mut ingress = WhipIngress {
            video_layers: vec![],
            remote_video_ssrc: None,
            remote_audio_ssrc: Some(42),
            video_fec_rx: None,
            audio_fec_rx: None,
            twcc_receiver: TwccReceiver::with_epoch(now),
            audio: None,
            rejected_audio: FailureCount::default(),
            session_media_epoch: None,
            initial_remb_sent: false,
        };
        let mut events = VecDeque::new();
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
        ingress.receive_audio(now, packet(42, 1, 48_000, &[0x03]), &mut events);
        ingress.receive_audio(now, packet(42, 2, 48_960, &[]), &mut events);
        assert!(ingress.session_media_epoch.is_none());
        assert!(events.is_empty());
        ingress.receive_audio(now, packet(42, 8, 0, &[0xfc, 1]), &mut events);
        ingress.receive_audio(now, packet(7, 1, 48_000, &[0x03]), &mut events);
        assert_eq!(ingress.remote_audio_ssrc, Some(42));
        ingress.receive_audio(now, packet(42, 9, 960, &[0xfc, 2]), &mut events);
        ingress.receive_audio(
            now + std::time::Duration::from_millis(55),
            packet(7, 2, 59_000, &[0xfc, 3]),
            &mut events,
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
        let output = logs.contents();
        assert_eq!(output.matches("whip.depacketize").count(), 2, "{output}");
        for expected in [
            "ssrc=7",
            "pt=111",
            "trigger_sequence=1",
            "trigger_timestamp=48000",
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
        let bad = packet(5, &[0x80]);
        let good = packet(6, &[0x10, 0x31, 0, 0, 0x55]);
        assert!(
            depacketize(&mut sequencer, bad, &mut failures, Some(0))
                .ready
                .is_empty()
        );
        assert_eq!(failures.total(), 0);
        let Depacketized { ready, rejected } =
            depacketize(&mut sequencer, good, &mut failures, Some(0));
        assert!(rejected);
        assert_eq!(failures.total(), 1);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].get_sequence_number(), 6);
        assert!(sequencer.try_dump().is_empty());
    }
}
