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
const MAX_REXMIT_PER_RTCP: usize = 256;
const MIN_REXMIT_COOLDOWN: Duration = Duration::from_millis(25);
const MAX_REXMIT_PER_SEQ: u32 = 4;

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
/// (starting immediately after the largest wrap-aware gap) and merge into at most
/// `MAX_RIST_NACK_RANGES` [`RistSeqRange`] items.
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
    while i < unique.len() && ranges.len() < MAX_RIST_NACK_RANGES {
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
        if pkt.header.payload_type() != MP2T_PAYLOAD_TYPE {
            return Err(RistProtoError::InvalidPacket(
                "expected RTP payload type 33 (MP2T)",
            ));
        }
        self.last_recv_at = now;
        self.received_packets += 1;

        let raw_ssrc = pkt.header.ssrc;
        let is_rexmit = is_retransmitted_ssrc(raw_ssrc);
        let base_ssrc = original_ssrc(raw_ssrc);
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
        if bytes.len() < 4 {
            return Err(RistProtoError::InvalidPacket(
                "RTCP packet shorter than 4 bytes",
            ));
        }
        let expected_ssrc = original_ssrc(self.cfg.sender_ssrc);
        let mut seen = HashSet::new();
        let mut missing_seqs = Vec::new();
        let mut echo_req: Option<(u32, [u8; 8])> = None;
        let mut push_seq = |seq: u16| -> bool {
            if seen.insert(seq) {
                missing_seqs.push(seq);
            }
            missing_seqs.len() >= MAX_REXMIT_PER_RTCP
        };

        // Parse compound RTCP (accepting both strict RFC 3550 SR/RR+SDES+APP/NACK and RR+APP/NACK).
        if let Ok(compound) = RtcpCompoundPacket::decode_exact_with_mode(
            bytes.clone(),
            RtcpValidationMode::ReducedSize,
        ) {
            self.last_recv_at = now;
            'packets: for p in compound.packets() {
                match p {
                    RtcpPacket::App(app)
                        if app.name == RIST_APP_NAME
                            && app.header.count == RIST_APP_SUBTYPE_RANGE_NACK
                            && app.payload.len() >= 4
                            && app.payload.len().is_multiple_of(4) =>
                    {
                        let media_ssrc = u32::from_be_bytes([
                            app.payload[0],
                            app.payload[1],
                            app.payload[2],
                            app.payload[3],
                        ]);
                        if media_ssrc != expected_ssrc {
                            continue;
                        }
                        for chunk in app.payload[4..].as_chunks::<4>().0 {
                            let range = RistSeqRange {
                                start: u16::from_be_bytes([chunk[0], chunk[1]]),
                                additional: u16::from_be_bytes([chunk[2], chunk[3]]),
                            };
                            for seq in range.iter_seqs() {
                                if push_seq(seq) {
                                    break 'packets;
                                }
                            }
                        }
                    }
                    RtcpPacket::App(app)
                        if app.name == RIST_APP_NAME
                            && app.header.count == RIST_APP_SUBTYPE_ECHO_REQUEST
                            && app.payload.len() == RIST_ECHO_PAYLOAD_LEN =>
                    {
                        if echo_req.is_none() {
                            let mut nonce = [0u8; 8];
                            nonce.copy_from_slice(&app.payload[..8]);
                            echo_req = Some((app.ssrc, nonce));
                        }
                    }
                    RtcpPacket::TransportFeedback(RtcpFeedbackPacket::Nack(nack))
                    | RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Nack(nack)) => {
                        if nack.media_ssrc != expected_ssrc {
                            continue;
                        }
                        for entry in &nack.entries {
                            for seq in entry.lost_sequence_numbers() {
                                if push_seq(seq) {
                                    break 'packets;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        } else if bytes[1] == rist_formats::RTCP_PT_APP {
            let app = RistRangeNack::decode_exact(bytes)?;
            self.last_recv_at = now;
            if app.media_ssrc == expected_ssrc {
                'ranges: for r in app.ranges {
                    for seq in r.iter_seqs() {
                        if push_seq(seq) {
                            break 'ranges;
                        }
                    }
                }
            }
        } else {
            return Err(RistProtoError::InvalidPacket("malformed RTCP datagram"));
        }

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
        let rtcp_bytes = match self.cfg.profile {
            RistProfile::Main => {
                let Ok(gre) = GrePacket::decode_exact(bytes) else {
                    return false;
                };
                if gre.is_keepalive() {
                    return false;
                }
                let Some((_src, _dst, inner)) = gre.split_reduced_overhead() else {
                    return false;
                };
                if inner.len() < 2 || !matches!(inner[1], 200..=207) {
                    return false;
                }
                inner
            }
            RistProfile::Simple => bytes,
        };
        let Ok(compound) =
            RtcpCompoundPacket::decode_exact_with_mode(rtcp_bytes, RtcpValidationMode::Compound)
        else {
            return false;
        };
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
        }
        matched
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
                let ranges = build_wrap_merged_ranges(
                    entries.iter().flat_map(|e| e.lost_sequence_numbers()),
                );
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

    pub fn idle_deadline(&self) -> Instant {
        self.last_recv_at + self.cfg.idle_timeout
    }

    pub fn next_deadline(&self, now: Instant) -> Instant {
        let idle = self.idle_deadline();
        let rtcp = self.last_rtcp_at + DEFAULT_RTCP_INTERVAL;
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
