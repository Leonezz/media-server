//! AOMedia RTP Payload Format for AV1 v1.0 (`AV1/90000`):
//! - **§4.4**: 1-byte [`Av1AggregationHeader`] (`Z | Y | W | N`)
//! - **§4.2 & §5**: OBU element packing, `leb128()` length framing, and cross-packet OBU fragmentation
//! - **§7.2**: [`RtpAv1Fmtp`] (`profile`, `level-idx`, `tier`)

pub mod parameters;

use bytes::{Bytes, BytesMut};
use codec_av1::{
    obu::{
        Av1Obu, Av1ObuStream, Av1ObuType, encode_av1_obus, read_av1_leb128, split_av1_obus,
        uleb128_encoded_len,
    },
    seq::{Av1SequenceHeader, inspect_av1_obus},
};
use utils::random::{random_u16, random_u32};
use wire_codec::{ByteReader, ByteWriter, WireDecode};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{ReassemblyError, RtpError},
    header::{PayloadType, RtpHeader, RtpHeaderBuilder},
    packet::{
        RtpTrivialPacket,
        packetizer::{
            RtpPacketizerItem, RtpPacketizerVideoItem, RtpPayloadizer, RtpTrivialPacketPacketizer,
            rtp_timestamp_from_pts_ns,
        },
        sequencer::{
            RtpBufferItem, RtpBufferVideoItem, RtpBufferedSequencer, RtpTrivialSequencer,
            drain_ordered,
        },
    },
    payload_types::rtp_payload_type::AV1_VIDEO,
};

pub use parameters::RtpAv1Fmtp;

pub const AV1_RTP_CLOCK_RATE: u64 = 90_000;

/// Closed 2-bit non-zero `W` field in [`Av1AggregationHeader`] (`1..=3` explicit OBU elements).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Av1ExplicitObuCount {
    One = 1,
    Two = 2,
    Three = 3,
}

impl Av1ExplicitObuCount {
    #[inline]
    pub const fn from_count(count: usize) -> Option<Self> {
        match count {
            1 => Some(Self::One),
            2 => Some(Self::Two),
            3 => Some(Self::Three),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn as_usize(self) -> usize {
        self as usize
    }
}

impl TryFrom<u8> for Av1ExplicitObuCount {
    type Error = RtpError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::from_count(value as usize)
            .ok_or_else(|| RtpError::payload_field("av1.explicit_count", value, 1, 3))
    }
}

impl TryFrom<usize> for Av1ExplicitObuCount {
    type Error = RtpError;

    #[inline]
    fn try_from(value: usize) -> Result<Self, Self::Error> {
        Self::from_count(value)
            .ok_or_else(|| RtpError::payload_field("av1.explicit_count", value, 1, 3))
    }
}

impl From<Av1ExplicitObuCount> for u8 {
    #[inline]
    fn from(count: Av1ExplicitObuCount) -> Self {
        count.as_u8()
    }
}

impl From<Av1ExplicitObuCount> for usize {
    #[inline]
    fn from(count: Av1ExplicitObuCount) -> Self {
        count.as_usize()
    }
}

/// Normative 1-byte RTP Payload Format for AV1 §4.4 Aggregation Header (`Z | Y | W | N | 000`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Av1AggregationHeader {
    /// `Z`: first OBU element is a continuation fragment from the previous RTP packet.
    pub first_is_continuation: bool,
    /// `Y`: last OBU element continues into the next RTP packet.
    pub last_continues: bool,
    /// `W`: explicit OBU element count (`Some(1..=3)`), or `None` (`W == 0`) when every OBU element
    /// is preceded by a `leb128()` length field.
    pub explicit_obu_count: Option<Av1ExplicitObuCount>,
    /// `N`: first packet of a new coded video sequence (MUST NOT be `true` when `first_is_continuation` is `true`).
    pub new_coded_video_sequence: bool,
}

impl Av1AggregationHeader {
    pub fn from_byte(b: u8) -> Result<Self, RtpError> {
        let first_is_continuation = (b & 0x80) != 0;
        let last_continues = (b & 0x40) != 0;
        let w = ((b >> 4) & 0x03) as usize;
        let new_coded_video_sequence = (b & 0x08) != 0;
        if first_is_continuation && new_coded_video_sequence {
            return Err(RtpError::payload_field(
                "av1.continuation_new_sequence",
                3usize,
                0,
                2,
            ));
        }
        Ok(Self {
            first_is_continuation,
            last_continues,
            explicit_obu_count: Av1ExplicitObuCount::from_count(w),
            new_coded_video_sequence,
        })
    }

    #[inline]
    pub const fn to_byte(self) -> u8 {
        let w = match self.explicit_obu_count {
            Some(c) => c.as_u8(),
            None => 0,
        };
        ((self.first_is_continuation as u8) << 7)
            | ((self.last_continues as u8) << 6)
            | (w << 4)
            | ((self.new_coded_video_sequence as u8) << 3)
    }
}

impl TryFrom<u8> for Av1AggregationHeader {
    type Error = RtpError;

    #[inline]
    fn try_from(byte: u8) -> Result<Self, Self::Error> {
        Self::from_byte(byte)
    }
}

impl From<Av1AggregationHeader> for u8 {
    #[inline]
    fn from(header: Av1AggregationHeader) -> Self {
        header.to_byte()
    }
}

/// Extract `(Av1AggregationHeader, Vec<Bytes>)` OBU element slices from an AV1 RTP payload.
pub fn parse_av1_rtp_payload(
    payload: Bytes,
) -> Result<(Av1AggregationHeader, Vec<Bytes>), RtpError> {
    if payload.is_empty() {
        return Err(RtpError::EmptyPayload);
    }
    let total = payload.len();
    let mut reader = ByteReader::from_bytes(payload);
    let agg = Av1AggregationHeader::try_from(reader.read_u8()?)?;
    let count = agg.explicit_obu_count.map(Av1ExplicitObuCount::as_usize);
    let mut elements = Vec::new();
    while count.map_or_else(|| !reader.is_empty(), |n| elements.len() < n) {
        let index = elements.len();
        let offset = total - reader.remaining();
        Av1ObuStream::check_count(index + 1).ctx(RtpError::Av1SequenceFailed, |error| {
            frame!("rtp.av1_elements", index, offset).with_reason(error.diagnostic())
        })?;
        // With explicit W the final element consumes the rest of the packet.
        let bytes = if count == Some(index + 1) {
            reader.remaining()
        } else {
            read_av1_leb128(&mut reader).ctx(RtpError::Av1SequenceFailed, |error| {
                frame!("rtp.av1_length", index, offset).with_reason(error.diagnostic())
            })? as usize
        };
        if bytes == 0 {
            return Err(RtpError::payload_field(
                "av1.element_bytes",
                bytes,
                1,
                total,
            ));
        }
        let element = reader
            .read_bytes(bytes)
            .ctx(RtpError::Av1SequenceFailed, |error| {
                frame!("rtp.av1_element", index, offset, bytes).with_reason(error.diagnostic())
            })?;
        elements.push(element);
    }
    if elements.is_empty() {
        return Err(RtpError::EmptyPayload);
    }
    Ok((agg, elements))
}

fn encode_av1_rtp_elements(
    first_is_continuation: bool,
    last_continues: bool,
    new_coded_video_sequence: bool,
    elements: &[Bytes],
) -> Bytes {
    let count = elements.len();
    let explicit_obu_count = Av1ExplicitObuCount::from_count(count);
    let agg = Av1AggregationHeader {
        first_is_continuation,
        last_continues,
        explicit_obu_count,
        new_coded_video_sequence: new_coded_video_sequence && !first_is_continuation,
    };

    let body_cap: usize = 1 + elements.iter().map(|e| 5 + e.len()).sum::<usize>();
    let mut buf = BytesMut::with_capacity(body_cap);
    {
        let mut w = ByteWriter::new(&mut buf);
        w.write_u8(agg.to_byte());
        if explicit_obu_count.is_some() {
            for (idx, elem) in elements.iter().enumerate() {
                if idx + 1 < count {
                    w.write_uleb128(elem.len() as u64);
                }
                w.write_slice(elem);
            }
        } else {
            for elem in elements {
                w.write_uleb128(elem.len() as u64);
                w.write_slice(elem);
            }
        }
    }
    buf.freeze()
}

/// Reassembled AV1 Temporal Unit output by [`RtpAv1Sequencer`].
#[derive(Debug, Clone)]
pub struct RtpAv1BufferItem {
    pub rtp_header: RtpHeader,
    /// Canonical low-overhead OBU bitstream (`obu_has_size_field = 1` for every OBU).
    pub frame: Bytes,
    pub obus: Vec<Av1Obu>,
    pub sequence_header: Option<Av1SequenceHeader>,
    pub sequence_header_obu: Option<Av1Obu>,
    pub is_keyframe: bool,
}

/// AOMedia RTP Payload Format for AV1 packetizer.
#[derive(Debug, Clone)]
pub struct RtpAv1Packetizer {
    header: RtpHeader,
    mtu: usize,
    cached_seq_obu: Option<Av1Obu>,
    pending_obus: Vec<Av1Obu>,
    origin_ns: Option<u64>,
    base_rtp_ts: u32,
    frame_timestamp_ns: u64,
}

impl RtpAv1Packetizer {
    pub fn new(mtu: usize, ssrc: u32, payload_type: PayloadType) -> Self {
        let header = RtpHeaderBuilder::new(payload_type)
            .sequence_number(random_u16())
            .timestamp(random_u32())
            .ssrc(ssrc)
            .build();
        let base_rtp_ts = header.timestamp;
        Self {
            header,
            mtu,
            cached_seq_obu: None,
            pending_obus: Vec::new(),
            origin_ns: None,
            base_rtp_ts,
            frame_timestamp_ns: 0,
        }
    }

    pub fn with_mtu_and_ssrc(mtu: usize, ssrc: u32) -> Self {
        Self::new(
            mtu,
            ssrc,
            AV1_VIDEO.try_into().expect("static RTP payload type"),
        )
    }

    fn packed_elements_wire_len(elements: &[Bytes]) -> usize {
        let n = elements.len();
        if n == 0 {
            return 1;
        }
        if n <= 3 {
            1 + elements[..n - 1]
                .iter()
                .map(|e| uleb128_encoded_len(e.len() as u64) + e.len())
                .sum::<usize>()
                + elements[n - 1].len()
        } else {
            1 + elements
                .iter()
                .map(|e| uleb128_encoded_len(e.len() as u64) + e.len())
                .sum::<usize>()
        }
    }
}

impl RtpPayloadizer for RtpAv1Packetizer {
    type Frame = Vec<Av1Obu>;
    type Error = RtpError;

    fn payloadize(
        &mut self,
        obus: Self::Frame,
        max_payload_len: usize,
        out: &mut Vec<(bool, Bytes)>,
    ) -> Result<(), Self::Error> {
        if max_payload_len <= 8 {
            return Err(RtpError::MTUTooSmall(max_payload_len));
        }

        let info = inspect_av1_obus(&obus).ctx(RtpError::Av1PacketizationFailed, |error| {
            frame!("rtp.av1_payloads", obus = obus.len()).with_reason(error.diagnostic())
        })?;
        Self::pack_obus(
            obus,
            max_payload_len,
            out,
            info.is_keyframe && info.sequence_header_obu.is_some(),
        );
        Ok(())
    }
}

fn transmitted_obu(obu: &Av1Obu) -> bool {
    !matches!(
        obu.header.obu_type,
        Av1ObuType::TemporalDelimiter | Av1ObuType::TileList | Av1ObuType::Padding
    )
}

impl RtpAv1Packetizer {
    fn pack_obus(
        obus: Vec<Av1Obu>,
        max_payload_len: usize,
        out: &mut Vec<(bool, Bytes)>,
        mut is_new_cvs: bool,
    ) {
        let start_idx = out.len();
        let mut batch: Vec<Bytes> = Vec::new();
        let mut batch_z = false;

        let flush_batch = |b: &mut Vec<Bytes>,
                           z: &mut bool,
                           y: bool,
                           n_flag: &mut bool,
                           dst: &mut Vec<(bool, Bytes)>| {
            if b.is_empty() {
                return;
            }
            let use_n = *n_flag && !*z;
            let pkt = encode_av1_rtp_elements(*z, y, use_n, b);
            if use_n {
                *n_flag = false;
            }
            b.clear();
            *z = false;
            dst.push((false, pkt));
        };

        for obu in obus.into_iter().filter(transmitted_obu) {
            let elem = obu.to_bytes_without_size();
            if batch.is_empty() && elem.len() < max_payload_len {
                batch.push(elem);
                continue;
            }
            if !batch.is_empty() {
                let mut candidate = batch.clone();
                candidate.push(elem.clone());
                if Self::packed_elements_wire_len(&candidate) <= max_payload_len {
                    batch = candidate;
                    continue;
                }
                flush_batch(&mut batch, &mut batch_z, false, &mut is_new_cvs, out);
            }

            if elem.len() < max_payload_len {
                batch.push(elem);
            } else {
                // Fragment oversized OBU element across multiple `W=1` packets (`Z`/`Y` flags)
                let max_slice = max_payload_len - 1;
                let mut offset = 0usize;
                while offset < elem.len() {
                    let end = (offset + max_slice).min(elem.len());
                    let is_first = offset == 0;
                    let is_last = end == elem.len();
                    let slice = elem.slice(offset..end);
                    if !is_last {
                        let z = !is_first;
                        let use_n = is_new_cvs && !z;
                        if use_n {
                            is_new_cvs = false;
                        }
                        out.push((false, encode_av1_rtp_elements(z, true, use_n, &[slice])));
                    } else {
                        // Trailing fragment starts a new open batch (`Z = true`) so a small subsequent OBU could pack if desired,
                        // or flush cleanly at the end of the loop.
                        batch.push(slice);
                        batch_z = true;
                    }
                    offset = end;
                }
            }
        }

        flush_batch(&mut batch, &mut batch_z, false, &mut is_new_cvs, out);
        if out.len() > start_idx
            && let Some(last) = out.last_mut()
        {
            last.0 = true;
        }
    }
}

impl RtpTrivialPacketPacketizer for RtpAv1Packetizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        self.base_rtp_ts = header.timestamp;
        self.header = header;
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        if self.frame_timestamp_ns != timestamp {
            self.discard_unbuilt();
        }
        self.frame_timestamp_ns = timestamp;
    }

    fn discard_unbuilt(&mut self) {
        self.pending_obus.clear();
    }

    fn get_rtp_clockrate(&self) -> u64 {
        AV1_RTP_CLOCK_RATE
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError> {
        let frames = match item {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Av1(av1_item)) => av1_item.frames,
            _ => return Err(RtpError::WrongPacketizer { expected: "av1" }),
        };
        let mut batch = Vec::new();
        for (frame_index, frame) in frames.into_iter().enumerate() {
            let bytes = frame.len();
            if bytes == 0 {
                return Err(RtpError::EmptyPayload);
            }
            let obus = split_av1_obus(frame).ctx(RtpError::Av1PacketizationFailed, |error| {
                frame!("rtp.av1_packetize", frame_index, bytes).with_reason(error.diagnostic())
            })?;
            Av1ObuStream::check_count(self.pending_obus.len() + batch.len() + obus.len()).ctx(
                RtpError::Av1PacketizationFailed,
                |error| {
                    frame!("rtp.av1_packetize", frame_index, bytes).with_reason(error.diagnostic())
                },
            )?;
            batch.extend(obus.into_iter().filter(transmitted_obu));
        }
        if self.pending_obus.is_empty()
            && batch
                .iter()
                .all(|o| o.header.obu_type == Av1ObuType::SequenceHeader)
        {
            // Configuration-only input takes effect independently of media.
            if let Some(sequence) = batch.pop() {
                self.cached_seq_obu = Some(sequence);
            }
        } else {
            self.pending_obus.extend(batch);
        }
        Ok(())
    }

    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        if self.pending_obus.is_empty() {
            return Ok(Vec::new());
        }
        let capacity = (self.mtu & !3).saturating_sub(self.header.encoded_len());
        if capacity <= 12 {
            return Err(RtpError::MTUTooSmall(self.mtu));
        }

        let info = inspect_av1_obus(&self.pending_obus).ctx(
            RtpError::Av1PacketizationFailed,
            |error| {
                frame!("rtp.av1_build", obus = self.pending_obus.len())
                    .with_reason(error.diagnostic())
            },
        )?;
        let obus_in = std::mem::take(&mut self.pending_obus);
        let mut frame_obus = Vec::with_capacity(obus_in.len() + 1);
        if info.is_keyframe
            && info.sequence_header_obu.is_none()
            && let Some(ref seq_obu) = self.cached_seq_obu
        {
            frame_obus.push(seq_obu.clone());
        }
        frame_obus.extend(obus_in);

        let mut payloads = Vec::new();
        let is_new_cvs = info.is_keyframe
            && (info.sequence_header_obu.is_some() || self.cached_seq_obu.is_some());
        Self::pack_obus(frame_obus, capacity, &mut payloads, is_new_cvs);
        if let Some(sequence) = info.sequence_header_obu {
            self.cached_seq_obu = Some(sequence);
        }
        self.origin_ns.get_or_insert(self.frame_timestamp_ns);

        let base_wc = self.origin_ns.unwrap_or(self.frame_timestamp_ns);
        let rtp_ts = rtp_timestamp_from_pts_ns(
            self.frame_timestamp_ns,
            base_wc,
            u64::from(self.base_rtp_ts),
            AV1_RTP_CLOCK_RATE,
        );

        let mut packets = Vec::with_capacity(payloads.len());
        for (marker, payload) in payloads {
            let mut pkt_hdr = self.header.clone();
            pkt_hdr.timestamp = rtp_ts;
            pkt_hdr.marker = marker;
            self.header.sequence_number = self.header.sequence_number.wrapping_add(1);
            packets.push(RtpTrivialPacket::new(pkt_hdr, payload));
        }
        Ok(packets)
    }
}

#[derive(Debug)]
struct InProgressAv1TemporalUnit {
    first_header: RtpHeader,
    obus: Vec<Av1Obu>,
    fragment: Option<BytesMut>,
    saw_new_cvs: bool,
}

/// AOMedia RTP Payload Format for AV1 jitter-buffer sequencer & Temporal Unit reassembler.
#[derive(Debug)]
pub struct RtpAv1Sequencer {
    seq: RtpTrivialSequencer,
    current_tu: Option<InProgressAv1TemporalUnit>,
    cached_seq: Option<(Av1SequenceHeader, Av1Obu)>,
    budget: crate::packet::sequencer::ReassemblyBudget,
    ready: Vec<RtpBufferItem>,
}

impl RtpAv1Sequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new(capacity, initial_buffer_packets),
            current_tu: None,
            cached_seq: None,
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_realtime(capacity: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new_realtime(capacity),
            current_tu: None,
            cached_seq: None,
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_passthru() -> Self {
        Self {
            seq: RtpTrivialSequencer::new_passthru(),
            current_tu: None,
            cached_seq: None,
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    fn flush_current_tu(&mut self) -> Result<(), RtpError> {
        let Some(tu) = self.current_tu.take() else {
            return Ok(());
        };
        let mut info = inspect_av1_obus(&tu.obus).ctx(RtpError::Av1SequenceFailed, |error| {
            frame!(
                "rtp.av1_temporal_unit",
                sequence = tu.first_header.sequence_number,
                obus = tu.obus.len()
            )
            .with_reason(error.diagnostic())
        })?;
        if let (Some(seq), Some(obu)) = (&info.sequence_header, &info.sequence_header_obu) {
            self.cached_seq = Some((seq.clone(), obu.clone()));
        } else if let Some((ref seq, ref seq_obu)) = self.cached_seq {
            info.sequence_header = Some(seq.clone());
            info.sequence_header_obu = Some(seq_obu.clone());
        }
        let is_keyframe = info.is_keyframe || tu.saw_new_cvs;
        let frame = encode_av1_obus(&tu.obus);
        self.ready
            .push(RtpBufferItem::Video(RtpBufferVideoItem::Av1(
                RtpAv1BufferItem {
                    rtp_header: tu.first_header,
                    frame,
                    obus: tu.obus,
                    sequence_header: info.sequence_header,
                    sequence_header_obu: info.sequence_header_obu,
                    is_keyframe,
                },
            )));
        Ok(())
    }

    fn process_ordered_packet(&mut self, pkt: RtpTrivialPacket) -> Result<(), RtpError> {
        self.budget.admit(&pkt)?;
        let sequence = pkt.header.sequence_number;
        if self.current_tu.as_ref().is_some_and(|unit| {
            unit.first_header.ssrc != pkt.header.ssrc
                || unit.first_header.timestamp != pkt.header.timestamp
        }) {
            self.current_tu = None;
        }
        let bytes = pkt.payload.len();
        let (agg, elements) = parse_av1_rtp_payload(pkt.payload)
            .ctx(RtpError::Av1SequenceFailed, |error| {
                frame!("rtp.av1_payload", sequence, bytes).with_reason(error.diagnostic())
            })?;
        if let Some(current) = &mut self.current_tu {
            current.first_header.origins.append(&pkt.header.origins);
        }
        let tu = self
            .current_tu
            .get_or_insert_with(|| InProgressAv1TemporalUnit {
                first_header: pkt.header.clone(),
                obus: Vec::new(),
                fragment: None,
                saw_new_cvs: false,
            });
        // ReassemblyBudget owns continuity for this SSRC and timestamp.
        if agg.first_is_continuation != tu.fragment.is_some() {
            return Err(ReassemblyError::FragmentMismatch {
                codec: "av1",
                sequence,
            }
            .into());
        }
        tu.saw_new_cvs |= agg.new_coded_video_sequence;
        let count = elements.len();
        Av1ObuStream::check_count(tu.obus.len() + count).ctx(
            RtpError::Av1SequenceFailed,
            |error| {
                frame!("rtp.av1_temporal_unit", sequence, elements = count)
                    .with_reason(error.diagnostic())
            },
        )?;
        for (index, element) in elements.into_iter().enumerate() {
            let continues = index + 1 == count && agg.last_continues;
            let raw = if let Some(mut fragment) = tu.fragment.take() {
                fragment.extend_from_slice(&element);
                if continues {
                    tu.fragment = Some(fragment);
                    continue;
                }
                fragment.freeze()
            } else if continues {
                tu.fragment = Some(BytesMut::from(element.as_ref()));
                continue;
            } else {
                element
            };
            let bytes = raw.len();
            let obu = Av1Obu::decode_exact(raw).ctx(RtpError::Av1SequenceFailed, |error| {
                frame!("rtp.av1_obu", sequence, index, bytes).with_reason(error.diagnostic())
            })?;
            tu.obus.push(obu);
        }
        if pkt.header.marker {
            if tu.fragment.is_some() {
                return Err(ReassemblyError::UnfinishedFragment {
                    codec: "av1",
                    sequence,
                }
                .into());
            }
            self.flush_current_tu()?;
        }
        Ok(())
    }
}

impl RtpBufferedSequencer for RtpAv1Sequencer {
    fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        self.budget.account_non_media(ssrc, sequence);
    }

    fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        let queued = self.seq.enqueue(packet);
        let drained = drain_ordered(self.seq.try_dump(), |pkt| {
            let sequence = pkt.header.sequence_number;
            self.process_ordered_packet(pkt).inspect_err(|_| {
                self.budget.reject(sequence);
                self.current_tu = None;
            })
        });
        queued.and(drained)
    }

    fn try_dump(&mut self) -> Vec<RtpBufferItem> {
        std::mem::take(&mut self.ready)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use codec_av1::seq::{Av1ColorConfig, Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier};

    use super::*;
    use crate::packet::packetizer::RtpTrivialPacketizerAv1Item;

    fn sample_av1_seq() -> Av1SequenceHeader {
        Av1SequenceHeader {
            seq_profile: Av1Profile::Main,
            still_picture: false,
            reduced_still_picture_header: false,
            seq_level_idx_0: Av1Level::LEVEL_4_0,
            seq_tier_0: Av1Tier::Main,
            initial_display_delay_minus_1_0: None,
            max_frame_width: NonZeroU32::new(1920).unwrap(),
            max_frame_height: NonZeroU32::new(1080).unwrap(),
            color_config: Av1ColorConfig::default(),
            film_grain_params_present: false,
            tools: Default::default(),
        }
    }

    #[test]
    fn failed_build_keeps_the_batch_retryable_until_a_new_timestamp() {
        let mut p = RtpAv1Packetizer::with_mtu_and_ssrc(16, 42);
        let header = p.rtp_header().clone();
        let frame = || {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Av1(RtpTrivialPacketizerAv1Item {
                frames: vec![Bytes::from_static(&[0x32, 1, 0])],
            }))
        };
        p.set_frame_timestamp_ns(0);
        p.packetize(frame()).unwrap();
        for _ in 0..2 {
            assert!(matches!(p.build(), Err(RtpError::MTUTooSmall(16))));
            assert_eq!(p.rtp_header().sequence_number, header.sequence_number);
        }
        p.set_frame_timestamp_ns(1_000_000_000);
        p.mtu = 1200;
        p.packetize(frame()).unwrap();
        let output = p.build().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].header.sequence_number, header.sequence_number);
        assert_eq!(output[0].header.timestamp, header.timestamp);
        assert_eq!(
            parse_av1_rtp_payload(output[0].payload.clone())
                .unwrap()
                .1
                .len(),
            1
        );
    }

    fn packet(sequence: u16, timestamp: u32, marker: bool, payload: Bytes) -> RtpTrivialPacket {
        let header = RtpHeaderBuilder::new(Default::default())
            .sequence_number(sequence)
            .timestamp(timestamp)
            .marker(marker)
            .build();
        RtpTrivialPacket::new(header, payload)
    }

    #[test]
    fn length_framing_keeps_the_wire_cause_and_fails_closed_until_the_marker() {
        use yams_diagnostics::{DiagnosticReport, find_source};
        for (bad, stage) in [
            (&[0x00, 2, 0x30, 0, 0x80][..], "rtp.av1_length"),
            (&[0x00, 2, 0x30, 0, 2, 0x30][..], "rtp.av1_element"),
        ] {
            let mut seq = RtpAv1Sequencer::new_passthru();
            let error = seq
                .enqueue(packet(1, 10, false, Bytes::from_static(bad)))
                .unwrap_err();
            assert!(find_source::<wire_codec::WireCodecError>(&error).is_some());
            let report = DiagnosticReport::capture(&error).to_string();
            for field in [stage, "index=1", "offset=4", "sequence=1"] {
                assert!(report.contains(field), "{report}");
            }
            let good = Bytes::from_static(&[0x10, 0x30, 0]);
            let suffix = seq.enqueue(packet(2, 10, true, good.clone())).unwrap_err();
            assert_eq!(suffix.diagnostic().unwrap().code(), "rtp.rejected_prefix");
            assert!(seq.try_dump().is_empty());
            seq.enqueue(packet(3, 10, true, good)).unwrap();
            assert_eq!(seq.try_dump().len(), 1);
        }
        for bad in [&[0x10][..], &[0x20, 1, 0x30][..], &[0, 0][..]] {
            assert!(parse_av1_rtp_payload(Bytes::from_static(bad)).is_err());
        }
    }

    #[test]
    fn fragmented_unit_keeps_the_first_header_and_new_sequence_flag() {
        let mut seq = RtpAv1Sequencer::new_passthru();
        seq.enqueue(packet(
            u16::MAX,
            11,
            false,
            Bytes::from_static(&[0x58, 0x30, 0x20]),
        ))
        .unwrap();
        seq.enqueue(packet(0, 11, true, Bytes::from_static(&[0x90, 0x11])))
            .unwrap();
        let ready = seq.try_dump();
        let RtpBufferItem::Video(RtpBufferVideoItem::Av1(item)) = &ready[0] else {
            panic!("missing AV1 frame")
        };
        assert!(item.is_keyframe);
        assert_eq!(item.rtp_header.sequence_number, u16::MAX);
        assert_eq!(item.obus[0].payload.as_ref(), &[0x20, 0x11]);
        let error = seq
            .enqueue(packet(1, 12, true, Bytes::from_static(&[0x90, 0x11])))
            .unwrap_err();
        assert_eq!(error.diagnostic().unwrap().code(), "rtp.fragment_mismatch");
    }

    #[test]
    fn corrupt_in_band_sequence_never_replaces_the_last_complete_configuration() {
        let mut seq = RtpAv1Sequencer::new_passthru();
        let first = sample_av1_seq();
        let raw = Av1Obu::try_from(&first).unwrap().to_bytes_without_size();
        seq.enqueue(packet(
            1,
            1,
            true,
            encode_av1_rtp_elements(false, false, true, &[raw]),
        ))
        .unwrap();
        seq.try_dump();
        let mut candidate = first.clone();
        candidate.max_frame_width = NonZeroU32::new(640).unwrap();
        let raw = Av1Obu::try_from(&candidate)
            .unwrap()
            .to_bytes_without_size();
        let damaged = Bytes::from_static(&[0x08, 0xe0]);
        let error = seq
            .enqueue(packet(
                2,
                2,
                true,
                encode_av1_rtp_elements(false, false, true, &[raw, damaged]),
            ))
            .unwrap_err();
        assert_eq!(error.diagnostic().unwrap().code(), "av1.profile");
        assert!(seq.try_dump().is_empty());
        seq.enqueue(packet(3, 3, true, Bytes::from_static(&[0x10, 0x30, 0])))
            .unwrap();
        let ready = seq.try_dump();
        let RtpBufferItem::Video(RtpBufferVideoItem::Av1(item)) = &ready[0] else {
            panic!("missing AV1 frame")
        };
        assert_eq!(item.sequence_header.as_ref(), Some(&first));
    }

    #[test]
    fn test_av1_aggregation_header_rejects_z_and_n_both_set() {
        assert!(Av1AggregationHeader::try_from(0x88).is_err());
        let valid = Av1AggregationHeader::try_from(0x28).unwrap();
        assert_eq!(u8::from(valid), 0x28);
        assert_eq!(
            usize::from(Av1ExplicitObuCount::try_from(2u8).unwrap()),
            2usize
        );
    }

    #[test]
    fn test_av1_packetizer_multi_obu_and_fragmentation_and_sequencer_roundtrip() {
        let seq = sample_av1_seq();
        let seq_obu = Av1Obu::try_from(&seq).unwrap();

        let mut packetizer = RtpAv1Packetizer::with_mtu_and_ssrc(350, 0xABCD_5678);
        packetizer.set_frame_timestamp_ns(500);

        // 1. Feed config OBU first (like MediaFrame::VideoConfig)
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Av1(
                RtpTrivialPacketizerAv1Item {
                    frames: vec![encode_av1_obus(std::slice::from_ref(&seq_obu))],
                },
            )))
            .unwrap();
        assert!(packetizer.build().unwrap().is_empty());

        // 2. Feed TemporalDelimiter + Metadata + 950-byte KEY_FRAME OBU_FRAME
        let td_obu = Av1Obu::new(Av1ObuType::TemporalDelimiter, Bytes::new());
        let meta_obu = Av1Obu::new(
            Av1ObuType::Metadata,
            Bytes::from_static(&[0x01, 0x02, 0x03]),
        );
        let mut kf_payload = vec![0x10u8]; // show_existing_frame=0, frame_type=KEY_FRAME, show_frame=1
        kf_payload.extend((0..950).map(|i| (i % 239) as u8));
        let kf_obu = Av1Obu::new(Av1ObuType::Frame, Bytes::from(kf_payload));

        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Av1(
                RtpTrivialPacketizerAv1Item {
                    frames: vec![encode_av1_obus(&[td_obu, meta_obu.clone(), kf_obu.clone()])],
                },
            )))
            .unwrap();
        let packets = packetizer.build().unwrap();
        assert!(packets.len() >= 4);

        // First packet must set N=1 (new coded video sequence) and Z=0
        let (first_agg, first_elems) = parse_av1_rtp_payload(packets[0].payload.clone()).unwrap();
        assert!(first_agg.new_coded_video_sequence);
        assert!(!first_agg.first_is_continuation);
        assert_eq!(first_elems.len(), 2); // SequenceHeader + Metadata aggregated into packet 0!
        assert!(packets.last().unwrap().header.marker);

        // A marker-less prefix from the preceding timestamp must not be
        // emitted when the next complete frame arrives.
        let mut prefix = packets[0].clone();
        prefix.header.timestamp = prefix.header.timestamp.wrapping_sub(1);
        prefix.header.sequence_number = prefix.header.sequence_number.wrapping_sub(1);
        prefix.header.marker = false;
        let mut sequencer = RtpAv1Sequencer::new_realtime(64);
        sequencer.enqueue(prefix).unwrap();
        for pkt in packets {
            sequencer.enqueue(pkt).unwrap();
        }
        let dumped = sequencer.try_dump();
        assert_eq!(dumped.len(), 1);
        let RtpBufferItem::Video(RtpBufferVideoItem::Av1(item)) = &dumped[0] else {
            panic!("expected AV1 buffer item");
        };
        assert!(item.is_keyframe);
        assert_eq!(item.sequence_header.as_ref(), Some(&seq));
        assert_eq!(item.obus.len(), 3); // SequenceHeader + Metadata + Frame (TemporalDelimiter stripped)
        assert_eq!(item.obus[1].payload, meta_obu.payload);
        assert_eq!(item.obus[2].payload, kf_obu.payload);
    }

    #[test]
    fn test_av1_fmtp_roundtrip() {
        use wire_codec::{InspectLabel, TextInspect};

        let fmtp = RtpAv1Fmtp {
            profile: Some(Av1Profile::Main),
            level_idx: Some(Av1Level::LEVEL_4_0),
            tier: Some(Av1Tier::Main),
        };
        let s = fmtp.to_string();
        assert_eq!(s, "level-idx=8;profile=0;tier=0");
        let parsed: RtpAv1Fmtp = s.parse().unwrap();
        assert_eq!(parsed, fmtp);

        let report = RtpAv1Fmtp::inspect_text(&s);
        assert_eq!(report.parsed.unwrap(), parsed);
        for (path, span, expected) in [
            ("level_idx", 10..11, Av1Level::LEVEL_4_0.value_info()),
            ("profile", 20..21, Av1Profile::Main.value_info()),
            ("tier", 27..28, Av1Tier::Main.value_info()),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), span);
            assert_eq!(node.value_info().unwrap(), expected.unwrap());
        }

        let bad = RtpAv1Fmtp::inspect_text("profile=99");
        assert!(bad.parsed.is_err());
        let bad_node = bad.tree.find_by_path("profile").unwrap();
        assert_eq!(bad_node.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(bad.tree.diagnostics[0].node_id, bad_node.id);
    }
}
