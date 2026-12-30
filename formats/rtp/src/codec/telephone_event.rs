//! RFC 4733 RTP payload format for DTMF digits, telephony tones, and `telephone-event` fmtp.

use std::collections::VecDeque;

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, TextCursor, TextFieldError,
    TextInspect, WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{RtpError, RtpResult},
    header::{PayloadType, RtpHeaderBuilder},
    packet::RtpTrivialPacket,
};

/// DTMF events from RFC 4733 §3.2 and the legacy line flash code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
#[repr(u8)]
#[inspect(table = "rtp.telephone_event.dtmf", spec = media_standards::RFC4733, clause = "3.2")]
pub enum DtmfDigit {
    #[inspect(label = "0")]
    D0 = 0,
    #[inspect(label = "1")]
    D1 = 1,
    #[inspect(label = "2")]
    D2 = 2,
    #[inspect(label = "3")]
    D3 = 3,
    #[inspect(label = "4")]
    D4 = 4,
    #[inspect(label = "5")]
    D5 = 5,
    #[inspect(label = "6")]
    D6 = 6,
    #[inspect(label = "7")]
    D7 = 7,
    #[inspect(label = "8")]
    D8 = 8,
    #[inspect(label = "9")]
    D9 = 9,
    #[inspect(label = "*")]
    Star = 10,
    #[inspect(label = "#")]
    Pound = 11,
    A = 12,
    B = 13,
    C = 14,
    D = 15,
    /// The former line flash event is deprecated and its code is reserved.
    #[inspect(status = reserved, clause = "Table 8")]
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
#[wire_transient(reserved, domain = Reserved, doc = "Reserved bit that must be set to zero.")]
pub struct DtmfEventPayload {
    /// Eight-bit telephone event code identifying the digit or tone.
    #[wire(values = DtmfDigit)]
    pub event: u8,
    /// End-of-event flag marking the final packets of a tone.
    #[wire(domain = Flag)]
    pub end: bool,
    /// Power level of the tone expressed as negative dBm0 (0..=63).
    #[wire(domain = Numeric, unit = "dBm0")]
    pub volume: u8,
    /// Duration of the tone so far in RTP timestamp units.
    #[wire(domain = Numeric, unit = "ticks")]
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
#[wire_transient(comma, domain = Fixed, doc = "Comma separator between event code entries or ranges.")]
pub struct TelephoneEventFmtp {
    /// Supported inclusive telephone-event code ranges.
    #[wire(domain = Structure)]
    pub ranges: Vec<(u8, u8)>,
}

impl TelephoneEventFmtp {
    /// RFC 4733 §2.5.1.1. Without an explicit list, send only DTMF
    /// digits 0–15. Flash can be negotiated explicitly for older peers.
    pub fn implicit_dtmf() -> Self {
        Self {
            ranges: vec![(DtmfDigit::D0.code(), DtmfDigit::D.code())],
        }
    }

    pub fn supported_dtmf() -> Self {
        Self {
            ranges: vec![(DtmfDigit::D0.code(), DtmfDigit::Flash.code())],
        }
    }

    pub fn restrict_to_dtmf(mut self) -> Option<Self> {
        let last = DtmfDigit::Flash.code();
        self.ranges.retain_mut(|(start, end)| {
            *end = (*end).min(last);
            *start <= *end
        });
        (!self.ranges.is_empty()).then_some(self)
    }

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

/// A logical RFC 4733 tone, including all of its contiguous segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtmfToneEvent {
    pub rtp_timestamp: u32,
    pub clock_rate: u32,
    pub event: u8,
    pub volume_dbm0: u8,
    pub duration_ticks: u32,
    pub end: bool,
}

const SEGMENT_TICKS: u32 = u16::MAX as u32;

#[derive(Debug, Clone, Copy)]
struct ReceivedTone {
    ssrc: u32,
    /// Start of the latest segment in ticks since the original event.
    segment: u32,
    event: DtmfToneEvent,
}

/// Stateful RFC 4733 receiver that merges repeated event packets sharing the same start
/// `rtp_timestamp` and emits each tone exactly once (when `E=1` arrives or superseded).
#[derive(Debug)]
pub struct RtpDtmfSequencer {
    clock_rate: u32,
    active: Option<ReceivedTone>,
    completed: VecDeque<ReceivedTone>,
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

    /// Timestamp of the initial segment while a valid event is in progress.
    pub fn active_timestamp(&self) -> Option<u32> {
        self.active.map(|tone| tone.event.rtp_timestamp)
    }

    pub fn push(&mut self, pkt: &RtpTrivialPacket) -> RtpResult<Option<DtmfToneEvent>> {
        let payload = DtmfEventPayload::decode_exact(pkt.payload.clone())?;
        // RFC 4733 §2.3.5 reserves zero for indefinite states, not digits.
        if payload.duration == 0 && DtmfDigit::from_code(payload.event).is_some() {
            return Ok(None);
        }
        let ts = pkt.header.timestamp;
        let ssrc = pkt.header.ssrc;
        let matches = |tone: &ReceivedTone| tone.ssrc == ssrc && tone.event.event == payload.event;
        let reported = |tone: &ReceivedTone| {
            let offset = ts.wrapping_sub(tone.event.rtp_timestamp);
            matches(tone) && offset <= tone.segment && offset.is_multiple_of(SEGMENT_TICKS)
        };
        if self.completed.iter().any(reported) {
            return Ok(None);
        }

        let mut current = ReceivedTone {
            ssrc,
            segment: 0,
            event: DtmfToneEvent {
                rtp_timestamp: ts,
                clock_rate: self.clock_rate,
                event: payload.event,
                volume_dbm0: payload.volume,
                duration_ticks: u32::from(payload.duration),
                end: payload.end,
            },
        };
        let mut emitted = None;
        if let Some(prev) = self.active {
            let offset = ts.wrapping_sub(prev.event.rtp_timestamp);
            if reported(&prev) && offset < prev.segment {
                // A late retransmission of a completed, non-terminal segment.
                return Ok(None);
            }
            // RFC 4733 §2.5.2.3: only an exact, unmarked continuation of
            // a full non-terminal segment belongs to the same tone.
            let continuation = !pkt.header.marker
                && prev.event.duration_ticks - prev.segment == SEGMENT_TICKS
                && offset == prev.event.duration_ticks;
            if matches(&prev) && (offset == prev.segment || continuation) {
                current.event.rtp_timestamp = prev.event.rtp_timestamp;
                current.segment = offset;
                let ticks = u64::from(offset) + u64::from(payload.duration);
                current.event.duration_ticks = u32::try_from(ticks)
                    .map_err(|_| {
                        RtpError::payload_field(
                            "dtmf.duration_ticks",
                            usize::try_from(ticks).unwrap_or(usize::MAX),
                            0,
                            u32::MAX as usize,
                        )
                    })?
                    .max(prev.event.duration_ticks);
            } else {
                self.complete(prev);
                emitted = Some(prev.event);
            }
        }
        if payload.end {
            self.active = None;
            self.complete(current);
            emitted = Some(current.event);
        } else {
            self.active = Some(current);
        }
        Ok(emitted)
    }

    pub fn pop_event(&mut self) -> Option<DtmfToneEvent> {
        self.ready.pop_front()
    }

    fn complete(&mut self, tone: ReceivedTone) {
        if self.ready.len() >= self.max_ready {
            self.ready.pop_front();
        }
        self.ready.push_back(tone.event);
        if self.completed.len() == self.max_history {
            self.completed.pop_front();
        }
        self.completed.push_back(tone);
    }
}

/// A prepared RFC 4733 burst. The packet count is validated before building
/// packets. Timestamps and the sequence number advance independently.
#[derive(Debug, Clone)]
pub struct RtpDtmfPacketizer {
    ssrc: u32,
    payload_type: PayloadType,
    next_sequence: u16,
    active: Option<DtmfToneEvent>,
}

impl RtpDtmfPacketizer {
    pub fn new(ssrc: u32, payload_type: PayloadType, initial_sequence: u16) -> Self {
        Self {
            ssrc,
            payload_type,
            next_sequence: initial_sequence,
            active: None,
        }
    }

    #[inline]
    pub const fn payload_type(&self) -> PayloadType {
        self.payload_type
    }

    /// Complete tones include periodic updates. For a stream of partial reports,
    /// send each update once plus any intervening segment boundaries.
    pub fn packetize_tone(
        &mut self,
        tone: DtmfToneEvent,
        step_ticks: u16,
        max_packets: usize,
    ) -> RtpResult<Vec<RtpTrivialPacket>> {
        // RFC 4733 §§2.5.1.3–4: repeat the final report of *each* segment.
        const COPIES: u64 = 3;
        let total = tone.duration_ticks;
        if total == 0 && DtmfDigit::from_code(tone.event).is_some() {
            return Err(RtpError::payload_field(
                "dtmf.duration_ticks",
                0usize,
                1,
                u32::MAX as usize,
            ));
        }
        let previous = self
            .active
            .filter(|p| p.rtp_timestamp == tone.rtp_timestamp && p.event == tone.event);
        if let Some(previous) = previous
            && previous.duration_ticks > total
        {
            return Err(RtpError::payload_field(
                "dtmf.duration_ticks",
                total as usize,
                previous.duration_ticks as usize,
                u32::MAX as usize,
            ));
        }
        let updates = tone.end && previous.is_none();
        let step = u32::from(step_ticks.max(1));
        // An exact multiple ends on the last full segment, never on a new
        // zero-duration segment. A prior max-duration update closed its segment.
        let last = total.saturating_sub(1) / SEGMENT_TICKS;
        let first = previous.map_or(0, |p| (p.duration_ticks / SEGMENT_TICKS).min(last));
        let tail = total - last * SEGMENT_TICKS;
        let reports = |duration: u32, terminal: bool| {
            let updates = if updates {
                duration.saturating_sub(1) / step
            } else {
                0
            };
            u64::from(updates)
                + if terminal || duration == SEGMENT_TICKS {
                    COPIES
                } else {
                    1
                }
        };
        let count =
            u64::from(last - first) * reports(SEGMENT_TICKS, false) + reports(tail, tone.end);
        let count = usize::try_from(count).unwrap_or(usize::MAX);
        if count > max_packets {
            return Err(RtpError::payload_field(
                "dtmf.packet_count",
                count,
                1,
                max_packets,
            ));
        }
        let mut packets = Vec::with_capacity(count);
        let mut sequence = self.next_sequence;
        for segment in first..=last {
            let offset = segment * SEGMENT_TICKS;
            let duration = (total - offset).min(SEGMENT_TICKS);
            let end = segment == last && tone.end;
            let mut emit = |ticks: u32, end: bool, copies: u64| -> RtpResult<()> {
                let payload =
                    DtmfEventPayload::new(tone.event, end, tone.volume_dbm0, ticks as u16)?
                        .encode_to_bytes()?;
                for _ in 0..copies {
                    let mut hdr = RtpHeaderBuilder::new(self.payload_type)
                        .ssrc(self.ssrc)
                        .marker(previous.is_none() && packets.is_empty())
                        .build();
                    hdr.sequence_number = sequence;
                    hdr.timestamp = tone.rtp_timestamp.wrapping_add(offset);
                    sequence = sequence.wrapping_add(1);
                    packets.push(RtpTrivialPacket::new(hdr, payload.clone()));
                }
                Ok(())
            };
            if updates {
                for ticks in (step..duration).step_by(step as usize) {
                    emit(ticks, false, 1)?;
                }
            }
            let copies = if end || duration == SEGMENT_TICKS {
                COPIES
            } else {
                1
            };
            emit(duration, end, copies)?;
        }
        debug_assert_eq!(packets.len(), count);
        self.next_sequence = sequence;
        self.active = (!tone.end).then_some(tone);
        Ok(packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    #[test]
    fn dtmf_event_codes_resolve_only_the_declared_assignments() {
        use wire_codec::ValueStatus;
        for (event, expected) in [
            (11, Some(("#", ValueStatus::Assigned))),
            (16, Some(("Flash", ValueStatus::Reserved))),
            (255, None),
        ] {
            let report = DtmfEventPayload::inspect_bytes(vec![event, 0, 0, 1].into());
            assert_eq!(report.parsed.unwrap().event, event);
            let node = report.tree.find_by_path("event").unwrap();
            assert_eq!(node.value_info().map(|v| (v.label, v.status)), expected);
        }
    }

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

    fn tone(duration_ticks: u32, end: bool) -> DtmfToneEvent {
        DtmfToneEvent {
            rtp_timestamp: u32::MAX - 400,
            clock_rate: 48_000,
            event: DtmfDigit::D5.code(),
            volume_dbm0: 8,
            duration_ticks,
            end,
        }
    }

    #[test]
    fn dtmf_long_tone_wraps_and_repeats_each_boundary_without_restarting() {
        let mut sender = RtpDtmfPacketizer::new(42, 126.try_into().unwrap(), u16::MAX);
        let long = tone(2 * SEGMENT_TICKS + 320, true);
        // A full segment contains 68 periodic updates and 3 final reports.
        let packets = sender.packetize_tone(long, 960, 145).unwrap();
        assert_eq!(packets.len(), 145);
        let mut rx = RtpDtmfSequencer::new(long.clock_rate);
        for (i, packet) in packets.iter().enumerate() {
            let segment = (i / 71) as u32;
            assert_eq!(packet.header.marker, i == 0);
            assert_eq!(
                packet.header.sequence_number,
                u16::MAX.wrapping_add(i as u16)
            );
            assert_eq!(
                packet.header.timestamp,
                long.rtp_timestamp.wrapping_add(segment * SEGMENT_TICKS)
            );
            let payload = DtmfEventPayload::decode_exact(packet.payload.clone()).unwrap();
            assert_eq!(payload.end, segment == 2);
            assert_eq!(
                payload.duration,
                if segment == 2 {
                    320
                } else if i % 71 >= 68 {
                    u16::MAX
                } else {
                    (i % 71 + 1) as u16 * 960
                }
            );
            assert_eq!(rx.push(packet).unwrap(), (i == 142).then_some(long));
            if i == 75 {
                assert_eq!(rx.push(&packets[69]).unwrap(), None);
            }
        }
        for packet in &packets {
            assert_eq!(rx.push(packet).unwrap(), None);
        }
        assert_eq!(rx.pop_event(), Some(long));
        assert!(rx.pop_event().is_none());
    }

    #[test]
    fn dtmf_segment_join_requires_source_event_marker_and_timestamp_continuity() {
        let mut sender = RtpDtmfPacketizer::new(42, 126.try_into().unwrap(), 9);
        let long = tone(SEGMENT_TICKS + 160, true);
        let packets = sender.packetize_tone(long, u16::MAX, 6).unwrap();
        for case in 0..5 {
            let mut rx = RtpDtmfSequencer::new(long.clock_rate);
            let mut first = packets[0].clone();
            let mut next = packets[3].clone();
            match case {
                0 => next.header.ssrc += 1,
                1 => next.header.marker = true,
                2 => next.header.timestamp += 1,
                3 => {
                    next.payload = DtmfEventPayload::new(7, true, 8, 160)
                        .unwrap()
                        .encode_to_bytes()
                        .unwrap()
                }
                _ => {
                    first.payload = DtmfEventPayload::new(5, false, 8, u16::MAX - 1)
                        .unwrap()
                        .encode_to_bytes()
                        .unwrap()
                }
            }
            assert!(rx.push(&first).unwrap().is_none());
            let event = rx.push(&next).unwrap().unwrap();
            assert_eq!(event.rtp_timestamp, next.header.timestamp);
            assert_eq!(event.duration_ticks, 160);
            assert!(event.end);
            let superseded = rx.pop_event().unwrap();
            assert!(!superseded.end);
            assert_eq!(superseded.rtp_timestamp, first.header.timestamp);
            assert_eq!(rx.pop_event(), Some(event));
            assert!(rx.pop_event().is_none());
        }
        let mut rx = RtpDtmfSequencer::new(long.clock_rate);
        let mut another = packets[3].clone();
        another.header.ssrc += 1;
        assert!(rx.push(&packets[3]).unwrap().is_some());
        assert!(rx.push(&another).unwrap().is_some());
    }

    #[test]
    fn dtmf_partial_reports_and_exact_multiples_preserve_duration_and_budget() {
        let mut sender = RtpDtmfPacketizer::new(42, 126.try_into().unwrap(), 99);
        let mut rx = RtpDtmfSequencer::new(48_000);
        assert!(sender.packetize_tone(tone(0, true), 960, 3).is_err());
        assert!(
            sender
                .packetize_tone(tone(u32::MAX, true), 1, 8192)
                .is_err()
        );
        assert!(
            sender
                .packetize_tone(tone(SEGMENT_TICKS + 1, false), 960, 3)
                .is_err()
        );
        let reports = sender
            .packetize_tone(tone(SEGMENT_TICKS + 1, false), 960, 4)
            .unwrap();
        assert_eq!(reports.len(), 4);
        assert_eq!(reports[0].header.sequence_number, 99);
        assert!(reports[0].header.marker);
        for p in &reports {
            assert!(rx.push(p).unwrap().is_none());
        }
        let done = tone(SEGMENT_TICKS * 2, true);
        assert!(sender.packetize_tone(tone(1, true), 960, 10).is_err());
        let end = sender.packetize_tone(done, 960, 3).unwrap();
        assert_eq!(end.len(), 3);
        for packet in &end {
            let payload = DtmfEventPayload::decode_exact(packet.payload.clone()).unwrap();
            assert!(payload.end);
            assert_eq!(payload.duration, u16::MAX);
            assert!(!packet.header.marker);
            rx.push(packet).unwrap();
        }
        assert_eq!(rx.pop_event(), Some(done));
        assert!(rx.pop_event().is_none());
    }

    #[test]
    fn dtmf_sequencer_deduplicates_redundant_end_packets() {
        let pt: PayloadType = 126u8.try_into().unwrap();
        let mut pktz = RtpDtmfPacketizer::new(0x1234, pt, 100);
        let pkts = pktz
            .packetize_tone(
                DtmfToneEvent {
                    rtp_timestamp: 8_000,
                    clock_rate: 8_000,
                    event: DtmfDigit::D5.code(),
                    volume_dbm0: 8,
                    duration_ticks: 800,
                    end: true,
                },
                160,
                7,
            )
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
