//! Local RTP/RTCP SSRC registration and per-layer packet reordering.
use std::time::{Duration, Instant};

use rtp_formats::{
    codec::{
        av1::RtpAv1Sequencer,
        h264::{
            packet::sequencer::RtpH264Sequencer, paramters::packetization_mode::PacketizationMode,
        },
        hevc::RtpHevcSequencer,
        vp8::RtpVp8Sequencer,
        vp9::RtpVp9Sequencer,
    },
    packet::{
        RtpTrivialPacket,
        sequencer::{RepairSlot, RtpBufferedSequencer, RtpTrivialSequencer, SequencerGapWatchdog},
    },
    payload_types::RtpVideoCodec,
};
use rtp_session::{fec::FecReceiver, mux::RtpMuxedEngine};
use webrtc_proto::peer::EarlyPadding;
use yams_diagnostics::{Diagnostic, FailureCount};

use crate::negotiate::{NegotiatedSession, NegotiatedTrack, NegotiatedVideoFec, SessionRole};

/// Validate before committing a remote answer or mutating the mux.
pub(super) fn outbound_rtx(
    negotiated: &NegotiatedSession,
) -> rtp_formats::errors::RtpResult<Option<(u32, rtp_formats::header::PayloadType)>> {
    if negotiated.role != SessionRole::WhepPlay {
        return Ok(None);
    }
    negotiated
        .video
        .as_ref()
        .and_then(|v| v.rtx)
        .map(|rtx| Ok((rtx.ssrc, rtx.payload_type.try_into()?)))
        .transpose()
}

/// A server-created WHEP offer only proposes SSRCs. Wait for the answer so a
/// rejected track can never acquire RTCP statistics or retransmission history.
pub(super) fn register_local_tracks(
    mux: &mut RtpMuxedEngine,
    negotiated: &NegotiatedSession,
    outbound_rtx: Option<(u32, rtp_formats::header::PayloadType)>,
) {
    if negotiated.role == SessionRole::WhepPlay && negotiated.remote_ufrag.is_empty() {
        return;
    }
    if let Some(v) = &negotiated.video {
        mux.add_track(
            v.ssrc,
            90_000,
            2_000_000,
            Some(negotiated.local_cname.clone()),
            512,
        );
        mux.set_track_codec(v.ssrc, v.payload_type, v.codec.as_sdp_name());
        if let Some((ssrc, payload_type)) = outbound_rtx {
            mux.configure_outbound_rtx(
                v.ssrc,
                ssrc,
                payload_type,
                90_000,
                Some(negotiated.local_cname.clone()),
            );
            if let Some(NegotiatedVideoFec::RedUlpFec { red_pt, .. }) = negotiated.video_fec {
                mux.set_outbound_rtx_red(v.ssrc, red_pt);
            }
        }
    }
    if let Some(a) = &negotiated.audio {
        mux.add_track(
            a.ssrc,
            u64::from(a.clock_rate),
            128_000,
            Some(negotiated.local_cname.clone()),
            256,
        );
        mux.set_track_codec(a.ssrc, a.payload_type, a.codec.as_sdp_name());
    }
}

fn create_webrtc_video_sequencer(
    codec: RtpVideoCodec,
) -> Box<dyn RtpBufferedSequencer + Send + Sync> {
    match codec {
        RtpVideoCodec::H264 => Box::new(RtpH264Sequencer::new(
            PacketizationMode::NonInterleaved,
            Default::default(),
        )),
        RtpVideoCodec::H265 => Box::new(RtpHevcSequencer::new_passthru()),
        RtpVideoCodec::H266 => {
            unreachable!("WebRTC engine validates the negotiated codec before registering tracks")
        }
        RtpVideoCodec::Av1 => Box::new(RtpAv1Sequencer::new_passthru()),
        RtpVideoCodec::Vp8 => Box::new(RtpVp8Sequencer::new_passthru()),
        RtpVideoCodec::Vp9 => Box::new(RtpVp9Sequencer::new_passthru()),
    }
}

pub(super) struct InboundVideoLayer {
    pub(super) layer_id: Option<String>,
    pub(super) rid: String,
    pub(super) paused: bool,
    pub(super) local_rx_ssrc: u32,
    pub(super) primary_ssrc: Option<u32>,
    pub(super) rtx_ssrc: Option<u32>,
    pub(super) fec_rx: Option<FecReceiver>,
    pub(super) early_padding: EarlyPadding,
    reorder_failures: FailureCount,
    pub(super) rejected_packets: FailureCount,
    pub(super) rejected_units: FailureCount,
    pkt_sequencer: RtpTrivialSequencer,
    gap_watchdog: SequencerGapWatchdog,
    pub(super) continuity: rtp_adapter::engine::RtpPacketContinuity,
    pub(super) video_sequencer: Box<dyn RtpBufferedSequencer + Send + Sync>,
    pub(super) first_fragment: Option<(u32, Instant)>,
    pub(super) ts_anchor: Option<rtp_adapter::RtpMediaClock>,
    pub(super) last_config_sig: Option<Vec<u8>>,
    pub(super) width: Option<u32>,
    pub(super) height: Option<u32>,
}

impl InboundVideoLayer {
    pub(super) const GAP_WAIT: Duration = Duration::from_millis(200);

    pub(super) fn is_missing_sequence(&self, seq: u16) -> bool {
        self.pkt_sequencer.is_missing_sequence(seq)
    }

    pub(super) fn take_early_padding(
        &mut self,
        now: Instant,
        ssrc: u32,
        sequence: u16,
    ) -> Vec<(Instant, RtpTrivialPacket)> {
        self.early_padding.take_missing(now, ssrc, sequence, |seq| {
            self.pkt_sequencer.is_missing_sequence(seq)
        })
    }

    pub(super) fn repair_slot(&self, sequence: u16) -> RepairSlot {
        self.pkt_sequencer.repair_slot(sequence)
    }

    pub(super) fn can_accept_repair(&self, sequence: u16) -> bool {
        self.pkt_sequencer.can_accept_repair(sequence)
    }

    /// The first layer uses the receiver already registered by register_local_tracks.
    /// Additional layers need independent loss history and RTCP contexts.
    pub(super) fn register(
        mux: &mut RtpMuxedEngine,
        track: &NegotiatedTrack<RtpVideoCodec>,
        index: usize,
        rid: Option<String>,
        primary_ssrc: Option<u32>,
        rtx_ssrc: Option<u32>,
        negotiated: &NegotiatedSession,
    ) -> Self {
        let layer_id = rid;
        // A lone RFC 8851 RID can be negotiated without RFC 8853
        // simulcast. Keep its wire identity without inventing a media layer.
        let rid = match (layer_id.as_ref(), track.rids.as_slice()) {
            (Some(id), _) => id.clone(),
            (None, [single]) => single.id.clone(),
            (None, _) => "main".into(),
        };
        let local_rx_ssrc = track.ssrc.wrapping_add((index as u32) * 2);
        let codec = track.codec;
        if index > 0 {
            mux.add_track(
                local_rx_ssrc,
                90_000,
                2_000_000,
                Some(negotiated.local_cname.clone()),
                256,
            );
            mux.set_track_codec(local_rx_ssrc, track.payload_type, codec.as_sdp_name());
        }
        if let Some(rtx) = track.rtx {
            mux.configure_inbound_rtx(local_rx_ssrc, rtx.payload_type, rtx_ssrc);
        }
        let layer = track.simulcast_layers.get(index);
        let paused = layer.is_some_and(|l| l.paused);
        let width = layer.and_then(|l| l.max_width);
        let height = layer.and_then(|l| l.max_height);
        Self {
            layer_id,
            rid,
            paused,
            local_rx_ssrc,
            primary_ssrc,
            rtx_ssrc,
            fec_rx: negotiated.extmap.video_fec_receiver(
                negotiated.video_fec,
                primary_ssrc,
                track.payload_type,
            ),
            reorder_failures: FailureCount::default(),
            early_padding: EarlyPadding::new(Self::GAP_WAIT),
            rejected_packets: FailureCount::default(),
            rejected_units: FailureCount::default(),
            pkt_sequencer: RtpTrivialSequencer::new_realtime(128),
            gap_watchdog: SequencerGapWatchdog::new(Self::GAP_WAIT),
            continuity: rtp_adapter::engine::RtpPacketContinuity::video(codec, track.payload_type),
            video_sequencer: create_webrtc_video_sequencer(codec),
            first_fragment: None,
            ts_anchor: None,
            last_config_sig: None,
            width,
            height,
        }
    }

    pub(super) fn next_timeout(&self) -> Option<Instant> {
        self.gap_watchdog.next_timeout()
    }

    pub(super) fn poll_gap(&mut self, now: Instant) -> Vec<RtpTrivialPacket> {
        self.gap_watchdog
            .observe_and_poll(now, &mut self.pkt_sequencer)
    }

    pub(super) fn enqueue(
        &mut self,
        now: Instant,
        pkt: RtpTrivialPacket,
        diagnostics: &mut super::PeerDiagnostics,
    ) -> (bool, Vec<RtpTrivialPacket>) {
        let sequence = pkt.header.sequence_number;
        let accepted = self.pkt_sequencer.enqueue_if_new(pkt);
        if let Err(error) = &accepted
            && let Some(count) = self.reorder_failures.record()
        {
            diagnostics.push(super::PeerDiagnostic::Reorder {
                report: yams_diagnostics::DiagnosticReport::capture(error)
                    .with_fallback(error.diagnostic_or("rtp.reorder")),
                local_ssrc: self.local_rx_ssrc,
                sequence,
                count,
            });
        }
        let mut out = self.pkt_sequencer.try_dump();
        out.extend(self.poll_gap(now));
        (accepted.unwrap_or(false), out)
    }

    pub(super) fn abandon(&mut self, now: Instant, abandoned: &[u16]) -> Vec<RtpTrivialPacket> {
        let mut out = self.pkt_sequencer.mark_abandoned(abandoned);
        out.extend(self.poll_gap(now));
        out
    }
}
