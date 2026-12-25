//! Pure Sans-I/O RIST session engine reusing `rtp-session` (`LossDetector`, `PacketHistory`, `RtpTrivialSequencer`).

use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use rist_formats::{
    GrePacket, RistRangeNack, RistSeqRange, is_retransmitted_ssrc, original_ssrc, retransmit_ssrc,
};
use rtp_formats::{
    header::{PayloadType, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        sequencer::{RtpTrivialSequencer, SequencerGapWatchdog},
    },
    rtcp::{
        RtcpPacket,
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        feedback::{NackEntry, RtcpFeedbackPacket, RtcpNackPacket},
        receiver_report::RtcpReceiverReport,
        sdes::RtcpSourceDescriptionPacket,
    },
};
use rtp_session::{loss_detector::LossDetector, packet_history::PacketHistory};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::{RistProtoError, RistProtoResult},
    url::RistProfile,
};

pub const MP2T_PAYLOAD_TYPE: u8 = 33;
const DEFAULT_HISTORY_CAPACITY: usize = 2048;
const DEFAULT_NACK_INTERVAL: Duration = Duration::from_millis(25);
const DEFAULT_RTCP_INTERVAL: Duration = Duration::from_millis(200);
const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(1000);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RistNackMode {
    /// VSF TR-06-1 RTCP `APP` `"RIST"` (`PT=204`) Range NACK.
    RangeApp,
    /// RFC 4585 Generic NACK (`PT=205`).
    GenericRtpfb,
}

#[derive(Debug, Clone)]
pub struct RistSessionConfig {
    pub profile: RistProfile,
    pub sender_ssrc: u32,
    pub virt_src_port: u16,
    pub virt_dst_port: u16,
    pub buffer_ms: u32,
    pub nack_mode: RistNackMode,
    pub idle_timeout: Duration,
}

impl RistSessionConfig {
    pub fn new(profile: RistProfile, sender_ssrc: u32) -> Self {
        Self {
            profile,
            sender_ssrc: original_ssrc(sender_ssrc),
            virt_src_port: 5000,
            virt_dst_port: 1968,
            buffer_ms: 200,
            nack_mode: RistNackMode::RangeApp,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub enum RistAction {
    /// Simple Profile: send on RTP port (`port`).
    SendRtp(Bytes),
    /// Simple Profile: send on RTCP port (`port + 1`).
    SendRtcp(Bytes),
    /// Main Profile: send GRE-encapsulated packet on single tunnel port.
    SendGre(Bytes),
    /// Delivered in-order MPEG-TS payload (stripped of RTP/GRE headers).
    DeliverTs(Bytes),
    /// Idle timeout expired.
    Closed,
}

pub struct RistSessionEngine {
    cfg: RistSessionConfig,
    next_seq: u16,
    history: PacketHistory,
    loss_detector: LossDetector,
    sequencer: RtpTrivialSequencer,
    gap_watchdog: SequencerGapWatchdog,
    media_ssrc: Option<u32>,
    last_recv_at: Instant,
    last_nack_at: Instant,
    last_rtcp_at: Instant,
    last_keepalive_at: Instant,
    sent_initial_rtcp: bool,
    pub sent_packets: u64,
    pub rexmit_packets: u64,
    pub received_packets: u64,
    pub repaired_packets: u64,
    closed: bool,
}

impl RistSessionEngine {
    pub fn new(cfg: RistSessionConfig, initial_seq: u16, now: Instant) -> Self {
        let max_age = Duration::from_millis(u64::from(cfg.buffer_ms).max(40));
        Self {
            next_seq: initial_seq,
            history: PacketHistory::new(DEFAULT_HISTORY_CAPACITY),
            loss_detector: LossDetector::new(512).with_max_age(max_age),
            sequencer: RtpTrivialSequencer::new_realtime(512),
            gap_watchdog: SequencerGapWatchdog::new(max_age),
            media_ssrc: None,
            last_recv_at: now,
            last_nack_at: now,
            last_rtcp_at: now,
            last_keepalive_at: now,
            sent_initial_rtcp: false,
            sent_packets: 0,
            rexmit_packets: 0,
            received_packets: 0,
            repaired_packets: 0,
            closed: false,
            cfg,
        }
    }

    pub fn profile(&self) -> RistProfile {
        self.cfg.profile
    }

    pub fn sender_ssrc(&self) -> u32 {
        self.cfg.sender_ssrc
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn encode_rtp(pkt: &RtpTrivialPacket) -> RistProtoResult<Bytes> {
        let mut buf = BytesMut::with_capacity(12 + pkt.payload.len());
        pkt.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }

    fn wrap_gre(&self, is_rtcp: bool, raw: Bytes) -> RistProtoResult<Bytes> {
        let dst_port = if is_rtcp {
            self.cfg.virt_dst_port.saturating_add(1)
        } else {
            self.cfg.virt_dst_port
        };
        let src_port = if is_rtcp {
            self.cfg.virt_src_port.saturating_add(1)
        } else {
            self.cfg.virt_src_port
        };
        let gre = GrePacket::reduced_overhead(src_port, dst_port, &raw);
        let mut buf = BytesMut::with_capacity(8 + raw.len());
        gre.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }

    fn emit_rtp(&self, raw: Bytes) -> RistProtoResult<RistAction> {
        match self.cfg.profile {
            RistProfile::Simple => Ok(RistAction::SendRtp(raw)),
            RistProfile::Main => Ok(RistAction::SendGre(self.wrap_gre(false, raw)?)),
        }
    }

    fn emit_rtcp(&self, raw: Bytes) -> RistProtoResult<RistAction> {
        match self.cfg.profile {
            RistProfile::Simple => Ok(RistAction::SendRtcp(raw)),
            RistProfile::Main => Ok(RistAction::SendGre(self.wrap_gre(true, raw)?)),
        }
    }

    /// Packetize one MPEG-TS payload (typically `<= 7 * 188 = 1316` bytes) into RTP PT=33 (even SSRC).
    pub fn send_ts_payload(
        &mut self,
        payload: Bytes,
        rtp_timestamp_90khz: u32,
        now: Instant,
    ) -> RistProtoResult<Vec<RistAction>> {
        if self.closed {
            return Err(RistProtoError::Closed);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        let pt = PayloadType::try_from(MP2T_PAYLOAD_TYPE).expect("valid static PT 33");
        let hdr = RtpHeaderBuilder::new(pt)
            .sequence_number(seq)
            .timestamp(rtp_timestamp_90khz)
            .ssrc(original_ssrc(self.cfg.sender_ssrc))
            .build();
        let pkt = RtpTrivialPacket::new(hdr, payload);
        self.history.record(pkt.clone());
        let raw = Self::encode_rtp(&pkt)?;
        self.sent_packets += 1;
        self.last_keepalive_at = now;
        let mut actions = Vec::with_capacity(2);
        if !self.sent_initial_rtcp {
            self.sent_initial_rtcp = true;
            self.last_rtcp_at = now;
            actions.push(self.build_heartbeat_rtcp_action()?);
        }
        actions.push(self.emit_rtp(raw)?);
        Ok(actions)
    }

    /// Handle one inbound GRE packet (Main Profile).
    pub fn on_gre_datagram(
        &mut self,
        bytes: Bytes,
        now: Instant,
    ) -> RistProtoResult<Vec<RistAction>> {
        let gre = GrePacket::decode_exact(bytes)?;
        self.last_recv_at = now;
        if gre.is_keepalive() {
            Ok(Vec::new())
        } else if let Some((_src, _dst, body)) = gre.split_reduced_overhead() {
            if body.len() >= 2 && matches!(body[1], 200..=207) {
                self.on_rtcp_datagram(body, now)
            } else {
                self.on_rtp_datagram(body, now)
            }
        } else {
            Ok(Vec::new())
        }
    }

    /// Handle one inbound RTP datagram (primary even SSRC or retransmitted odd SSRC).
    pub fn on_rtp_datagram(
        &mut self,
        bytes: Bytes,
        now: Instant,
    ) -> RistProtoResult<Vec<RistAction>> {
        let mut pkt = RtpTrivialPacket::decode_exact(bytes)?;
        self.last_recv_at = now;
        self.received_packets += 1;

        let raw_ssrc = pkt.header.ssrc;
        let is_rexmit = is_retransmitted_ssrc(raw_ssrc);
        let base_ssrc = original_ssrc(raw_ssrc);
        self.media_ssrc = Some(base_ssrc);
        let seq = pkt.header.sequence_number;

        let mut actions = Vec::new();
        if is_rexmit {
            pkt.header.ssrc = base_ssrc;
            if self.loss_detector.on_rtx_repaired(seq) {
                self.repaired_packets += 1;
            }
        } else if self.loss_detector.on_packet_received(seq) {
            let entries = self.loss_detector.poll_nacks(now, Duration::ZERO);
            if !entries.is_empty() {
                actions.push(self.build_nack_action(base_ssrc, &entries)?);
                self.last_nack_at = now;
            }
        }

        if let Ok(()) = self.sequencer.enqueue(pkt) {
            for ready in self.sequencer.try_dump() {
                if !ready.payload.is_empty() {
                    actions.push(RistAction::DeliverTs(ready.payload));
                }
            }
        }
        Ok(actions)
    }

    /// Handle one inbound RTCP datagram (supports both VSF TR-06-1 `APP("RIST")` and RFC 4585 NACK).
    pub fn on_rtcp_datagram(
        &mut self,
        bytes: Bytes,
        now: Instant,
    ) -> RistProtoResult<Vec<RistAction>> {
        self.last_recv_at = now;
        if bytes.len() < 4 {
            return Err(RistProtoError::InvalidPacket(
                "RTCP packet shorter than 4 bytes",
            ));
        }
        // Parse compound RTCP (accepting both strict RFC 3550 SR/RR+SDES+APP/NACK and RR+APP/NACK).
        let mut missing_seqs = Vec::new();
        if let Ok(compound) = RtcpCompoundPacket::decode_exact_with_mode(
            bytes.clone(),
            RtcpValidationMode::ReducedSize,
        ) {
            for p in compound.packets() {
                match p {
                    RtcpPacket::App(app)
                        if app.name == rist_formats::RIST_APP_NAME
                            && app.header.count == 0
                            && app.payload.len() >= 4
                            && app.payload.len().is_multiple_of(4) =>
                    {
                        for chunk in app.payload[4..].as_chunks::<4>().0 {
                            let range = RistSeqRange {
                                start: u16::from_be_bytes([chunk[0], chunk[1]]),
                                additional: u16::from_be_bytes([chunk[2], chunk[3]]),
                            };
                            missing_seqs.extend(range.iter_seqs());
                        }
                    }
                    RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack))
                    | RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Nack(nack)) => {
                        for entry in &nack.entries {
                            missing_seqs.extend(entry.lost_sequence_numbers());
                        }
                    }
                    _ => {}
                }
            }
        } else if bytes[1] == rist_formats::RTCP_PT_APP
            && let Ok(app) = RistRangeNack::decode_exact(bytes)
        {
            for r in app.ranges {
                missing_seqs.extend(r.iter_seqs());
            }
        }

        // Retransmit matched packets using odd SSRC (`retransmit_ssrc`).
        let mut actions = Vec::new();
        for seq in missing_seqs.into_iter().take(256) {
            if let Some(orig) = self.history.get(seq) {
                let mut rex = orig.clone();
                rex.header.ssrc = retransmit_ssrc(orig.header.ssrc);
                let raw = Self::encode_rtp(&rex)?;
                actions.push(self.emit_rtp(raw)?);
                self.rexmit_packets += 1;
            }
        }
        Ok(actions)
    }

    fn encode_rr_sdes(&self, writer: &mut ByteWriter<'_>) -> RistProtoResult<()> {
        let mut rr = RtcpReceiverReport::default();
        rr.sender_ssrc = self.cfg.sender_ssrc;
        rr.encode(writer)?;
        if let Ok(sdes) = RtcpSourceDescriptionPacket::builder()
            .cname(self.cfg.sender_ssrc, "yams-rist".to_owned())
            .and_then(|b| b.build())
        {
            sdes.encode(writer)?;
        }
        Ok(())
    }

    fn build_heartbeat_rtcp_action(&self) -> RistProtoResult<RistAction> {
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        self.encode_rr_sdes(&mut writer)?;
        self.emit_rtcp(buf.freeze())
    }

    fn build_nack_action(
        &self,
        media_ssrc: u32,
        entries: &[NackEntry],
    ) -> RistProtoResult<RistAction> {
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        // Prepend empty RR + SDES CNAME so outgoing RTCP satisfies strict RFC 3550 §6.1 for `librist`.
        self.encode_rr_sdes(&mut writer)?;
        match self.cfg.nack_mode {
            RistNackMode::RangeApp => {
                let mut seqs: Vec<u16> = entries
                    .iter()
                    .flat_map(|e| e.lost_sequence_numbers())
                    .collect();
                seqs.sort_unstable();
                let mut ranges = Vec::new();
                let mut i = 0usize;
                while i < seqs.len() {
                    let start = seqs[i];
                    let mut additional = 0u16;
                    while i + 1 < seqs.len()
                        && seqs[i + 1] == start.wrapping_add(additional.saturating_add(1))
                        && additional < u16::MAX
                    {
                        additional += 1;
                        i += 1;
                    }
                    ranges.push(RistSeqRange { start, additional });
                    i += 1;
                }
                let pkt = RistRangeNack {
                    sender_ssrc: self.cfg.sender_ssrc,
                    media_ssrc,
                    ranges,
                };
                pkt.encode(&mut writer)?;
            }
            RistNackMode::GenericRtpfb => {
                let nack = RtcpNackPacket::new(self.cfg.sender_ssrc, media_ssrc, entries.to_vec());
                nack.encode(&mut writer)?;
            }
        }
        self.emit_rtcp(buf.freeze())
    }

    /// Advance timers: periodic NACK, gap watchdog abandonment, Main GRE keepalive, idle timeout.
    pub fn poll(&mut self, now: Instant) -> RistProtoResult<Vec<RistAction>> {
        if self.closed {
            return Ok(Vec::new());
        }
        if now.saturating_duration_since(self.last_recv_at) >= self.cfg.idle_timeout {
            self.closed = true;
            return Ok(vec![RistAction::Closed]);
        }

        let mut actions = Vec::new();
        if let Some(media_ssrc) = self.media_ssrc
            && now.saturating_duration_since(self.last_nack_at) >= DEFAULT_NACK_INTERVAL
        {
            let outcome = self
                .loss_detector
                .poll_nacks_with_abandoned(now, DEFAULT_NACK_INTERVAL);
            if !outcome.abandoned.is_empty() {
                for ready in self.sequencer.mark_abandoned(&outcome.abandoned) {
                    if !ready.payload.is_empty() {
                        actions.push(RistAction::DeliverTs(ready.payload));
                    }
                }
            }
            if !outcome.nacks.is_empty() {
                actions.push(self.build_nack_action(media_ssrc, &outcome.nacks)?);
            }
            self.last_nack_at = now;
        }

        for ready in self.gap_watchdog.observe_and_poll(now, &mut self.sequencer) {
            if !ready.payload.is_empty() {
                actions.push(RistAction::DeliverTs(ready.payload));
            }
        }

        if now.saturating_duration_since(self.last_rtcp_at) >= DEFAULT_RTCP_INTERVAL {
            actions.push(self.build_heartbeat_rtcp_action()?);
            self.last_rtcp_at = now;
        }

        if self.cfg.profile == RistProfile::Main
            && now.saturating_duration_since(self.last_keepalive_at) >= DEFAULT_KEEPALIVE_INTERVAL
        {
            let gre =
                GrePacket::keepalive(Bytes::from_static(rist_formats::DEFAULT_KEEPALIVE_BODY));
            let mut buf = BytesMut::with_capacity(4 + rist_formats::DEFAULT_KEEPALIVE_BODY.len());
            gre.encode(&mut ByteWriter::new(&mut buf))?;
            actions.push(RistAction::SendGre(buf.freeze()));
            self.last_keepalive_at = now;
        }
        Ok(actions)
    }

    pub fn next_deadline(&self, _now: Instant) -> Instant {
        let idle = self.last_recv_at + self.cfg.idle_timeout;
        let nack = self.last_nack_at + DEFAULT_NACK_INTERVAL;
        let rtcp = self.last_rtcp_at + DEFAULT_RTCP_INTERVAL;
        if self.cfg.profile == RistProfile::Main {
            idle.min(nack)
                .min(rtcp)
                .min(self.last_keepalive_at + DEFAULT_KEEPALIVE_INTERVAL)
        } else {
            idle.min(nack).min(rtcp)
        }
    }
}
