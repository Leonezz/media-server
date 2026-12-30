//! Pure Sans-I/O RIST session engine reusing `rtp-session` (`LossDetector`, `PacketHistory`, `RtpTrivialSequencer`).

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use rist_formats::{
    GrePacket, MAX_RIST_NACK_RANGES, RIST_APP_NAME, RIST_APP_SUBTYPE_ECHO_REQUEST,
    RIST_APP_SUBTYPE_ECHO_RESPONSE, RIST_APP_SUBTYPE_RANGE_NACK, RIST_ECHO_PAYLOAD_LEN,
    RistRangeNack, RistSeqRange, is_retransmitted_ssrc, original_ssrc, retransmit_ssrc,
};
use rtp_formats::{
    header::{PayloadType, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        sequencer::{RtpTrivialSequencer, SequencerGapWatchdog},
    },
    rtcp::{
        RtcpPacket,
        app::RtcpAppPacket,
        common_header::RtcpCommonHeader,
        compound_packet::{RtcpCompoundPacket, RtcpValidationMode},
        feedback::{NackEntry, RtcpFeedbackPacket, RtcpNackPacket},
        payload_types::RtcpPayloadType,
        receiver_report::RtcpReceiverReport,
        sdes::RtcpSourceDescriptionPacket,
    },
};
use rtp_session::{
    loss_detector::LossDetector, mux::is_rtcp_packet, packet_history::PacketHistory,
};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::{RistProtoError, RistProtoResult},
    url::RistProfile,
};

pub const MP2T_PAYLOAD_TYPE: u8 = 33;
const DEFAULT_HISTORY_CAPACITY: usize = 2048;
const DEFAULT_NACK_INTERVAL: Duration = Duration::from_millis(25);
// VSF TR-06-1:2020 §5.2.1. Use the longest allowed interval to minimize
// periodic overhead. Every NACK and echo reply already contains RR + SDES.
const MAX_RTCP_INTERVAL: Duration = Duration::from_millis(100);
const DEFAULT_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(1000);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REXMIT_PER_RTCP: usize = 256;
const MIN_REXMIT_COOLDOWN: Duration = Duration::from_millis(25);
const MAX_REXMIT_PER_SEQ: u32 = 4;
// A normal RTCP heartbeat arrives once per MAX_RTCP_INTERVAL. Allow
// scheduling jitter, but never turn a burst of queued reports into a burst of
// challenges. These are YAMS egress admission limits, not wire constants.
const ECHO_RETRY_INTERVAL: Duration = Duration::from_millis(50);
const MAX_ECHO_RETRIES: u8 = 2;

#[cfg(test)]
mod echo_tests;

#[derive(Debug, Clone, Copy)]
struct RexmitState {
    last_at: Instant,
    count: u32,
}

fn constant_time_eq_8(a: &[u8], b: &[u8; 8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn encode_echo_app(
    writer: &mut ByteWriter<'_>,
    subtype: u8,
    ssrc: u32,
    nonce: [u8; 8],
    delay: u32,
) -> RistProtoResult<()> {
    let mut payload = BytesMut::with_capacity(RIST_ECHO_PAYLOAD_LEN);
    payload.extend_from_slice(&nonce);
    payload.extend_from_slice(&delay.to_be_bytes());
    let pkt = RtcpAppPacket {
        header: RtcpCommonHeader {
            version: 2,
            padding: false,
            count: subtype,
            payload_type: RtcpPayloadType::App,
            length: 5,
        },
        ssrc,
        name: RIST_APP_NAME,
        payload: payload.freeze(),
    };
    pkt.encode(writer)?;
    Ok(())
}

/// Convert a signed nanosecond PTS/DTS into a wrapping 90 kHz RTP timestamp using `i128` arithmetic.
pub fn rtp_timestamp_90khz(pts_ns: i128, start_offset: u32) -> u32 {
    let ticks = pts_ns.saturating_mul(90_000).div_euclid(1_000_000_000);
    start_offset.wrapping_add(ticks as i64 as u32)
}

/// Order unique RTP sequence numbers along the contiguous arc modulo `2^16`
/// (starting immediately after the largest wrap-aware gap). Merge all gaps
/// before splitting reports at the per-packet range limit.
fn build_wrap_merged_ranges(seqs: impl IntoIterator<Item = u16>) -> Vec<RistSeqRange> {
    let mut unique: Vec<u16> = seqs.into_iter().collect();
    if unique.is_empty() {
        return Vec::new();
    }
    unique.sort_unstable();
    unique.dedup();
    if unique.len() > 1 {
        let mut best_idx = 0usize;
        let mut max_gap = 0u16;
        for i in 0..unique.len() {
            let next = unique[(i + 1) % unique.len()];
            let gap = next.wrapping_sub(unique[i]);
            if gap > max_gap {
                max_gap = gap;
                best_idx = (i + 1) % unique.len();
            }
        }
        unique.rotate_left(best_idx);
    }
    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i < unique.len() {
        let start = unique[i];
        let mut additional = 0u16;
        while i + 1 < unique.len()
            && unique[i + 1] == start.wrapping_add(additional.saturating_add(1))
            && additional < u16::MAX
        {
            additional += 1;
            i += 1;
        }
        ranges.push(RistSeqRange { start, additional });
        i += 1;
    }
    ranges
}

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

/// Packets that can introduce a Main Profile peer. Listening senders
/// may impose a stricter policy on media than on keep-alive and RTCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainFirstPacket {
    KeepAlive,
    CompoundRtcp,
    Media,
}

impl MainFirstPacket {
    pub fn classify(bytes: Bytes) -> Option<Self> {
        let gre = GrePacket::decode_exact(bytes).ok()?;
        if gre.is_keepalive() {
            return Some(Self::KeepAlive);
        }
        let (_, _, inner) = gre.split_reduced_overhead()?;
        if is_rtcp_packet(&inner) {
            RtcpCompoundPacket::decode_exact_with_mode(inner, RtcpValidationMode::Compound).ok()?;
            Some(Self::CompoundRtcp)
        } else {
            let packet = RtpTrivialPacket::decode_exact(inner).ok()?;
            (packet.header.payload_type() == MP2T_PAYLOAD_TYPE).then_some(Self::Media)
        }
    }
}

/// Outcome of processing one datagram from the already bound egress peer.
#[derive(Debug, PartialEq, Eq)]
pub enum EchoProgress {
    Confirmed,
    Waiting,
    Rejected,
    Expired,
}

enum EchoPhase {
    Sending,
    Waiting { retry_after: Instant },
    Finished,
}

/// A single egress confirmation. Dropping it cancels all remaining retries.
/// No timer sends a packet and no input extends the original deadline.
pub struct PendingEcho<'a> {
    engine: &'a mut RistSessionEngine,
    nonce: [u8; 8],
    challenge: RistAction,
    deadline: Instant,
    phase: EchoPhase,
    retries_left: u8,
}

impl PendingEcho<'_> {
    /// The first attempt and all retries carry the same nonce and SSRC.
    pub fn pending_challenge(&self, now: Instant) -> Option<&RistAction> {
        (now < self.deadline && matches!(self.phase, EchoPhase::Sending)).then_some(&self.challenge)
    }

    /// Rate-limit from actual send completion, including a failed attempt.
    pub fn on_attempt_finished(&mut self, now: Instant) {
        if matches!(self.phase, EchoPhase::Sending) {
            self.phase = EchoPhase::Waiting {
                retry_after: now + ECHO_RETRY_INTERVAL,
            };
        }
    }

    /// Only the driver that owns the registered peer may supply input here.
    /// Check arrival as well as processing time so stale queued heartbeats
    /// cannot restart the exchange. Stop driving on Confirmed or Expired.
    pub fn on_datagram(
        &mut self,
        bytes: Bytes,
        received_at: Instant,
        now: Instant,
    ) -> EchoProgress {
        if now >= self.deadline || received_at >= self.deadline {
            self.phase = EchoPhase::Finished;
            return EchoProgress::Expired;
        }
        let EchoPhase::Waiting { retry_after } = self.phase else {
            return EchoProgress::Rejected;
        };
        let outcome = self.engine.check_echo(bytes, &self.nonce, received_at);
        if outcome == EchoProgress::Confirmed {
            self.phase = EchoPhase::Finished;
        } else if outcome == EchoProgress::Waiting
            && self.retries_left > 0
            && received_at >= retry_after
        {
            self.retries_left -= 1;
            self.phase = EchoPhase::Sending;
        }
        outcome
    }
}

pub struct RistSessionEngine {
    cfg: RistSessionConfig,
    next_seq: u16,
    history: PacketHistory,
    rexmit_state: HashMap<u16, RexmitState>,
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
            rexmit_state: HashMap::new(),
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

    /// Original SSRC of the current inbound RTP stream, independent of retransmissions.
    pub fn media_ssrc(&self) -> Option<u32> {
        self.media_ssrc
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
        self.rexmit_state.remove(&seq);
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
        // TR-06-2:2023 §5.1. Unsupported tunneled packets still count
        // as activity on an established tunnel. Only reduced UDP goes on
        // to the RTP/RTCP handlers.
        self.last_recv_at = now;
        let Some((_, _, body)) = gre.split_reduced_overhead() else {
            return Ok(Vec::new());
        };
        if is_rtcp_packet(&body) {
            self.on_rtcp_datagram(body, now)
        } else {
            self.on_rtp_datagram(body, now)
        }
    }

    /// Handle one inbound RTP datagram (primary even SSRC or retransmitted odd SSRC).
    pub fn on_rtp_datagram(
        &mut self,
        bytes: Bytes,
        now: Instant,
    ) -> RistProtoResult<Vec<RistAction>> {
        let mut pkt = RtpTrivialPacket::decode_exact(bytes)?;
        if pkt.header.payload_type() != MP2T_PAYLOAD_TYPE {
            return Err(RistProtoError::InvalidPacket(
                "expected RTP payload type 33 (MP2T)",
            ));
        }
        let raw_ssrc = pkt.header.ssrc;
        let is_rexmit = is_retransmitted_ssrc(raw_ssrc);
        let base_ssrc = original_ssrc(raw_ssrc);
        // An old repair may have the exact sequence number missing from the
        // new source. Reject it before changing its clock, gap window or route.
        if self.cfg.profile == RistProfile::Simple
            && self.media_ssrc != Some(base_ssrc)
            && !crate::simple::can_start_media(&pkt)
        {
            return Err(RistProtoError::InvalidPacket(
                "expected primary media to establish Simple Profile source",
            ));
        }
        self.last_recv_at = now;
        self.received_packets += 1;
        if let Some(prev_ssrc) = self.media_ssrc
            && prev_ssrc != base_ssrc
        {
            let max_age = Duration::from_millis(u64::from(self.cfg.buffer_ms).max(40));
            self.loss_detector = LossDetector::new(512).with_max_age(max_age);
            self.sequencer = RtpTrivialSequencer::new_realtime(512);
            self.gap_watchdog = SequencerGapWatchdog::new(max_age);
        }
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
                self.append_nack_actions(base_ssrc, &entries, &mut actions)?;
                self.last_rtcp_at = now;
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
        // The reduced-size parser also accepts standalone APP and RTPFB packets.
        // Both those and full RR + SDES compounds use the same RIST syntax.
        let compound =
            RtcpCompoundPacket::decode_exact_with_mode(bytes, RtcpValidationMode::ReducedSize)?;
        let expected_ssrc = original_ssrc(self.cfg.sender_ssrc);
        let mut seen = HashSet::new();
        let mut missing_seqs = Vec::new();
        let mut echo_req: Option<(u32, [u8; 8])> = None;
        let mut push_seq = |seq: u16| -> bool {
            if missing_seqs.len() < MAX_REXMIT_PER_RTCP && seen.insert(seq) {
                missing_seqs.push(seq);
            }
            missing_seqs.len() >= MAX_REXMIT_PER_RTCP
        };

        // VSF TR-06-1:2020 §§5.3.2.1–5.3.2.2 allow either value of the
        // retransmit bit. A Range APP has no separate packet-sender SSRC.
        // Keep validating the remaining compound after reaching the repair
        // budget so an invalid tail cannot commit earlier requests.
        for packet in compound.packets() {
            match packet {
                RtcpPacket::App(app)
                    if app.name == RIST_APP_NAME
                        && app.header.count == RIST_APP_SUBTYPE_RANGE_NACK =>
                {
                    let nack = RistRangeNack::from_app_fields(
                        app.header.count,
                        app.ssrc,
                        app.name,
                        app.payload.clone(),
                    )?;
                    if original_ssrc(nack.media_ssrc) != expected_ssrc {
                        continue;
                    }
                    for seq in nack.ranges.into_iter().flat_map(RistSeqRange::iter_seqs) {
                        if push_seq(seq) {
                            break;
                        }
                    }
                }
                RtcpPacket::App(app)
                    if app.name == RIST_APP_NAME
                        && app.header.count == RIST_APP_SUBTYPE_ECHO_REQUEST
                        && app.payload.len() == RIST_ECHO_PAYLOAD_LEN
                        && echo_req.is_none() =>
                {
                    let mut nonce = [0u8; 8];
                    nonce.copy_from_slice(&app.payload[..8]);
                    echo_req = Some((app.ssrc, nonce));
                }
                RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack))
                    if original_ssrc(nack.media_ssrc) == expected_ssrc =>
                {
                    for seq in nack
                        .entries
                        .iter()
                        .flat_map(NackEntry::lost_sequence_numbers)
                    {
                        if push_seq(seq) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        self.last_recv_at = now;

        // Retransmit matched packets using odd SSRC (`retransmit_ssrc`), enforcing
        // per-sequence cooldown and max retransmission count to prevent amplification.
        let mut actions = Vec::new();
        for seq in missing_seqs {
            let Some(orig) = self.history.get(seq) else {
                continue;
            };
            if let Some(state) = self.rexmit_state.get(&seq)
                && (state.count >= MAX_REXMIT_PER_SEQ
                    || now.saturating_duration_since(state.last_at) < MIN_REXMIT_COOLDOWN)
            {
                continue;
            }
            if !self.rexmit_state.contains_key(&seq)
                && self.rexmit_state.len() >= DEFAULT_HISTORY_CAPACITY
            {
                self.rexmit_state
                    .retain(|s, _| self.history.get(*s).is_some());
            }
            let count = self
                .rexmit_state
                .get(&seq)
                .map_or(1, |s| s.count.saturating_add(1));
            self.rexmit_state.insert(
                seq,
                RexmitState {
                    last_at: now,
                    count,
                },
            );
            let mut rex = orig.clone();
            rex.header.ssrc = retransmit_ssrc(orig.header.ssrc);
            let raw = Self::encode_rtp(&rex)?;
            actions.push(self.emit_rtp(raw)?);
            self.rexmit_packets += 1;
        }
        if let Some((echo_ssrc, nonce)) = echo_req {
            actions.push(self.build_echo_response_action(echo_ssrc, nonce)?);
            self.last_rtcp_at = now;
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

    fn build_echo_response_action(
        &self,
        echo_ssrc: u32,
        nonce: [u8; 8],
    ) -> RistProtoResult<RistAction> {
        let mut buf = BytesMut::with_capacity(52);
        let mut writer = ByteWriter::new(&mut buf);
        self.encode_rr_sdes(&mut writer)?;
        encode_echo_app(
            &mut writer,
            RIST_APP_SUBTYPE_ECHO_RESPONSE,
            echo_ssrc,
            nonce,
            0,
        )?;
        self.emit_rtcp(buf.freeze())
    }

    /// Build a VSF TR-06-1 / TR-06-2 RTCP `APP("RIST")` echo request carrying an unpredictable
    /// 64-bit `nonce` and this session's `sender_ssrc` (wrapped in GRE for Main Profile).
    pub fn build_echo_challenge(&self, nonce: [u8; 8]) -> RistProtoResult<RistAction> {
        let mut buf = BytesMut::with_capacity(52);
        let mut writer = ByteWriter::new(&mut buf);
        self.encode_rr_sdes(&mut writer)?;
        encode_echo_app(
            &mut writer,
            RIST_APP_SUBTYPE_ECHO_REQUEST,
            original_ssrc(self.cfg.sender_ssrc),
            nonce,
            0,
        )?;
        self.emit_rtcp(buf.freeze())
    }

    /// Begin one fixed-deadline exchange with a bounded, heartbeat-driven retry budget.
    pub fn begin_echo_confirmation(
        &mut self,
        nonce: [u8; 8],
        deadline: Instant,
    ) -> RistProtoResult<PendingEcho<'_>> {
        let challenge = self.build_echo_challenge(nonce)?;
        Ok(PendingEcho {
            engine: self,
            nonce,
            challenge,
            deadline,
            phase: EchoPhase::Sending,
            retries_left: MAX_ECHO_RETRIES,
        })
    }

    /// Verify an inbound handshake response against this session's `sender_ssrc` and
    /// `expected_nonce`.
    ///
    /// Rejects GRE keepalives, RTP-in-GRE packets, bare RR/SDES packets, echoed requests,
    /// and responses carrying a different SSRC or nonce (preventing off-path bypass and
    /// cross-server reflection).
    pub fn confirm_echo_response(
        &mut self,
        bytes: Bytes,
        expected_nonce: &[u8; 8],
        now: Instant,
    ) -> bool {
        self.check_echo(bytes, expected_nonce, now) == EchoProgress::Confirmed
    }

    fn check_echo(&mut self, bytes: Bytes, expected_nonce: &[u8; 8], now: Instant) -> EchoProgress {
        let rtcp_bytes = match self.cfg.profile {
            RistProfile::Main => {
                let Ok(gre) = GrePacket::decode_exact(bytes) else {
                    return EchoProgress::Rejected;
                };
                let Some((_src, _dst, inner)) = gre.split_reduced_overhead() else {
                    return EchoProgress::Rejected;
                };
                inner
            }
            RistProfile::Simple => bytes,
        };
        let Ok(compound) =
            RtcpCompoundPacket::decode_exact_with_mode(rtcp_bytes, RtcpValidationMode::Compound)
        else {
            return EchoProgress::Rejected;
        };
        // Compound validation already requires a non-empty CNAME for the
        // reporting SSRC. No APP, feedback or other payload can solicit a retry.
        if let [
            RtcpPacket::ReceiverReport(rr),
            RtcpPacket::SourceDescription(sdes),
        ] = compound.packets()
            && rr.report_blocks().is_empty()
            && rr.profile_specific_extension().is_none()
            && sdes.chunks().len() == 1
            && sdes.chunks()[0].items.len() == 1
        {
            return EchoProgress::Waiting;
        }
        let expected_ssrc = original_ssrc(self.cfg.sender_ssrc);
        let matched = compound.packets().iter().any(|p| match p {
            RtcpPacket::App(app) => {
                app.header.count == RIST_APP_SUBTYPE_ECHO_RESPONSE
                    && app.name == RIST_APP_NAME
                    && app.ssrc == expected_ssrc
                    && app.payload.len() == RIST_ECHO_PAYLOAD_LEN
                    && constant_time_eq_8(&app.payload[..8], expected_nonce)
            }
            _ => false,
        });
        if matched {
            self.last_recv_at = now;
            EchoProgress::Confirmed
        } else {
            EchoProgress::Rejected
        }
    }

    fn append_nack_actions(
        &self,
        media_ssrc: u32,
        entries: &[NackEntry],
        actions: &mut Vec<RistAction>,
    ) -> RistProtoResult<()> {
        match self.cfg.nack_mode {
            RistNackMode::RangeApp => {
                let ranges = build_wrap_merged_ranges(
                    entries.iter().flat_map(NackEntry::lost_sequence_numbers),
                );
                for chunk in ranges.chunks(MAX_RIST_NACK_RANGES) {
                    let nack = RistRangeNack {
                        media_ssrc,
                        ranges: chunk.to_vec(),
                    };
                    actions.push(self.compound_nack(&nack)?);
                }
            }
            RistNackMode::GenericRtpfb => {
                let nack = RtcpNackPacket::new(self.cfg.sender_ssrc, media_ssrc, entries.to_vec());
                actions.push(self.compound_nack(&nack)?);
            }
        }
        Ok(())
    }

    fn compound_nack<N: WireEncode>(&self, nack: &N) -> RistProtoResult<RistAction>
    where
        RistProtoError: From<N::Error>,
    {
        // Each datagram carries its own RR + SDES (VSF TR-06-1:2020 §5.2.1).
        let mut buf = BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        self.encode_rr_sdes(&mut writer)?;
        nack.encode(&mut writer)?;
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
                self.append_nack_actions(media_ssrc, &outcome.nacks, &mut actions)?;
                self.last_rtcp_at = now;
            }
            self.last_nack_at = now;
        }

        for ready in self.gap_watchdog.observe_and_poll(now, &mut self.sequencer) {
            if !ready.payload.is_empty() {
                actions.push(RistAction::DeliverTs(ready.payload));
            }
        }

        if now.saturating_duration_since(self.last_rtcp_at) >= MAX_RTCP_INTERVAL {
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

    pub fn idle_deadline(&self) -> Instant {
        self.last_recv_at + self.cfg.idle_timeout
    }

    pub fn next_deadline(&self, now: Instant) -> Instant {
        let idle = self.idle_deadline();
        let rtcp = self.last_rtcp_at + MAX_RTCP_INTERVAL;
        let mut d = idle.min(rtcp);
        if self.media_ssrc.is_some() && self.loss_detector.missing_count() > 0 {
            d = d.min(self.last_nack_at + DEFAULT_NACK_INTERVAL);
        }
        if let Some(gap_due) = self.gap_watchdog.next_timeout() {
            d = d.min(gap_due.max(now));
        }
        if self.cfg.profile == RistProfile::Main {
            d = d.min(self.last_keepalive_at + DEFAULT_KEEPALIVE_INTERVAL);
        }
        d
    }
}
