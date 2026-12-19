//! RFC 7798 RTP Payload Format for High Efficiency Video Coding (`H265/90000`):
//! - **§4.4.1**: Single NAL Unit Packet (`Type` `0..=47`)
//! - **§4.4.2**: Aggregation Packet (`AP`, `Type == 48`, `[2B PayloadHdr][u16_be size + nalu]...`)
//! - **§4.4.3**: Fragmentation Unit (`FU`, `Type == 49`, `[2B PayloadHdr][1B FUHdr: S|E|FuType][slice]`)

pub mod parameters;

use codec_hevc::nalu::{
    HevcLayerId, HevcNalUnit, HevcNaluHeader, HevcNaluType, HevcTemporalIdPlus1,
};
use tokio_util::bytes::{Bytes, BytesMut};
use utils::random::{random_u16, random_u32};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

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
    payload_types::rtp_payload_type::HEVC_VIDEO,
};

pub use parameters::RtpHevcFmtp;

pub const HEVC_RTP_CLOCK_RATE: u64 = 90_000;
pub const HEVC_RTP_AP_TYPE: u8 = 48;
pub const HEVC_RTP_FU_TYPE: u8 = 49;
pub const HEVC_RTP_PACI_TYPE: u8 = 50;

const FU_OVERHEAD_LEN: usize = 3; // 2-byte PayloadHdr + 1-byte FU Header

/// Normative 1-byte RFC 7798 §4.4.3 Fragmentation Unit header (`S | E | FuType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HevcFuHeader {
    pub start: bool,
    pub end: bool,
    pub fu_type: HevcNaluType,
}

impl HevcFuHeader {
    pub fn from_byte(b: u8) -> Result<Self, RtpError> {
        let start = (b & 0x80) != 0;
        let end = (b & 0x40) != 0;
        if start && end {
            return Err(RtpError::HevcSequenceFailed(
                "RFC 7798 §4.4.3 FU header MUST NOT set both S and E bits".to_owned(),
            ));
        }
        let raw_type = b & 0x3F;
        if raw_type >= HEVC_RTP_AP_TYPE {
            return Err(RtpError::HevcSequenceFailed(format!(
                "invalid RFC 7798 FU inner NALU type {raw_type} (must be 0..=47)"
            )));
        }
        Ok(Self {
            start,
            end,
            fu_type: HevcNaluType::from_6bits(raw_type),
        })
    }

    #[inline]
    pub const fn to_byte(self) -> u8 {
        ((self.start as u8) << 7) | ((self.end as u8) << 6) | (self.fu_type.as_u8() & 0x3F)
    }
}

impl TryFrom<u8> for HevcFuHeader {
    type Error = RtpError;

    #[inline]
    fn try_from(byte: u8) -> Result<Self, Self::Error> {
        Self::from_byte(byte)
    }
}

impl From<HevcFuHeader> for u8 {
    #[inline]
    fn from(header: HevcFuHeader) -> Self {
        header.to_byte()
    }
}

/// Decoded RFC 7798 §4.4 HEVC RTP payload packet structure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HevcRtpPacket {
    /// §4.4.1 Single NAL Unit packet (`Type` `0..=47`).
    SingleNalu(HevcNalUnit),
    /// §4.4.2 Aggregation Packet (`Type == 48`, without DONL).
    Aggregation(Vec<HevcNalUnit>),
    /// §4.4.3 Fragmentation Unit (`Type == 49`, without DONL).
    Fragmentation {
        layer_id: HevcLayerId,
        temporal_id_plus1: HevcTemporalIdPlus1,
        fu_header: HevcFuHeader,
        fragment: Bytes,
    },
    /// §4.4.4 Payload Content Information (`Type == 50`).
    Paci(Bytes),
}

impl HevcRtpPacket {
    pub fn decode_payload(payload: Bytes) -> Result<Self, RtpError> {
        if payload.len() < HevcNaluHeader::LEN {
            return Err(RtpError::HevcSequenceFailed(
                "truncated HEVC RTP payload (< 2 bytes)".to_owned(),
            ));
        }
        let mut reader = ByteReader::from_bytes(payload);
        let payload_hdr = HevcNaluHeader::decode(&mut reader)
            .map_err(|e| RtpError::HevcSequenceFailed(format!("invalid HEVC PayloadHdr: {e}")))?;
        match payload_hdr.nal_unit_type.as_u8() {
            0..=47 => Ok(Self::SingleNalu(HevcNalUnit::new(
                payload_hdr,
                reader.read_remaining_bytes(),
            ))),
            HEVC_RTP_AP_TYPE => {
                let mut units = Vec::new();
                while !reader.is_empty() {
                    if reader.remaining() < 2 {
                        return Err(RtpError::HevcSequenceFailed(
                            "truncated HEVC AP NALU size field".to_owned(),
                        ));
                    }
                    let unit_len = reader.read_u16_be()? as usize;
                    if unit_len < HevcNaluHeader::LEN || reader.remaining() < unit_len {
                        return Err(RtpError::HevcSequenceFailed(format!(
                            "invalid HEVC AP unit length {unit_len} (remaining {})",
                            reader.remaining()
                        )));
                    }
                    let unit_bytes = reader.read_bytes(unit_len)?;
                    let nalu = HevcNalUnit::decode_exact(unit_bytes).map_err(|e| {
                        RtpError::HevcSequenceFailed(format!("invalid NALU inside HEVC AP: {e}"))
                    })?;
                    units.push(nalu);
                }
                if units.is_empty() {
                    return Err(RtpError::HevcSequenceFailed(
                        "empty RFC 7798 AP packet".to_owned(),
                    ));
                }
                Ok(Self::Aggregation(units))
            }
            HEVC_RTP_FU_TYPE => {
                if reader.is_empty() {
                    return Err(RtpError::HevcSequenceFailed(
                        "truncated RFC 7798 FU packet missing FU header".to_owned(),
                    ));
                }
                let fu_header = HevcFuHeader::try_from(reader.read_u8()?)?;
                let fragment = reader.read_remaining_bytes();
                if fragment.is_empty() {
                    return Err(RtpError::HevcSequenceFailed(
                        "empty RFC 7798 FU fragment payload".to_owned(),
                    ));
                }
                Ok(Self::Fragmentation {
                    layer_id: payload_hdr.layer_id,
                    temporal_id_plus1: payload_hdr.temporal_id_plus1,
                    fu_header,
                    fragment,
                })
            }
            HEVC_RTP_PACI_TYPE => Ok(Self::Paci(reader.read_remaining_bytes())),
            other => Err(RtpError::HevcSequenceFailed(format!(
                "unsupported RFC 7798 payload header type {other}"
            ))),
        }
    }
}

/// Reassembled HEVC access unit output by [`RtpHevcSequencer`].
#[derive(Debug, Clone)]
pub struct RtpHevcBufferItem {
    pub rtp_header: RtpHeader,
    pub nal_units: Vec<HevcNalUnit>,
    pub vps: Option<HevcNalUnit>,
    pub sps: Option<HevcNalUnit>,
    pub pps: Option<HevcNalUnit>,
    pub is_irap: bool,
}

/// RFC 7798 HEVC RTP packetizer supporting Single NALU (`0..=47`), `AP` (`48`), and `FU` (`49`).
#[derive(Debug, Clone)]
pub struct RtpHevcPacketizer {
    header: RtpHeader,
    mtu: usize,
    nal_units: Vec<HevcNalUnit>,
    vps_nalus: Vec<HevcNalUnit>,
    sps_nalus: Vec<HevcNalUnit>,
    pps_nalus: Vec<HevcNalUnit>,
    origin_ns: Option<u64>,
    base_rtp_ts: u32,
    frame_timestamp_ns: u64,
}

impl RtpHevcPacketizer {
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
            nal_units: Vec::new(),
            vps_nalus: Vec::new(),
            sps_nalus: Vec::new(),
            pps_nalus: Vec::new(),
            origin_ns: None,
            base_rtp_ts,
            frame_timestamp_ns: 0,
        }
    }

    pub fn with_mtu_and_ssrc(mtu: usize, ssrc: u32) -> Self {
        Self::new(
            mtu,
            ssrc,
            HEVC_VIDEO.try_into().expect("static RTP payload type"),
        )
    }

    fn encode_ap(batch: &[HevcNalUnit]) -> Result<Bytes, RtpError> {
        let min_layer = batch
            .iter()
            .map(|n| n.header.layer_id)
            .min()
            .unwrap_or(HevcLayerId::BASE);
        let min_tid = batch
            .iter()
            .map(|n| n.header.temporal_id_plus1)
            .min()
            .unwrap_or(HevcTemporalIdPlus1::TID0);
        let ap_hdr = HevcNaluHeader {
            nal_unit_type: HevcNaluType::Unspecified(HEVC_RTP_AP_TYPE),
            layer_id: min_layer,
            temporal_id_plus1: min_tid,
        };
        let total_len =
            HevcNaluHeader::LEN + batch.iter().map(|n| 2 + n.encoded_len()).sum::<usize>();
        let mut buf = BytesMut::with_capacity(total_len);
        {
            let mut w = ByteWriter::new(&mut buf);
            ap_hdr
                .encode(&mut w)
                .map_err(|e| RtpError::HevcPacketizationFailed(e.to_string()))?;
            for nalu in batch {
                let len = u16::try_from(nalu.encoded_len()).map_err(|_| {
                    RtpError::HevcPacketizationFailed("AP NALU exceeds u16".to_owned())
                })?;
                w.write_u16_be(len);
                nalu.encode(&mut w)
                    .map_err(|e| RtpError::HevcPacketizationFailed(e.to_string()))?;
            }
        }
        Ok(buf.freeze())
    }
}

impl RtpPayloadizer for RtpHevcPacketizer {
    type Frame = Vec<HevcNalUnit>;
    type Error = RtpError;

    fn payloadize(
        &mut self,
        nalus: Self::Frame,
        max_payload_len: usize,
        out: &mut Vec<(bool, Bytes)>,
    ) -> Result<(), Self::Error> {
        if max_payload_len <= FU_OVERHEAD_LEN + 1 {
            return Err(RtpError::MTUTooSmall(max_payload_len));
        }
        if nalus.is_empty() {
            return Ok(());
        }

        let start_idx = out.len();
        let mut ap_batch: Vec<HevcNalUnit> = Vec::new();
        let mut ap_bytes: usize = HevcNaluHeader::LEN;

        let flush_ap = |batch: &mut Vec<HevcNalUnit>,
                        ap_len: &mut usize,
                        dst: &mut Vec<(bool, Bytes)>|
         -> Result<(), RtpError> {
            if batch.is_empty() {
                return Ok(());
            }
            if batch.len() == 1 {
                let single = batch.pop().unwrap();
                let bytes = single
                    .encode_to_bytes()
                    .map_err(|e| RtpError::HevcPacketizationFailed(e.to_string()))?;
                dst.push((false, bytes));
            } else {
                let bytes = Self::encode_ap(batch)?;
                batch.clear();
                dst.push((false, bytes));
            }
            *ap_len = HevcNaluHeader::LEN;
            Ok(())
        };

        for nalu in nalus {
            let nalu_len = nalu.encoded_len();
            if nalu_len <= max_payload_len && nalu_len <= u16::MAX as usize {
                // Can this NALU join the current AP batch?
                let candidate_ap_len = if ap_batch.is_empty() {
                    // Single NALU costs `nalu_len`; AP of >=2 costs `2 + sum(2 + len)`
                    HevcNaluHeader::LEN + 2 + nalu_len
                } else {
                    ap_bytes + 2 + nalu_len
                };
                if candidate_ap_len <= max_payload_len {
                    ap_bytes = candidate_ap_len;
                    ap_batch.push(nalu);
                    continue;
                }
                flush_ap(&mut ap_batch, &mut ap_bytes, out)?;
                if HevcNaluHeader::LEN + 2 + nalu_len <= max_payload_len {
                    ap_bytes = HevcNaluHeader::LEN + 2 + nalu_len;
                    ap_batch.push(nalu);
                } else {
                    let bytes = nalu
                        .encode_to_bytes()
                        .map_err(|e| RtpError::HevcPacketizationFailed(e.to_string()))?;
                    out.push((false, bytes));
                }
            } else {
                // Oversized NALU -> RFC 7798 §4.4.3 Fragmentation Units (`FU`, Type = 49)
                flush_ap(&mut ap_batch, &mut ap_bytes, out)?;
                let fu_payload_hdr = HevcNaluHeader {
                    nal_unit_type: HevcNaluType::Unspecified(HEVC_RTP_FU_TYPE),
                    layer_id: nalu.header.layer_id,
                    temporal_id_plus1: nalu.header.temporal_id_plus1,
                }
                .to_bytes();
                let max_frag = max_payload_len - FU_OVERHEAD_LEN;
                let body = &nalu.payload;
                if body.len() <= max_frag {
                    // Edge case where `nalu_len == max_payload_len + 1`: force at least 2 fragments so !(S && E)
                    let mid = (body.len() / 2).max(1);
                    for (idx, slice) in [&body[..mid], &body[mid..]].into_iter().enumerate() {
                        let fu_hdr = HevcFuHeader {
                            start: idx == 0,
                            end: idx == 1,
                            fu_type: nalu.header.nal_unit_type,
                        };
                        let mut buf = BytesMut::with_capacity(FU_OVERHEAD_LEN + slice.len());
                        buf.extend_from_slice(&fu_payload_hdr);
                        buf.extend_from_slice(&[fu_hdr.to_byte()]);
                        buf.extend_from_slice(slice);
                        out.push((false, buf.freeze()));
                    }
                } else {
                    let mut offset = 0usize;
                    while offset < body.len() {
                        let end = (offset + max_frag).min(body.len());
                        let fu_hdr = HevcFuHeader {
                            start: offset == 0,
                            end: end == body.len(),
                            fu_type: nalu.header.nal_unit_type,
                        };
                        let mut buf = BytesMut::with_capacity(FU_OVERHEAD_LEN + (end - offset));
                        buf.extend_from_slice(&fu_payload_hdr);
                        buf.extend_from_slice(&[fu_hdr.to_byte()]);
                        buf.extend_from_slice(&body[offset..end]);
                        out.push((false, buf.freeze()));
                        offset = end;
                    }
                }
            }
        }
        flush_ap(&mut ap_batch, &mut ap_bytes, out)?;
        if out.len() > start_idx
            && let Some(last) = out.last_mut()
        {
            last.0 = true;
        }
        Ok(())
    }
}

impl RtpTrivialPacketPacketizer for RtpHevcPacketizer {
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
        HEVC_RTP_CLOCK_RATE
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError> {
        let nalus = match item {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(hevc_item)) => hevc_item.nalus,
            other => {
                return Err(RtpError::HevcPacketizationFailed(format!(
                    "expected hevc video item, got {:?}",
                    other
                )));
            }
        };
        let (mut vps, mut sps, mut pps) = (Vec::new(), Vec::new(), Vec::new());
        for nalu in nalus {
            match nalu.header.nal_unit_type {
                HevcNaluType::VpsNut => vps.push(nalu),
                HevcNaluType::SpsNut => sps.push(nalu),
                HevcNaluType::PpsNut => pps.push(nalu),
                _ => self.nal_units.push(nalu),
            }
        }
        if !vps.is_empty() {
            self.vps_nalus = vps;
        }
        if !sps.is_empty() {
            self.sps_nalus = sps;
        }
        if !pps.is_empty() {
            self.pps_nalus = pps;
        }
        Ok(())
    }

    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        if self.nal_units.is_empty() {
            return Ok(Vec::new());
        }
        let capacity = (self.mtu & !3).saturating_sub(self.header.encoded_len());
        if capacity <= FU_OVERHEAD_LEN + 8 {
            return Err(RtpError::MTUTooSmall(self.mtu));
        }

        let has_irap = self
            .nal_units
            .iter()
            .any(|n| n.header.nal_unit_type.is_random_access());
        let mut frame_nalus = Vec::with_capacity(self.nal_units.len() + 3);
        if has_irap {
            frame_nalus.extend(
                self.vps_nalus
                    .iter()
                    .chain(&self.sps_nalus)
                    .chain(&self.pps_nalus)
                    .cloned(),
            );
        }
        frame_nalus.append(&mut self.nal_units);

        let mut payloads = Vec::new();
        self.payloadize(frame_nalus, capacity, &mut payloads)?;

        let base_wc = self.origin_ns.unwrap_or(self.frame_timestamp_ns);
        let rtp_ts = rtp_timestamp_from_pts_ns(
            self.frame_timestamp_ns,
            base_wc,
            u64::from(self.base_rtp_ts),
            HEVC_RTP_CLOCK_RATE,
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
struct InProgressHevcFu {
    ssrc: u32,
    header: HevcNaluHeader,
    rtp_timestamp: u32,
    last_seq: u16,
    buf: BytesMut,
}

#[derive(Debug)]
struct InProgressHevcAccessUnit {
    first_header: RtpHeader,
    nal_units: Vec<HevcNalUnit>,
    is_irap: bool,
}

/// RFC 7798 HEVC RTP jitter-buffer sequencer & access-unit reassembler (`Single NALU` + `AP` + `FU`).
#[derive(Debug)]
pub struct RtpHevcSequencer {
    seq: RtpTrivialSequencer,
    current_fu: Option<InProgressHevcFu>,
    current_au: Option<InProgressHevcAccessUnit>,
    vps: Option<HevcNalUnit>,
    sps: Option<HevcNalUnit>,
    pps: Option<HevcNalUnit>,
    budget: crate::packet::sequencer::ReassemblyBudget,
    fragment_gaps: yams_diagnostics::FailureCount,
    ready: Vec<RtpBufferItem>,
}

impl RtpHevcSequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new(capacity, initial_buffer_packets),
            current_fu: None,
            current_au: None,
            vps: None,
            sps: None,
            pps: None,
            budget: Default::default(),
            fragment_gaps: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_realtime(capacity: usize) -> Self {
        Self {
            seq: RtpTrivialSequencer::new_realtime(capacity),
            current_fu: None,
            current_au: None,
            vps: None,
            sps: None,
            pps: None,
            budget: Default::default(),
            fragment_gaps: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_passthru() -> Self {
        Self {
            seq: RtpTrivialSequencer::new_passthru(),
            current_fu: None,
            current_au: None,
            vps: None,
            sps: None,
            pps: None,
            budget: Default::default(),
            fragment_gaps: Default::default(),
            ready: Vec::new(),
        }
    }

    fn flush_current_au(&mut self) {
        let Some(au) = self.current_au.take() else {
            return;
        };
        if au.nal_units.is_empty()
            && !(self.vps.is_some() && self.sps.is_some() && self.pps.is_some())
        {
            return;
        }
        self.ready
            .push(RtpBufferItem::Video(RtpBufferVideoItem::Hevc(
                RtpHevcBufferItem {
                    rtp_header: au.first_header,
                    nal_units: au.nal_units,
                    vps: self.vps.clone(),
                    sps: self.sps.clone(),
                    pps: self.pps.clone(),
                    is_irap: au.is_irap,
                },
            )));
    }

    fn ingest_nalu(&mut self, rtp_hdr: &RtpHeader, nalu: HevcNalUnit) {
        match nalu.header.nal_unit_type {
            HevcNaluType::VpsNut => {
                self.vps = Some(nalu);
                return;
            }
            HevcNaluType::SpsNut => {
                self.sps = Some(nalu);
                return;
            }
            HevcNaluType::PpsNut => {
                self.pps = Some(nalu);
                return;
            }
            _ => {}
        }
        let is_irap = nalu.header.nal_unit_type.is_random_access();
        let au = self
            .current_au
            .get_or_insert_with(|| InProgressHevcAccessUnit {
                first_header: rtp_hdr.clone(),
                nal_units: Vec::new(),
                is_irap: false,
            });
        au.is_irap |= is_irap;
        au.nal_units.push(nalu);
    }

    fn process_ordered_packet(&mut self, pkt: RtpTrivialPacket) -> Result<(), RtpError> {
        self.budget.admit(&pkt)?;
        if self.current_au.as_ref().is_some_and(|unit| {
            unit.first_header.ssrc != pkt.header.ssrc
                || unit.first_header.timestamp != pkt.header.timestamp
        }) {
            self.current_au = None;
            self.current_fu = None;
        }

        match HevcRtpPacket::decode_payload(pkt.payload)? {
            HevcRtpPacket::SingleNalu(nalu) => {
                self.current_fu = None;
                self.ingest_nalu(&pkt.header, nalu);
            }
            HevcRtpPacket::Aggregation(nalus) => {
                self.current_fu = None;
                for nalu in nalus {
                    self.ingest_nalu(&pkt.header, nalu);
                }
            }
            HevcRtpPacket::Fragmentation {
                layer_id,
                temporal_id_plus1,
                fu_header,
                fragment,
            } => {
                if fu_header.start {
                    let mut buf = BytesMut::with_capacity(fragment.len() * 2);
                    buf.extend_from_slice(&fragment);
                    self.current_fu = Some(InProgressHevcFu {
                        ssrc: pkt.header.ssrc,
                        header: HevcNaluHeader {
                            nal_unit_type: fu_header.fu_type,
                            layer_id,
                            temporal_id_plus1,
                        },
                        rtp_timestamp: pkt.header.timestamp,
                        last_seq: pkt.header.sequence_number,
                        buf,
                    });
                } else if let Some(mut fu) = self.current_fu.take() {
                    let contiguous = pkt.header.sequence_number == fu.last_seq.wrapping_add(1)
                        && pkt.header.timestamp == fu.rtp_timestamp
                        && pkt.header.ssrc == fu.ssrc
                        && fu.header.nal_unit_type == fu_header.fu_type;
                    if contiguous {
                        fu.buf.extend_from_slice(&fragment);
                        fu.last_seq = pkt.header.sequence_number;
                        if fu_header.end {
                            let nalu = HevcNalUnit::new(fu.header, fu.buf.freeze());
                            self.ingest_nalu(&pkt.header, nalu);
                        } else {
                            self.current_fu = Some(fu);
                        }
                    } else if let Some(count) = self.fragment_gaps.record() {
                        tracing::debug!(
                            operation = "rtp.hevc_sequence",
                            code = "rtp.fragment_gap",
                            count,
                            expected_seq = fu.last_seq.wrapping_add(1),
                            got_seq = pkt.header.sequence_number,
                            "dropping incomplete HEVC FU due to missing RTP sequence"
                        );
                    }
                }
            }
            HevcRtpPacket::Paci(_) => {}
        }

        if pkt.header.marker {
            self.current_fu = None;
            // Ensure pure parameter-set packets with M=1 or VCL access units flush cleanly
            if self.current_au.is_none()
                && self.vps.is_some()
                && self.sps.is_some()
                && self.pps.is_some()
            {
                self.current_au = Some(InProgressHevcAccessUnit {
                    first_header: pkt.header,
                    nal_units: Vec::new(),
                    is_irap: false,
                });
            }
            self.flush_current_au();
        }
        Ok(())
    }
}

impl RtpBufferedSequencer for RtpHevcSequencer {
    fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        let queued = self.seq.enqueue(packet);
        let drained = drain_ordered(self.seq.try_dump(), |pkt| {
            self.process_ordered_packet(pkt).inspect_err(|_| {
                self.current_au = None;
                self.current_fu = None;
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

    use codec_common::video::HevcVideoConfig;
    use codec_hevc::{
        params::{HevcPps, HevcSps, HevcVps},
        ptl::HevcProfileTierLevel,
    };

    use super::*;
    use crate::packet::packetizer::RtpTrivialPacketizerHevcItem;

    fn sample_hevc_config() -> (HevcVps, HevcSps, HevcPps, HevcVideoConfig) {
        let ptl = HevcProfileTierLevel::default();
        let vps = HevcVps {
            profile_tier_level: ptl,
            ..Default::default()
        };
        let sps = HevcSps::minimal_main(
            NonZeroU32::new(1280).unwrap(),
            NonZeroU32::new(720).unwrap(),
            ptl,
        );
        let pps = HevcPps::default();
        let cfg = HevcVideoConfig {
            vps: Some(vps),
            sps: Some(sps),
            pps: Some(pps),
            hvcc: None,
        };
        (vps, sps, pps, cfg)
    }

    #[test]
    fn irap_includes_each_cached_pps_in_order() {
        let (vps, sps, mut pps, _) = sample_hevc_config();
        let first = HevcNalUnit::from(&pps);
        pps.pps_id = codec_hevc::params::HevcPpsId::try_new(1).unwrap();
        let second = HevcNalUnit::from(&pps);
        let mut packetizer = RtpHevcPacketizer::with_mtu_and_ssrc(1200, 42);
        for nalus in [
            vec![
                HevcNalUnit::from(&vps),
                HevcNalUnit::from(&sps),
                first.clone(),
                second.clone(),
            ],
            vec![HevcNalUnit::new(
                HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                Bytes::from_static(&[1, 2, 3]),
            )],
        ] {
            packetizer
                .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(
                    RtpTrivialPacketizerHevcItem { nalus },
                )))
                .unwrap();
        }
        let packets = packetizer.build().unwrap();
        let HevcRtpPacket::Aggregation(units) =
            HevcRtpPacket::decode_payload(packets[0].payload.clone()).unwrap()
        else {
            panic!()
        };
        assert_eq!(&units[2..4], &[first, second]);
    }

    #[test]
    fn test_hevc_fu_header_rejects_both_start_and_end_set() {
        assert!(HevcFuHeader::try_from(0xC0 | 19).is_err());
        let valid = HevcFuHeader::try_from(0x80 | 19).unwrap();
        assert_eq!(u8::from(valid), 0x80 | 19);
    }

    #[test]
    fn test_hevc_packetizer_ap_and_fu_fragmentation_and_sequencer_roundtrip() {
        let (vps, sps, pps, _) = sample_hevc_config();
        let vps_nalu = HevcNalUnit::from(&vps);
        let sps_nalu = HevcNalUnit::from(&sps);
        let pps_nalu = HevcNalUnit::from(&pps);

        let mut packetizer = RtpHevcPacketizer::with_mtu_and_ssrc(400, 0xCAFE_1234);
        packetizer.set_frame_timestamp_ns(100);
        // Feed parameter sets first (like MediaFrame::VideoConfig)
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(
                RtpTrivialPacketizerHevcItem {
                    nalus: vec![vps_nalu.clone(), sps_nalu.clone(), pps_nalu.clone()],
                },
            )))
            .unwrap();
        assert!(packetizer.build().unwrap().is_empty());

        // Now feed SEI + 1200-byte IDR_W_RADL slice -> VPS+SPS+PPS+SEI aggregated into AP (48), IDR split into FUs (49)
        let sei_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::PrefixSeiNut),
            Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]),
        );
        let idr_body: Vec<u8> = (0..1200).map(|i| (i % 251) as u8).collect();
        let idr_nalu = HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
            Bytes::from(idr_body),
        );
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Hevc(
                RtpTrivialPacketizerHevcItem {
                    nalus: vec![sei_nalu.clone(), idr_nalu.clone()],
                },
            )))
            .unwrap();
        let packets = packetizer.build().unwrap();
        assert!(packets.len() >= 4);
        // First packet must be an RFC 7798 AP (Type == 48)
        assert!(matches!(
            HevcRtpPacket::decode_payload(packets[0].payload.clone()).unwrap(),
            HevcRtpPacket::Aggregation(ref u) if u.len() == 4
        ));
        // Second packet must be an RFC 7798 FU (Type == 49) with start=true
        assert!(matches!(
            HevcRtpPacket::decode_payload(packets[1].payload.clone()).unwrap(),
            HevcRtpPacket::Fragmentation { fu_header, .. } if fu_header.start && !fu_header.end
        ));
        assert!(!packets[0].header.marker);
        assert!(packets.last().unwrap().header.marker);

        // A marker-less prefix from the preceding timestamp must not be
        // emitted when the next complete frame arrives.
        let mut prefix = packets[0].clone();
        prefix.header.timestamp = prefix.header.timestamp.wrapping_sub(1);
        prefix.header.sequence_number = prefix.header.sequence_number.wrapping_sub(1);
        prefix.header.marker = false;
        let mut sequencer = RtpHevcSequencer::new_realtime(64);
        sequencer.enqueue(prefix).unwrap();
        for pkt in packets {
            sequencer.enqueue(pkt).unwrap();
        }
        let dumped = sequencer.try_dump();
        assert_eq!(dumped.len(), 1);
        let RtpBufferItem::Video(RtpBufferVideoItem::Hevc(item)) = &dumped[0] else {
            panic!("expected HEVC buffer item");
        };
        assert!(item.is_irap);
        assert_eq!(item.vps.as_ref(), Some(&vps_nalu));
        assert_eq!(item.sps.as_ref(), Some(&sps_nalu));
        assert_eq!(item.pps.as_ref(), Some(&pps_nalu));
        assert_eq!(item.nal_units, vec![sei_nalu, idr_nalu]);
    }

    #[test]
    fn test_hevc_fmtp_sprop_parameter_sets_roundtrip() {
        let (_, _, _, cfg) = sample_hevc_config();
        let fmtp = RtpHevcFmtp::from(&cfg);
        let rendered = fmtp.to_string();
        assert!(rendered.contains("profile-id=1"));
        assert!(rendered.contains("level-id=120"));
        assert!(rendered.contains("sprop-vps="));
        assert!(rendered.contains("sprop-sps="));
        assert!(rendered.contains("sprop-pps="));

        let parsed: RtpHevcFmtp = rendered.parse().unwrap();
        assert_eq!(parsed, fmtp);
        let rebuilt = parsed.to_video_config().unwrap().unwrap();
        assert_eq!(rebuilt.sps.as_ref().unwrap().cropped_width(), 1280);
        assert_eq!(rebuilt.sps.as_ref().unwrap().cropped_height(), 720);
    }

    #[test]
    fn test_rtsp_describe_sdp_hevc_fmtp_to_base64_sps_end_to_end_inspect() {
        use std::borrow::Cow;

        use rtsp_formats::response::RtspResponse;
        use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, TextInspectWith};

        use super::parameters::HevcFmtpSdpInspector;

        let (_, _, _, cfg) = sample_hevc_config();
        let fmtp = RtpHevcFmtp::from(&cfg);
        let sdp_body = format!(
            "v=0\r\n\
             o=- 1001 1 IN IP4 127.0.0.1\r\n\
             s=yams-live\r\n\
             t=0 0\r\n\
             m=video 0 RTP/AVP 96\r\n\
             a=rtpmap:96 H265/90000\r\n\
             a=fmtp:96 {fmtp}\r\n"
        );
        let raw_rtsp = format!(
            "RTSP/1.0 200 OK\r\n\
             CSeq: 2\r\n\
             Content-Type: application/sdp\r\n\
             Content-Length: {}\r\n\
             \r\n\
             {sdp_body}",
            sdp_body.len()
        );

        let report = RtspResponse::inspect_text_with(&raw_rtsp, &HevcFmtpSdpInspector);
        assert!(report.is_ok(), "tree:\n{}", report.tree);

        // 1. RTSP status line token span
        let status_node = report.tree.find_by_path("status_line.status").unwrap();
        assert_eq!(status_node.value, SyntaxValue::UInt(200));
        assert_eq!(status_node.meaning.as_deref(), Some("OK"));
        assert_eq!(&raw_rtsp[status_node.span.byte_range()], "200");

        // 2. Embedded SDP `a=rtpmap:96 H265/90000` span directly in RTSP packet coordinates
        let clock_node = report
            .tree
            .find_by_path("body.media_description[0].attributes[0].rtpmap.clock_rate")
            .unwrap();
        assert_eq!(clock_node.value, SyntaxValue::UInt(90_000));
        assert_eq!(clock_node.unit(), Some("Hz"));
        assert_eq!(&raw_rtsp[clock_node.span.byte_range()], "90000");
        assert_eq!(
            report
                .tree
                .node_at_bit(BitPos::new(clock_node.span.start.byte + 2, 0)),
            BitHit::Node(clock_node.id)
        );

        // 3. Decoupled `HevcFmtpSdpInspector` expansion of `a=fmtp:96 ...`
        let prof_node = report
            .tree
            .find_by_path("body.media_description[0].attributes[1].fmtp.hevc_fmtp.profile-id")
            .unwrap();
        assert_eq!(prof_node.value, SyntaxValue::UInt(1));
        assert_eq!(prof_node.meaning.as_deref(), Some("Main"));
        assert_eq!(&raw_rtsp[prof_node.span.byte_range()], "1");

        let sprop_sps_node = report
            .tree
            .find_by_path("body.media_description[0].attributes[1].fmtp.hevc_fmtp.sprop-sps[0]")
            .unwrap();
        let b64_slice = &raw_rtsp[sprop_sps_node.span.byte_range()];
        assert!(!b64_slice.is_empty() && !b64_slice.contains(';'));

        // 4. Transformed Base64 -> binary RBSP `HevcSps` attachment with 0x03 escapes & cropped resolution!
        let attachments: Vec<_> = report.tree.attachments_for(sprop_sps_node.id).collect();
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].label, "base64_hevc_sps");
        let sps_tree = &attachments[0].tree;
        assert!(!sps_tree.ebsp_escapes.is_empty());
        assert_eq!(
            sps_tree
                .find_by_path("nalu_header.nal_unit_type")
                .unwrap()
                .meaning
                .as_deref(),
            Some("SPS_NUT")
        );
        assert_eq!(
            sps_tree
                .find_by_path("sps_rbsp.cropped_resolution")
                .unwrap()
                .value,
            SyntaxValue::Text(Cow::Borrowed("1280x720"))
        );

        // 5. Invalid `profile-id=99` pins diagnostic directly to the `"99"` token in the RTSP packet
        let bad_rtsp = raw_rtsp.replace("profile-id=1", "profile-id=99");
        let bad_len = sdp_body.len() + 1;
        let bad_rtsp = bad_rtsp.replace(
            &format!("Content-Length: {}", sdp_body.len()),
            &format!("Content-Length: {bad_len}"),
        );
        let bad_rep = RtspResponse::inspect_text_with(&bad_rtsp, &HevcFmtpSdpInspector);
        let bad_prof = bad_rep
            .tree
            .find_by_path("body.media_description[0].attributes[1].fmtp.hevc_fmtp.profile-id")
            .unwrap();
        assert_eq!(bad_prof.status, NodeStatus::Invalid);
        assert_eq!(&bad_rtsp[bad_prof.span.byte_range()], "99");
        assert_eq!(bad_rep.tree.diagnostics[0].node_id, bad_prof.id);
    }
}
