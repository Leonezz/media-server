//! WHIP demultiplexing, per-RID recovery and media timestamp alignment.
use std::{collections::VecDeque, time::Instant};

use codec_common::audio::{AudioConfig, OpusConfig};
use rtp_formats::{
    codec::{
        flexfec::FlexFecPacket,
        opus::{RtpOpusFmtp, RtpOpusSequencer},
        red::unwrap_red_packet,
        sample_audio::{RtpSampleAudioSequencer, SampleAudioKind},
        telephone_event::RtpDtmfSequencer,
    },
    header::decode_transport_wide_cc,
    packet::{
        RtpTrivialPacket,
        sequencer::{RtpBufferItem, RtpBufferedSequencer},
    },
    payload_types::{RtpAudioCodec, RtpVideoCodec},
};
use rtp_session::{
    fec::FecReceiver,
    mux::{InboundRtxResult, RtpMuxedEngine},
    twcc::TwccReceiver,
};
use stream_center::gop::MediaFrame;
use wire_codec::{WireDecode, WireEncode};
use yams_diagnostics::{Diagnostic, FailureCount};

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
    pub(super) has_video_fec: bool,
    pub(super) audio_fec_rx: Option<FecReceiver>,
    pub(super) fec_failures: FailureCount,
    pub(super) twcc_receiver: TwccReceiver,
    audio_codec: RtpAudioCodec,
    audio_clock_rate: u64,
    audio_channels: codec_common::audio::ChannelLayout,
    audio: Option<(
        Box<dyn RtpBufferedSequencer + Send>,
        rtp_adapter::RtpMediaClock,
    )>,
    dtmf: Option<(u8, RtpDtmfSequencer)>,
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

impl WhipIngress {
    pub(super) fn new(
        now: Instant,
        negotiated: &NegotiatedSession,
        mux: &mut RtpMuxedEngine,
        events: &mut VecDeque<WebRtcPeerEvent>,
    ) -> Self {
        let mut video_layers = Vec::new();
        let has_video_fec =
            negotiated.role == SessionRole::WhipPublish && negotiated.video_fec.is_some();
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
                        has_video_fec,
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
                            has_video_fec,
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
            let mut audio_codec = RtpAudioCodec::Opus;
            let mut audio_clock_rate = 48_000u64;
            let mut audio_channels = codec_common::audio::ChannelLayout::Stereo;
            let mut dtmf = None;
            if let Some(a) = &negotiated.audio {
                audio_codec = a.codec;
                audio_clock_rate = u64::from(a.clock_rate);
                let negotiated_ch = a.channels.unwrap_or(match a.codec {
                    RtpAudioCodec::Opus => 2,
                    _ => 1,
                });
                dtmf = a
                    .telephone_event
                    .map(|te| (te.payload_type, RtpDtmfSequencer::new(te.clock_rate)));
                let cfg = match a.codec {
                    RtpAudioCodec::Opus => AudioConfig::Opus(
                        a.fmtp
                            .as_deref()
                            .and_then(|s| s.parse::<RtpOpusFmtp>().ok())
                            .map_or_else(OpusConfig::default, |f| f.to_opus_config()),
                    ),
                    RtpAudioCodec::Pcmu => AudioConfig::G711(
                        codec_common::audio::G711Config::try_new(
                            codec_common::audio::G711Law::MuLaw,
                            a.clock_rate,
                            negotiated_ch,
                        )
                        .unwrap_or_else(|_| codec_common::audio::G711Config::pcmu()),
                    ),
                    RtpAudioCodec::Pcma => AudioConfig::G711(
                        codec_common::audio::G711Config::try_new(
                            codec_common::audio::G711Law::ALaw,
                            a.clock_rate,
                            negotiated_ch,
                        )
                        .unwrap_or_else(|_| codec_common::audio::G711Config::pcma()),
                    ),
                    RtpAudioCodec::G722 => {
                        AudioConfig::G722(codec_common::audio::G722Config::default())
                    }
                    _ => AudioConfig::Opus(OpusConfig::default()),
                };
                if let Ok(audio_format) = cfg.audio_format() {
                    audio_channels = audio_format.channels;
                    events.push_back(WebRtcPeerEvent::IngressMediaFrame(
                        MediaFrame::AudioConfig {
                            timestamp_nano: 0,
                            audio_format,
                            config: Box::new(cfg),
                        },
                    ));
                }
            }
            return Self {
                video_layers,
                remote_video_ssrc: negotiated.video.as_ref().and_then(|v| v.remote_ssrc),
                remote_audio_ssrc: negotiated.audio.as_ref().and_then(|a| a.remote_ssrc),
                has_video_fec,
                audio_fec_rx: negotiated.audio_fec.is_some().then(|| {
                    let mut rx =
                        FecReceiver::new(negotiated.audio.as_ref().and_then(|a| a.remote_ssrc));
                    if let Some(a) = &negotiated.audio {
                        rx.set_media_pt(a.payload_type);
                    }
                    rx
                }),
                fec_failures: FailureCount::default(),
                twcc_receiver: TwccReceiver::with_epoch(now),
                audio_codec,
                audio_clock_rate,
                audio_channels,
                audio: None,
                dtmf,
                rejected_audio: FailureCount::default(),
                session_media_epoch: None,
                initial_remb_sent: false,
            };
        }
        Self {
            video_layers,
            remote_video_ssrc: negotiated.video.as_ref().and_then(|v| v.remote_ssrc),
            remote_audio_ssrc: negotiated.audio.as_ref().and_then(|a| a.remote_ssrc),
            has_video_fec,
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
            fec_failures: FailureCount::default(),
            twcc_receiver: TwccReceiver::with_epoch(now),
            audio_codec: RtpAudioCodec::Opus,
            audio_clock_rate: 48_000,
            audio_channels: codec_common::audio::ChannelLayout::Stereo,
            audio: None,
            dtmf: None,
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
        diagnostics: &mut super::PeerDiagnostics,
    ) {
        let ssrc = packet.header.ssrc;
        let (clock, ready) = if let Some((sequencer, clock)) = self
            .audio
            .as_mut()
            .filter(|_| self.remote_audio_ssrc == Some(ssrc))
        {
            (
                clock,
                depacketize(
                    sequencer.as_mut(),
                    packet,
                    &mut self.rejected_audio,
                    None,
                    diagnostics,
                )
                .ready,
            )
        } else {
            // A padding probe or a corrupt first packet must not set the media
            // epoch, reserve a sequence number or displace a working source.
            let mut sequencer: Box<dyn RtpBufferedSequencer + Send> = match self.audio_codec {
                RtpAudioCodec::Pcmu => Box::new(RtpSampleAudioSequencer::new(
                    SampleAudioKind::Pcmu,
                    self.audio_channels.count(),
                )),
                RtpAudioCodec::Pcma => Box::new(RtpSampleAudioSequencer::new(
                    SampleAudioKind::Pcma,
                    self.audio_channels.count(),
                )),
                RtpAudioCodec::G722 => {
                    Box::new(RtpSampleAudioSequencer::new(SampleAudioKind::G722, 1))
                }
                _ => Box::new(RtpOpusSequencer::new(256, 1)),
            };
            let ready = depacketize(
                sequencer.as_mut(),
                packet,
                &mut self.rejected_audio,
                None,
                diagnostics,
            )
            .ready;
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
            if let Some(frame) =
                clock.frame_with_channels(item, self.audio_clock_rate, self.audio_channels)
            {
                events.push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
            }
        }
    }

    fn receive_dtmf(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
        events: &mut VecDeque<WebRtcPeerEvent>,
        diagnostics: &mut super::PeerDiagnostics,
    ) {
        let Some((_, seq)) = self.dtmf.as_mut() else {
            return;
        };
        if let Some(expected_ssrc) = self.remote_audio_ssrc
            && packet.header.ssrc != expected_ssrc
        {
            if let Some(count) = self.rejected_audio.record() {
                diagnostics.push(super::PeerDiagnostic::DtmfSsrc {
                    ssrc: packet.header.ssrc,
                    expected_ssrc,
                    count,
                });
            }
            return;
        }
        match seq.push(&packet) {
            Ok(Some(ev)) => {
                let ts_ns = self.session_media_epoch.map_or(0, |epoch| {
                    now.saturating_duration_since(epoch).as_nanos() as u64
                });
                events.push_back(WebRtcPeerEvent::IngressMediaFrame(
                    rtp_adapter::engine::RtpIngestTrackEngine::dtmf_event_to_frame(ev, ts_ns),
                ));
            }
            Ok(None) => {}
            Err(error) => {
                if let Some(count) = self.rejected_audio.record() {
                    diagnostics.push(super::PeerDiagnostic::Dtmf {
                        report: yams_diagnostics::DiagnosticReport::capture(&error)
                            .with_fallback(error.diagnostic_or("rtp.dtmf")),
                        count,
                    });
                }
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

    fn negotiated_rid_index(&self, rid: &str) -> Option<usize> {
        // Internal names ("main" or SIM fallback labels) are not wire RIDs.
        let video = self.negotiated.video.as_ref()?;
        if !video.rids.iter().any(|declared| declared.id == rid) {
            return None;
        }
        self.ingress
            .video_layers
            .iter()
            .position(|layer| layer.layer_id.as_deref() == Some(rid))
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
            return repaired_rid
                .is_none_or(|rid| self.negotiated_rid_index(rid) == Some(idx))
                .then_some(idx);
        }
        if let Some(rid) = repaired_rid {
            let idx = self.negotiated_rid_index(rid)?;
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
                self.ingress.has_video_fec,
            );
        }
        layer.primary_ssrc = Some(ssrc);
        layer.paused = false;
        Some(idx)
    }

    pub(super) fn resolve_primary_layer_index(
        &mut self,
        ssrc: u32,
        rid_ext: Option<&str>,
    ) -> Option<usize> {
        if let Some(idx) = self
            .ingress
            .video_layers
            .iter()
            .position(|l| l.primary_ssrc == Some(ssrc))
        {
            return rid_ext
                .is_none_or(|rid| self.negotiated_rid_index(rid) == Some(idx))
                .then_some(idx);
        }
        if let Some(rid) = rid_ext {
            return self.bind_primary(self.negotiated_rid_index(rid)?, ssrc);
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
            let local_rx_ssrc = self.ingress.video_layers[layer_idx].local_rx_ssrc;
            let raw_len = pkt.encoded_len() as u64;
            let Some(fec_rx) = self.ingress.video_layers[layer_idx].fec_rx.as_mut() else {
                return;
            };
            match fec_rx.on_flexfec_decoded(fec, raw_len) {
                Ok(recovered) => {
                    self.mux_engine
                        .record_fec_packet_rx(local_rx_ssrc, 1, raw_len);
                    for rec in recovered {
                        let rec_ssrc = rec.header.ssrc;
                        let rec_seq = rec.header.sequence_number;
                        self.mux_engine
                            .mark_fec_repaired(local_rx_ssrc, rec_ssrc, rec_seq);
                        self.obs.on_fec_recovered(1);
                        self.push_layer_rtp_packet(now, layer_idx, rec);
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
        let mut red_video_recovered = Vec::new();
        let pkt = if let Some(NegotiatedVideoFec::RedUlpFec { red_pt, ulpfec_pt }) =
            self.negotiated.video_fec
            && pt == red_pt
            && self.ingress.has_video_fec
        {
            let layer_idx = match self
                .ingress
                .video_layers
                .iter()
                .position(|l| l.primary_ssrc == Some(pkt.header.ssrc))
            {
                Some(idx) => {
                    if header_rid
                        .as_deref()
                        .is_some_and(|rid| self.negotiated_rid_index(rid) != Some(idx))
                    {
                        return;
                    }
                    idx
                }
                None => {
                    // Validate RED syntax before binding an unknown SSRC to a layer.
                    if let Err(error) = unwrap_red_packet(&pkt) {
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
                    let Some(idx) =
                        self.resolve_primary_layer_index(pkt.header.ssrc, header_rid.as_deref())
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
            match fec_rx.on_red_packet(&pkt, Some(ulpfec_pt)) {
                Ok((primary, recovered)) => {
                    let after = fec_rx.stats();
                    let pkt_delta = after.fec_packets_rx.saturating_sub(before.fec_packets_rx);
                    let byte_delta = after.fec_bytes_rx.saturating_sub(before.fec_bytes_rx);
                    if pkt_delta > 0 {
                        self.mux_engine
                            .record_fec_packet_rx(local_rx_ssrc, pkt_delta, byte_delta);
                    }
                    red_video_recovered = recovered;
                    let Some(primary) = primary else {
                        for rec in red_video_recovered {
                            let rec_ssrc = rec.header.ssrc;
                            let rec_seq = rec.header.sequence_number;
                            self.mux_engine
                                .mark_fec_repaired(local_rx_ssrc, rec_ssrc, rec_seq);
                            self.obs.on_fec_recovered(1);
                            self.push_layer_rtp_packet(now, layer_idx, rec);
                        }
                        return;
                    };
                    primary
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
            pkt
        };

        // Unwrap inbound audio/red when negotiated.
        if let Some(af) = self.negotiated.audio_fec
            && pkt.header.payload_type() == af.red_pt
            && let Some(fec_rx) = self.ingress.audio_fec_rx.as_mut()
        {
            let before = fec_rx.stats();
            let (primary, recovered) = match fec_rx.on_red_packet(&pkt, None) {
                Ok(out) => out,
                Err(error) => {
                    if let Some(count) = self.ingress.fec_failures.record() {
                        self.diagnostics
                            .push(super::PeerDiagnostic::AudioRedPacket {
                                report: yams_diagnostics::DiagnosticReport::capture(&error)
                                    .with_fallback(error.diagnostic_or("rtp.fec_packet")),
                                ssrc: pkt.header.ssrc,
                                pt: pkt.header.payload_type(),
                                sequence: pkt.header.sequence_number,
                                count,
                            });
                    }
                    return;
                }
            };
            let after = fec_rx.stats();
            let pkt_delta = after.fec_packets_rx.saturating_sub(before.fec_packets_rx);
            let byte_delta = after.fec_bytes_rx.saturating_sub(before.fec_bytes_rx);
            if let Some(local_a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc) {
                if pkt_delta > 0 {
                    self.mux_engine
                        .record_fec_packet_rx(local_a_ssrc, pkt_delta, byte_delta);
                }
                if !recovered.is_empty() {
                    let count = recovered.len() as u64;
                    self.mux_engine.record_fec_repaired(local_a_ssrc, count);
                    self.obs.on_fec_recovered(count);
                }
                for rec in recovered {
                    self.ingress
                        .receive_audio(now, rec, &mut self.events, &mut self.diagnostics);
                }
                if let Some(prim) = primary {
                    self.mux_engine
                        .record_remote_rtp_for_receiver(local_a_ssrc, &prim, now);
                    self.ingress
                        .receive_audio(now, prim, &mut self.events, &mut self.diagnostics);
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
        let is_dtmf = !is_video
            && self
                .ingress
                .dtmf
                .as_ref()
                .is_some_and(|(dtmf_pt, _)| *dtmf_pt == pt)
            && self
                .negotiated
                .audio
                .as_ref()
                .is_some_and(|a| header_mid.as_deref().is_none_or(|m| m == a.mid));
        let is_audio = !is_video
            && !is_dtmf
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
            if let Some(fec_rx) = self.ingress.video_layers[layer_idx].fec_rx.as_mut() {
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
        } else if is_dtmf {
            self.ingress
                .receive_dtmf(now, pkt, &mut self.events, &mut self.diagnostics);
        } else if is_audio
            && let Some(local_a_ssrc) = self.negotiated.audio.as_ref().map(|a| a.ssrc)
        {
            self.mux_engine
                .record_remote_rtp_for_receiver(local_a_ssrc, &pkt, now);
            self.ingress
                .receive_audio(now, pkt, &mut self.events, &mut self.diagnostics);
        }
    }

    fn push_layer_rtp_packet(&mut self, now: Instant, layer_idx: usize, pkt: RtpTrivialPacket) {
        let ordered = self.ingress.video_layers[layer_idx].enqueue(now, pkt, &mut self.diagnostics);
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
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let now = Instant::now();
        let mut ingress = WhipIngress {
            video_layers: vec![],
            remote_video_ssrc: None,
            remote_audio_ssrc: Some(42),
            has_video_fec: false,
            audio_fec_rx: None,
            fec_failures: FailureCount::default(),
            twcc_receiver: TwccReceiver::with_epoch(now),
            audio: None,
            dtmf: None,
            audio_codec: RtpAudioCodec::Opus,
            audio_clock_rate: 48_000,
            audio_channels: codec_common::audio::ChannelLayout::Stereo,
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
        assert!(!logs.contents().contains("whip.depacketize"));
        crate::session::report_peer_diagnostics(&mut diagnostics);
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

    #[test]
    fn simulcast_fec_isolates_layers_sharing_seq_numbers_avoids_double_count_and_logs_malformed() {
        use rtp_formats::{
            codec::{flexfec::generate_flexfec, red::wrap_red_packet, ulpfec::generate_ulpfec},
            header::{PayloadType, RtpHeaderBuilder},
            payload_types::RtpVideoCodec,
        };
        use webrtc_formats::sdp_extension::rfc8830::MsidSemantic;

        use crate::{
            cert::ServerCertificate,
            engine::WebRtcPeerEngine,
            ice::{IceAgent, IceAgentConfig, IceRole},
            negotiate::{
                NegotiatedAudioFec, NegotiatedExtMap, NegotiatedSimulcastLayer, NegotiatedTrack,
                NegotiatedVideoFec,
            },
            obs::WebRtcSessionObs,
            types::IceMode,
        };
        use rtp_formats::payload_types::RtpAudioCodec;
        use rtp_session::clock::ClockAnchor;
        use std::time::{Duration, UNIX_EPOCH};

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
            let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
            let cert = ServerCertificate::generate().unwrap();
            let ice = IceAgent::new(t0, IceAgentConfig::default());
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
            let negotiated = crate::negotiate::NegotiatedSession {
                role: SessionRole::WhipPublish,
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
                    clock_rate: 90_000,
                    channels: None,
                    ssrc: 0x5000,
                    remote_ssrc: Some(0x1111),
                    codec: RtpVideoCodec::Vp8,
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

            // Both layers share identical seq numbers (10, 11, 12) and timestamps; seq 11 is lost on both!
            let l0 = mk_pkt(0x1111, 96, 10, 90_000, true, vp8_key(0x10));
            let l1 = mk_pkt(0x1111, 96, 11, 93_000, true, vp8_key(0x12));
            let l2 = mk_pkt(0x1111, 96, 12, 96_000, true, vp8_key(0x14));
            let h0 = mk_pkt(0x2222, 96, 10, 90_000, true, vp8_key(0x20));
            let h1 = mk_pkt(0x2222, 96, 11, 93_000, true, vp8_key(0x22));
            let h2 = mk_pkt(0x2222, 96, 12, 96_000, true, vp8_key(0x24));

            for p in [l0.clone(), h0.clone(), l2.clone(), h2.clone()] {
                let raw = p.encode_to_bytes().unwrap();
                let _ = engine.mux_engine.on_incoming_rtp(&raw, t0).unwrap();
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
