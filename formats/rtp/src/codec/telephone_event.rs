//! RFC 4733 RTP payload format for DTMF digits, telephony tones, and `telephone-event` fmtp.

use std::collections::VecDeque;

use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, TextCursor, TextFieldError,
    TextInspect, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    header::{PayloadType, RtpHeaderBuilder},
    packet::RtpTrivialPacket,
};

/// Well-known RFC 4733 §3.2 DTMF telephone event codes (`0..=16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DtmfDigit {
    D0 = 0,
    D1 = 1,
    D2 = 2,
    D3 = 3,
    D4 = 4,
    D5 = 5,
    D6 = 6,
    D7 = 7,
    D8 = 8,
    D9 = 9,
    Star = 10,
    Pound = 11,
    A = 12,
    B = 13,
    C = 14,
    D = 15,
    Flash = 16,
}

impl DtmfDigit {
    pub const fn code(self) -> u8 {
        self as u8
    }

    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::D0,
            1 => Self::D1,
            2 => Self::D2,
            3 => Self::D3,
            4 => Self::D4,
            5 => Self::D5,
            6 => Self::D6,
            7 => Self::D7,
            8 => Self::D8,
            9 => Self::D9,
            10 => Self::Star,
            11 => Self::Pound,
            12 => Self::A,
            13 => Self::B,
            14 => Self::C,
            15 => Self::D,
            16 => Self::Flash,
            _ => return None,
        })
    }
}

/// 4-byte RFC 4733 `telephone-event` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "dtmf_event_payload", spec = media_standards::RFC4733, syntax = "2.3")]
#[wire_scope(
    flags,
    doc = "Packed end-of-event flag, reserved bit, and volume octet."
)]
#[wire_transient(reserved, doc = "Reserved bit that must be set to zero.")]
pub struct DtmfEventPayload {
    /// Eight-bit telephone event code identifying the digit or tone.
    pub event: u8,
    /// End-of-event flag marking the final packets of a tone.
    pub end: bool,
    /// Power level of the tone expressed as negative dBm0 (0..=63).
    #[wire(unit = "dBm0")]
    pub volume: u8,
    /// Duration of the tone so far in RTP timestamp units.
    #[wire(unit = "ticks")]
    pub duration: u16,
}

impl DtmfEventPayload {
    pub const LEN: usize = 4;

    pub fn new(event: u8, end: bool, volume: u8, duration: u16) -> RtpResult<Self> {
        if volume > 63 {
            return Err(RtpError::payload_field("dtmf.volume", volume, 0, 63));
        }
        Ok(Self {
            event,
            end,
            volume,
            duration,
        })
    }
}

impl WireInspect for DtmfEventPayload {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> RtpResult<Self> {
        let f = &Self::F;
        let event = c.u8(f.event)?;
        let (end, volume) = c.msb_fields::<1, _, _, RtpError, _>(f.flags, |b| {
            let end = b.bit(f.end)?;
            b.u8_bits(f.reserved, 1)?;
            let volume = b.u8_bits(f.volume, 6)?;
            Ok((end, volume))
        })?;
        let duration = c.u16_be(f.duration)?;
        Ok(Self {
            event,
            end,
            volume,
            duration,
        })
    }
}

impl WireDecode for DtmfEventPayload {
    type Error = RtpError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> RtpResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for DtmfEventPayload {
    type Error = RtpError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> RtpResult<()> {
        if self.volume > 63 {
            return Err(RtpError::payload_field("dtmf.volume", self.volume, 0, 63));
        }
        writer.write_u8(self.event);
        writer.write_u8((u8::from(self.end) << 7) | (self.volume & 0x3F));
        writer.write_u16_be(self.duration);
        Ok(())
    }
}

/// Validated `a=fmtp` event-code list for `telephone-event`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "telephone_event_fmtp", spec = media_standards::RFC4733, syntax = "2.4.1")]
#[wire_transient(comma, doc = "Comma separator between event code entries or ranges.")]
pub struct TelephoneEventFmtp {
    /// Supported inclusive telephone-event code ranges.
    pub ranges: Vec<(u8, u8)>,
}

impl TelephoneEventFmtp {
    pub const DEFAULT_DTMF: &str = "0-16";

    pub fn supports_event(&self, event: u8) -> bool {
        self.ranges
            .iter()
            .any(|&(lo, hi)| (lo..=hi).contains(&event))
    }
}

impl std::fmt::Display for TelephoneEventFmtp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (idx, &(lo, hi)) in self.ranges.iter().enumerate() {
            if idx > 0 {
                f.write_str(",")?;
            }
            if lo == hi {
                write!(f, "{lo}")?;
            } else {
                write!(f, "{lo}-{hi}")?;
            }
        }
        Ok(())
    }
}

impl TextInspect for TelephoneEventFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> RtpResult<Self> {
        let f = &Self::F;
        let root = c.root_str();
        let raw = c.remaining_str().trim();
        if raw.is_empty() {
            return Err(RtpError::TelephoneEventFmtp {
                index: 0,
                source: TextFieldError::invalid(f.ranges, root, raw),
            });
        }
        let mut ranges = Vec::new();
        let mut fields = wire_codec::DelimitedFields::new(raw, ',', f.comma);
        let mut idx = 0u32;
        while let Some(part) = fields.next(c) {
            let trimmed = part.trim();
            let err = || RtpError::TelephoneEventFmtp {
                index: idx,
                source: TextFieldError::invalid(f.ranges, root, part),
            };
            if trimmed.is_empty() {
                return Err(err());
            }
            let mut parsed_range = (0u8, 0u8);
            c.try_map_str(f.ranges, trimmed, |token| {
                if let Some((a, b)) = token.split_once('-') {
                    if a.is_empty() || b.is_empty() || b.contains('-') {
                        return Err(err());
                    }
                    let lo: u8 = a.parse().map_err(|_| err())?;
                    let hi: u8 = b.parse().map_err(|_| err())?;
                    if lo > hi {
                        return Err(err());
                    }
                    parsed_range = (lo, hi);
                } else {
                    let v: u8 = token.parse().map_err(|_| err())?;
                    parsed_range = (v, v);
                }
                Ok(())
            })?;
            let (lo, hi) = parsed_range;
            if ranges
                .iter()
                .any(|&(prev_lo, prev_hi)| lo <= prev_hi && prev_lo <= hi)
            {
                return Err(err());
            }
            ranges.push((lo, hi));
            idx = idx.saturating_add(1);
        }
        c.take_bytes(c.remaining_str().len())?;
        Ok(Self { ranges })
    }
}

/// Completed, deduplicated RFC 4733 tone event emitted by [`RtpDtmfSequencer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfToneEvent {
    pub rtp_timestamp: u32,
    pub clock_rate: u32,
    pub event: u8,
    pub volume_dbm0: u8,
    pub duration_ticks: u16,
    pub end: bool,
}

/// Stateful RFC 4733 receiver that merges repeated event packets sharing the same start
/// `rtp_timestamp` and emits each tone exactly once (when `E=1` arrives or superseded).
#[derive(Debug)]
pub struct RtpDtmfSequencer {
    clock_rate: u32,
    active: Option<DtmfToneEvent>,
    completed: VecDeque<(u32, u8)>,
    max_history: usize,
    ready: VecDeque<DtmfToneEvent>,
    max_ready: usize,
}

impl RtpDtmfSequencer {
    const MAX_READY_EVENTS: usize = 64;

    pub fn new(clock_rate: u32) -> Self {
        Self {
            clock_rate,
            active: None,
            completed: VecDeque::with_capacity(32),
            max_history: 32,
            ready: VecDeque::new(),
            max_ready: Self::MAX_READY_EVENTS,
        }
    }

    #[inline]
    pub const fn clock_rate(&self) -> u32 {
        self.clock_rate
    }

    pub fn push(&mut self, pkt: &RtpTrivialPacket) -> RtpResult<Option<DtmfToneEvent>> {
        let payload = DtmfEventPayload::decode_exact(pkt.payload.clone())?;
        let ts = pkt.header.timestamp;
        if self.completed.contains(&(ts, payload.event)) {
            return Ok(None);
        }
        let mut emitted = None;
        if let Some(prev) = self.active
            && (prev.rtp_timestamp != ts || prev.event != payload.event)
        {
            self.mark_completed(prev.rtp_timestamp, prev.event);
            self.push_ready(prev);
            emitted = Some(prev);
            self.active = None;
        }
        let current = DtmfToneEvent {
            rtp_timestamp: ts,
            clock_rate: self.clock_rate,
            event: payload.event,
            volume_dbm0: payload.volume,
            duration_ticks: self
                .active
                .map_or(payload.duration, |p| p.duration_ticks.max(payload.duration)),
            end: payload.end,
        };
        if payload.end {
            self.active = None;
            self.mark_completed(ts, payload.event);
            self.push_ready(current);
            emitted = Some(current);
        } else {
            self.active = Some(current);
        }
        Ok(emitted)
    }

    pub fn pop_event(&mut self) -> Option<DtmfToneEvent> {
        self.ready.pop_front()
    }

    fn push_ready(&mut self, event: DtmfToneEvent) {
        if self.ready.len() >= self.max_ready {
            self.ready.pop_front();
        }
        self.ready.push_back(event);
    }

    fn mark_completed(&mut self, ts: u32, event: u8) {
        let key = (ts, event);
        if self.completed.len() == self.max_history {
            self.completed.pop_front();
        }
        self.completed.push_back(key);
    }
}

/// Generates RFC 4733 §2.5.1 DTMF packet bursts (`M=1` start packet, updates, 3x `E=1` end).
#[derive(Debug, Clone)]
pub struct RtpDtmfPacketizer {
    ssrc: u32,
    payload_type: PayloadType,
    next_sequence: u16,
}

impl RtpDtmfPacketizer {
    pub fn new(ssrc: u32, payload_type: PayloadType, initial_sequence: u16) -> Self {
        Self {
            ssrc,
            payload_type,
            next_sequence: initial_sequence,
        }
    }

    #[inline]
    pub const fn payload_type(&self) -> PayloadType {
        self.payload_type
    }

    pub fn packetize_tone(
        &mut self,
        start_timestamp: u32,
        event: u8,
        volume: u8,
        total_duration_ticks: u16,
        step_ticks: u16,
    ) -> RtpResult<Vec<RtpTrivialPacket>> {
        let step = step_ticks.max(1);
        let mut packets = Vec::new();
        let mut dur = step.min(total_duration_ticks.max(step));
        let mut first = true;
        while dur < total_duration_ticks {
            let payload = DtmfEventPayload::new(event, false, volume, dur)?.encode_to_bytes()?;
            let mut hdr = RtpHeaderBuilder::new(self.payload_type)
                .ssrc(self.ssrc)
                .marker(first)
                .build();
            hdr.sequence_number = self.next_sequence;
            hdr.timestamp = start_timestamp;
            self.next_sequence = self.next_sequence.wrapping_add(1);
            packets.push(RtpTrivialPacket::new(hdr, payload));
            first = false;
            dur = dur.saturating_add(step).min(total_duration_ticks);
        }
        // RFC 4733 §2.5.1 recommends sending the final packet with E=1 three times.
        let end_payload =
            DtmfEventPayload::new(event, true, volume, total_duration_ticks)?.encode_to_bytes()?;
        for _ in 0..3 {
            let mut hdr = RtpHeaderBuilder::new(self.payload_type)
                .ssrc(self.ssrc)
                .marker(first)
                .build();
            hdr.sequence_number = self.next_sequence;
            hdr.timestamp = start_timestamp;
            self.next_sequence = self.next_sequence.wrapping_add(1);
            packets.push(RtpTrivialPacket::new(hdr, end_payload.clone()));
            first = false;
        }
        Ok(packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    #[test]
    fn dtmf_payload_wire_inspect_and_roundtrip() {
        let payload = DtmfEventPayload::new(DtmfDigit::Pound.code(), true, 10, 1280).unwrap();
        let raw = payload.encode_to_bytes().unwrap();
        assert_eq!(&raw[..], &[11, 0x8A, 0x05, 0x00]);

        let report = DtmfEventPayload::inspect_bytes(raw.clone());
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, payload);
        assert_eq!(parsed, DtmfEventPayload::decode_exact(raw).unwrap());

        for (path, start, end, val) in [
            ("event", 0, 8, SyntaxValue::UInt(11)),
            ("flags.end", 8, 9, SyntaxValue::Bool(true)),
            ("flags.reserved", 9, 10, SyntaxValue::UInt(0)),
            ("flags.volume", 10, 16, SyntaxValue::UInt(10)),
            ("duration", 16, 32, SyntaxValue::UInt(1280)),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Ok);
            assert_eq!(node.span.start.to_wire_bits(), start);
            assert_eq!(node.span.end.to_wire_bits(), end);
            assert_eq!(node.value, val);
            assert_eq!(
                report
                    .tree
                    .node_at_bit(BitPos::from_total_bits(0, start as usize)),
                BitHit::Node(node.id)
            );
        }
    }

    #[test]
    fn telephone_event_fmtp_validates_and_rejects_overlaps() {
        let report = TelephoneEventFmtp::inspect_text("0-16,66,70");
        let parsed = report.parsed.unwrap();
        assert!(parsed.supports_event(0));
        assert!(parsed.supports_event(16));
        assert!(!parsed.supports_event(17));
        assert!(parsed.supports_event(66));
        assert_eq!(parsed.to_string(), "0-16,66,70");
        assert!(report.tree.find_by_path("comma[0]").is_some());
        assert!(report.tree.find_by_path("comma[1]").is_some());

        for bad in ["", "16-0", "0-10,5-12", "0,,2", "abc", "0-256"] {
            assert!(TelephoneEventFmtp::parse_text(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dtmf_sequencer_deduplicates_redundant_end_packets() {
        let pt: PayloadType = 126u8.try_into().unwrap();
        let mut pktz = RtpDtmfPacketizer::new(0x1234, pt, 100);
        let pkts = pktz
            .packetize_tone(8_000, DtmfDigit::D5.code(), 8, 800, 160)
            .unwrap();
        assert_eq!(pkts.len(), 7); // 4 updates + 3 redundant ends

        let mut seq = RtpDtmfSequencer::new(8_000);
        let mut events = Vec::new();
        for pkt in &pkts {
            if let Some(ev) = seq.push(pkt).unwrap() {
                events.push(ev);
            }
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, 5);
        assert_eq!(events[0].volume_dbm0, 8);
        assert_eq!(events[0].duration_ticks, 800);
        assert!(events[0].end);
    }

    #[test]
    fn dtmf_sequencer_same_timestamp_event_change_emits_end() {
        let pt: PayloadType = 126u8.try_into().unwrap();
        let make_pkt = |seq: u16, ts: u32, event: u8, end: bool, dur: u16| {
            let mut hdr = RtpHeaderBuilder::new(pt).ssrc(0x55).build();
            hdr.sequence_number = seq;
            hdr.timestamp = ts;
            let payload = DtmfEventPayload::new(event, end, 10, dur)
                .unwrap()
                .encode_to_bytes()
                .unwrap();
            RtpTrivialPacket::new(hdr, payload)
        };

        let mut seq = RtpDtmfSequencer::new(8_000);
        // Active event 1 at ts=8000 superseded by event 2 at the same ts=8000.
        assert_eq!(seq.push(&make_pkt(1, 8_000, 1, false, 160)).unwrap(), None);
        let superseded = seq
            .push(&make_pkt(2, 8_000, 2, false, 160))
            .unwrap()
            .expect("superseded event 1 should be emitted");
        assert_eq!(superseded.event, 1);
        assert!(!superseded.end);

        let end2 = seq
            .push(&make_pkt(3, 8_000, 2, true, 480))
            .unwrap()
            .expect("event 2 E=1 at the same timestamp must not be dropped");
        assert_eq!(end2.event, 2);
        assert!(end2.end);
        assert_eq!(end2.duration_ticks, 480);

        // Redundant E=1 for event 2 is still deduplicated, while a distinct event 3 still emits E=1.
        assert_eq!(seq.push(&make_pkt(4, 8_000, 2, true, 480)).unwrap(), None);
        let end3 = seq
            .push(&make_pkt(5, 8_000, 3, true, 320))
            .unwrap()
            .expect("new event 3 E=1 at completed timestamp must still emit");
        assert_eq!(end3.event, 3);
        assert!(end3.end);
    }

    #[test]
    fn dtmf_sequencer_caps_ready_queue_dropping_oldest() {
        let pt: PayloadType = 126u8.try_into().unwrap();
        let mut seq = RtpDtmfSequencer::new(8_000);
        let total = RtpDtmfSequencer::MAX_READY_EVENTS + 10;
        for i in 0..total {
            let mut hdr = RtpHeaderBuilder::new(pt).ssrc(0x77).build();
            hdr.sequence_number = i as u16;
            hdr.timestamp = 8_000 + (i as u32) * 160;
            let payload = DtmfEventPayload::new((i % 16) as u8, true, 10, 160)
                .unwrap()
                .encode_to_bytes()
                .unwrap();
            let pkt = RtpTrivialPacket::new(hdr, payload);
            assert!(seq.push(&pkt).unwrap().is_some());
        }
        let mut drained = Vec::new();
        while let Some(ev) = seq.pop_event() {
            drained.push(ev);
        }
        assert_eq!(drained.len(), RtpDtmfSequencer::MAX_READY_EVENTS);
        assert_eq!(drained[0].rtp_timestamp, 8_000 + 10 * 160);
        assert_eq!(
            drained.last().unwrap().rtp_timestamp,
            8_000 + ((total - 1) as u32) * 160
        );
    }
}
