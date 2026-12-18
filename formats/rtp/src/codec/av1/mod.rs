//! AOMedia RTP Payload Format for AV1 v1.0 (`AV1/90000`):
//! - **§4.4**: 1-byte [`Av1AggregationHeader`] (`Z | Y | W | N`)
//! - **§4.2 & §5**: OBU element packing, `leb128()` length framing, and cross-packet OBU fragmentation
//! - **§7.2**: [`RtpAv1Fmtp`] (`profile`, `level-idx`, `tier`)

pub mod parameters;

use codec_av1::{
    obu::{
        Av1Obu, Av1ObuType, encode_av1_obus, read_av1_leb128, split_av1_obus, uleb128_encoded_len,
    },
    seq::{Av1SequenceHeader, inspect_av1_obus},
};
use tokio_util::bytes::{Bytes, BytesMut};
use utils::random::{random_u16, random_u32};
use wire_codec::{ByteReader, ByteWriter, WireDecode};

use crate::{
    errors::RtpError,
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
        Self::from_count(value as usize).ok_or_else(|| {
            RtpError::Av1SequenceFailed(format!(
                "AV1 explicit OBU count W={value} out of range 1..=3"
            ))
        })
    }
}

impl TryFrom<usize> for Av1ExplicitObuCount {
    type Error = RtpError;

    #[inline]
    fn try_from(value: usize) -> Result<Self, Self::Error> {
        Self::from_count(value).ok_or_else(|| {
            RtpError::Av1SequenceFailed(format!(
                "AV1 explicit OBU count W={value} out of range 1..=3"
            ))
        })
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
            return Err(RtpError::Av1SequenceFailed(
                "AV1 RTP §4.4 invalid aggregation header: Z=1 and N=1 MUST NOT both be set"
                    .to_owned(),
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
    let mut reader = ByteReader::from_bytes(payload);
    let agg = Av1AggregationHeader::try_from(reader.read_u8()?)?;
    let mut elements = Vec::new();

    match agg.explicit_obu_count {
        Some(w) => {
            let count = w.as_usize();
            for idx in 0..count {
                if idx + 1 < count {
                    let elem_len = read_av1_leb128(&mut reader)
                        .map_err(|e| RtpError::Av1SequenceFailed(e.to_string()))?
                        as usize;
                    if reader.remaining() < elem_len {
                        return Err(RtpError::Av1SequenceFailed(format!(
                            "truncated AV1 RTP OBU element #{idx}: declared {elem_len}, remaining {}",
                            reader.remaining()
                        )));
                    }
                    elements.push(reader.read_bytes(elem_len)?);
                } else {
                    elements.push(reader.read_remaining_bytes());
                }
            }
        }
        None => {
            while !reader.is_empty() {
                let elem_len = read_av1_leb128(&mut reader)
                    .map_err(|e| RtpError::Av1SequenceFailed(e.to_string()))?
                    as usize;
                if reader.remaining() < elem_len {
                    return Err(RtpError::Av1SequenceFailed(format!(
                        "truncated AV1 RTP W=0 OBU element: declared {elem_len}, remaining {}",
                        reader.remaining()
                    )));
                }
                elements.push(reader.read_bytes(elem_len)?);
            }
        }
    }

    if elements.is_empty() {
        return Err(RtpError::Av1SequenceFailed(
            "AV1 RTP packet contained zero OBU elements".to_owned(),
        ));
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

        // Strip TemporalDelimiter, TileList, and Padding OBUs per RTP AV1 §5
        let filtered: Vec<Av1Obu> = obus
            .into_iter()
            .filter(|o| {
                !matches!(
                    o.header.obu_type,
                    Av1ObuType::TemporalDelimiter | Av1ObuType::TileList | Av1ObuType::Padding
                )
            })
            .collect();
        if filtered.is_empty() {
            return Ok(());
        }

        let tu_info = inspect_av1_obus(&filtered);
        let mut is_new_cvs = tu_info.is_keyframe && tu_info.sequence_header_obu.is_some();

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

        for obu in filtered {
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
        Ok(())
    }
}

impl RtpTrivialPacketPacketizer for RtpAv1Packetizer {
    fn set_rtp_header(&mut self, header: RtpHeader) {
        self.base_rtp_ts = header.timestamp;
        self.header = header;
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        if self.origin_ns.is_none() {
            self.origin_ns = Some(timestamp);
        }
        self.frame_timestamp_ns = timestamp;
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
            other => {
                return Err(RtpError::Av1PacketizationFailed(format!(
                    "expected av1 video item, got {:?}",
                    other
                )));
            }
        };
        for frame_bytes in frames {
            if frame_bytes.is_empty() {
                continue;
            }
            let obus = split_av1_obus(frame_bytes)
                .map_err(|e| RtpError::Av1PacketizationFailed(e.to_string()))?;
            for obu in obus {
                if obu.header.obu_type == Av1ObuType::SequenceHeader {
                    self.cached_seq_obu = Some(obu.clone());
                }
                if !matches!(
                    obu.header.obu_type,
                    Av1ObuType::TemporalDelimiter | Av1ObuType::TileList | Av1ObuType::Padding
                ) {
                    self.pending_obus.push(obu);
                }
            }
        }
        // If `pending_obus` ONLY contains a SequenceHeader (from `MediaFrame::VideoConfig`), keep it cached for the next keyframe
        if self
            .pending_obus
            .iter()
            .all(|o| o.header.obu_type == Av1ObuType::SequenceHeader)
        {
            self.pending_obus.clear();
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

        let obus_in = std::mem::take(&mut self.pending_obus);
        let info = inspect_av1_obus(&obus_in);
        let mut frame_obus = Vec::with_capacity(obus_in.len() + 1);
        if info.is_keyframe
            && info.sequence_header_obu.is_none()
            && let Some(ref seq_obu) = self.cached_seq_obu
        {
            frame_obus.push(seq_obu.clone());
        }
        frame_obus.extend(obus_in);

        let mut payloads = Vec::new();
        self.payloadize(frame_obus, capacity, &mut payloads)?;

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
struct InProgressAv1Fragment {
    ssrc: u32,
    rtp_timestamp: u32,
    last_seq: u16,
    buf: BytesMut,
}

#[derive(Debug)]
struct InProgressAv1TemporalUnit {
    first_header: RtpHeader,
    obus: Vec<Av1Obu>,
    saw_new_cvs: bool,
}

/// AOMedia RTP Payload Format for AV1 jitter-buffer sequencer & Temporal Unit reassembler.
#[derive(Debug)]
pub struct RtpAv1Sequencer {
    seq: RtpTrivialSequencer,
    current_frag: Option<InProgressAv1Fragment>,
    current_tu: Option<InProgressAv1TemporalUnit>,
    cached_seq: Option<(Av1SequenceHeader, Av1Obu)>,
    budget: crate::packet::sequencer::ReassemblyBudget,
    fragment_gaps: yams_diagnostics::FailureCount,
    ready: Vec<RtpBufferItem>,
}

impl RtpAv1Sequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new(capacity, initial_buffer_packets),
            current_frag: None,
            current_tu: None,
            cached_seq: None,
            budget: Default::default(),
            fragment_gaps: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_realtime(capacity: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new_realtime(capacity),
            current_frag: None,
            current_tu: None,
            cached_seq: None,
            budget: Default::default(),
            fragment_gaps: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_passthru() -> Self {
        Self {
            seq: RtpTrivialSequencer::new_passthru(),
            current_frag: None,
            current_tu: None,
            cached_seq: None,
            budget: Default::default(),
            fragment_gaps: Default::default(),
            ready: Vec::new(),
        }
    }

    fn ingest_complete_obu_bytes(
        &mut self,
        rtp_hdr: &RtpHeader,
        saw_new_cvs: bool,
        raw: Bytes,
    ) -> Result<(), RtpError> {
        if raw.is_empty() {
            return Ok(());
        }
        let obu = Av1Obu::decode_exact(raw)
            .map_err(|e| RtpError::Av1SequenceFailed(format!("invalid AV1 OBU in RTP: {e}")))?;
        if obu.header.obu_type == Av1ObuType::SequenceHeader
            && let Ok(parsed) = Av1SequenceHeader::try_from(&obu)
        {
            self.cached_seq = Some((parsed, obu.clone()));
        }
        let tu = self
            .current_tu
            .get_or_insert_with(|| InProgressAv1TemporalUnit {
                first_header: rtp_hdr.clone(),
                obus: Vec::new(),
                saw_new_cvs: false,
            });
        tu.saw_new_cvs |= saw_new_cvs;
        tu.obus.push(obu);
        Ok(())
    }

    fn flush_current_tu(&mut self) {
        let Some(tu) = self.current_tu.take() else {
            return;
        };
        if tu.obus.is_empty() {
            return;
        }
        let mut info = inspect_av1_obus(&tu.obus);
        if info.sequence_header.is_none()
            && let Some((ref seq, ref seq_obu)) = self.cached_seq
        {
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
    }

    fn process_ordered_packet(&mut self, pkt: RtpTrivialPacket) -> Result<(), RtpError> {
        self.budget.admit(&pkt)?;
        if self.current_tu.as_ref().is_some_and(|unit| {
            unit.first_header.ssrc != pkt.header.ssrc
                || unit.first_header.timestamp != pkt.header.timestamp
        }) {
            self.current_tu = None;
            self.current_frag = None;
        }

        let (agg, elements) = parse_av1_rtp_payload(pkt.payload)?;
        let elem_cnt = elements.len();

        for (idx, elem) in elements.into_iter().enumerate() {
            let is_first = idx == 0;
            let is_last = idx + 1 == elem_cnt;

            if is_first && agg.first_is_continuation {
                if let Some(mut frag) = self.current_frag.take() {
                    let contiguous = pkt.header.sequence_number == frag.last_seq.wrapping_add(1)
                        && pkt.header.timestamp == frag.rtp_timestamp
                        && pkt.header.ssrc == frag.ssrc;
                    if contiguous {
                        frag.buf.extend_from_slice(&elem);
                        frag.last_seq = pkt.header.sequence_number;
                        if is_last && agg.last_continues {
                            self.current_frag = Some(frag);
                        } else {
                            self.ingest_complete_obu_bytes(
                                &pkt.header,
                                agg.new_coded_video_sequence,
                                frag.buf.freeze(),
                            )?;
                        }
                    } else if let Some(count) = self.fragment_gaps.record() {
                        tracing::debug!(
                            operation = "rtp.av1_sequence",
                            code = "rtp.fragment_gap",
                            count,
                            expected_seq = frag.last_seq.wrapping_add(1),
                            got_seq = pkt.header.sequence_number,
                            "dropping incomplete AV1 OBU fragment due to missing RTP sequence"
                        );
                    }
                }
                continue;
            }

            // Starting a non-continuation element invalidates any unfinished stale fragment
            self.current_frag = None;

            if is_last && agg.last_continues {
                let mut buf = BytesMut::with_capacity(elem.len() * 2);
                buf.extend_from_slice(&elem);
                self.current_frag = Some(InProgressAv1Fragment {
                    ssrc: pkt.header.ssrc,
                    rtp_timestamp: pkt.header.timestamp,
                    last_seq: pkt.header.sequence_number,
                    buf,
                });
            } else {
                self.ingest_complete_obu_bytes(&pkt.header, agg.new_coded_video_sequence, elem)?;
            }
        }

        if pkt.header.marker {
            self.current_frag = None;
            self.flush_current_tu();
        }
        Ok(())
    }
}

impl RtpBufferedSequencer for RtpAv1Sequencer {
    fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        let queued = self.seq.enqueue(packet);
        let drained = drain_ordered(self.seq.try_dump(), |pkt| {
            self.process_ordered_packet(pkt).inspect_err(|_| {
                self.current_tu = None;
                self.current_frag = None;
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
        }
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
        let mut kf_payload = vec![0x00u8]; // show_existing_frame=0, frame_type=KEY_FRAME(00)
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
        let fmtp = RtpAv1Fmtp {
            profile: Some(Av1Profile::Main),
            level_idx: Some(Av1Level::LEVEL_4_0),
            tier: Some(Av1Tier::Main),
        };
        let s = fmtp.to_string();
        assert_eq!(s, "level-idx=8;profile=0;tier=0");
        let parsed: RtpAv1Fmtp = s.parse().unwrap();
        assert_eq!(parsed, fmtp);

        let bad = <RtpAv1Fmtp as wire_codec::TextInspect>::inspect_text("profile=99");
        assert!(bad.parsed.is_err());
        let bad_node = bad.tree.find_by_path("profile").unwrap();
        assert_eq!(bad_node.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(bad.tree.diagnostics[0].node_id, bad_node.id);
    }
}
