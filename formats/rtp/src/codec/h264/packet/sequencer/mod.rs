use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure};

use super::{AvcParameters, AvcSnapshot, RtpH264Packet};
use crate::codec::h264::aggregation::{AggregatedPayload, AggregationPacketType};
use crate::codec::h264::packet::sequencer::fragments::RtpH264FragmentsBufferItem;
use crate::codec::h264::packet::sequencer::timestamp_grouper::TimestampGrouper;
use crate::{
    codec::h264::{
        RtpH264NalUnit,
        aggregation::AggregationNalUnits,
        errors::{RtpH264Error, RtpH264Result},
        fragmented::FragmentedUnit,
        paramters::{
            errors::H264SDPError, packetization_mode::PacketizationMode, rfc6184::RtpH264Fmtp,
        },
        single_nalu::SingleNalUnit,
    },
    errors::RtpError,
    header::RtpHeader,
    packet::sequencer::{
        ParameterBinding, ParameterChanges, RtpBufferItem, RtpBufferVideoItem, RtpBufferedSequencer,
    },
};
use codec_common::video::VideoConfig;
use codec_h264::{nalu::NalUnit, nalu_type::NALUType};
use de_interleaving::{DeInterleavingBuffer, RtpH264DeInterleavingParameters};
use fragments::RtpH264FragmentsBuffer;
use std::vec;
use std::{collections::VecDeque, sync::Arc};
use utils::traits::buffer::{GenericFragmentComposer, GenericSequencer};
pub mod de_interleaving;
pub mod fragments;
mod origins;
mod timestamp_grouper;

#[derive(Debug, Clone)]
pub struct RtpH264BufferItem {
    pub nal_units: Vec<NalUnit>,
    config: Option<Arc<AvcSnapshot>>,
    pub parameters: ParameterBinding,
    pub rtp_header: RtpHeader,
    pub decode_order_number: Option<u16>,
    pub timestamp_offset: Option<u32>,
}

impl RtpH264BufferItem {
    pub fn new(
        nal_units: Vec<NalUnit>,
        rtp_header: RtpHeader,
        decode_order_number: Option<u16>,
        timestamp_offset: Option<u32>,
    ) -> Self {
        Self {
            nal_units,
            config: None,
            parameters: ParameterBinding::default(),
            rtp_header,
            decode_order_number,
            timestamp_offset,
        }
    }

    /// Only completed items have an applied parameter snapshot.
    pub fn inband_config(&self) -> Option<&(Vec<u8>, VideoConfig)> {
        self.config.as_ref().map(|s| &s.config)
    }

    /// SEI and the first slice can arrive in separate RTP packets.
    pub fn is_random_access(&self) -> bool {
        codec_h264::nalu::is_random_access(&self.nal_units)
    }

    fn merge(&mut self, other: Self) {
        self.parameters
            .sample
            .append(self.nal_units.len(), other.parameters.sample);
        self.rtp_header.origins.append(&other.rtp_header.origins);
        self.nal_units.extend(other.nal_units);
    }
}

const DEFAULT_BUFFER_CAPACITY: usize = 8192;
const DEFAULT_FRAGMENT_BUFFER_CAPACITY: usize =
    crate::packet::sequencer::ReassemblyBudget::MAX_BYTES;

pub struct RtpH264Sequencer {
    budget: crate::packet::sequencer::ReassemblyBudget,
    buffer_capacity: usize,
    evictions: FailureCount,
    evicted_changes: ParameterChanges,
    packetization_mode: PacketizationMode,
    decoder_buffer: VecDeque<RtpH264BufferItem>,
    de_interleaving_buffer: Option<DeInterleavingBuffer>,
    fragments_buffer: RtpH264FragmentsBuffer,
    timestamp_grouper: TimestampGrouper,
    parameters: AvcParameters,
    origins: origins::AvcOrigins,
    declared_pps: Vec<NalUnit>,
}

/// Build a receiver from the sender's stream description. RFC 6184 §8.1
/// requires both interleaving properties here. A directionless fmtp parser
/// can also see recvonly capabilities (§8.2.2, Table 6).
impl TryFrom<&RtpH264Fmtp> for RtpH264Sequencer {
    type Error = H264SDPError;

    fn try_from(params: &RtpH264Fmtp) -> Result<Self, Self::Error> {
        let mode = params.packetization_mode.unwrap_or_default();
        if mode == PacketizationMode::Interleaved {
            params
                .sprop_interleaving_depth
                .ok_or(H264SDPError::MissingStreamParameter(
                    "sprop-interleaving-depth",
                ))?;
            params
                .sprop_deint_buf_req
                .ok_or(H264SDPError::MissingStreamParameter("sprop-deint-buf-req"))?;
        }
        let mut seq = Self::new(mode, params.into());
        if let Some(sets) = &params.sprop_parameter_sets {
            let mut units = Vec::new();
            for (index, sps) in sets.sps.iter().enumerate() {
                units.push(
                    sps.try_to_nalu()
                        .ctx(H264SDPError::EncodeParameterSet, |e| {
                            frame!("h264.seed_sequencer", kind = "sps", index, pt = params.fmt)
                                .with_reason(e.diagnostic())
                        })?,
                );
            }
            for (index, pps) in sets.pps.iter().enumerate() {
                units.push(
                    pps.try_to_nalu()
                        .ctx(H264SDPError::EncodeParameterSet, |e| {
                            frame!("h264.seed_sequencer", kind = "pps", index, pt = params.fmt)
                                .with_reason(e.diagnostic())
                        })?,
                );
            }
            if sets.sps.is_empty() {
                // A PPS-only announcement cannot be checked until its in-band SPS arrives.
                seq.declared_pps = units;
                return Ok(seq);
            }
            seq.parameters
                .update(&units)
                .ctx(H264SDPError::BuildDecoderConfig, |e| {
                    frame!("h264.seed_sequencer", pt = params.fmt).with_reason(e.diagnostic())
                })?;
        }
        Ok(seq)
    }
}

impl RtpH264Sequencer {
    pub fn new(
        packetization_mode: PacketizationMode,
        de_interleaving_parameters: RtpH264DeInterleavingParameters,
    ) -> Self {
        Self {
            budget: Default::default(),
            buffer_capacity: DEFAULT_BUFFER_CAPACITY,
            evictions: FailureCount::default(),
            evicted_changes: ParameterChanges::default(),
            fragments_buffer: RtpH264FragmentsBuffer::new(DEFAULT_FRAGMENT_BUFFER_CAPACITY),

            packetization_mode,

            decoder_buffer: VecDeque::new(),
            de_interleaving_buffer: if packetization_mode == PacketizationMode::Interleaved {
                Some(DeInterleavingBuffer::new(de_interleaving_parameters))
            } else {
                None
            },
            timestamp_grouper: TimestampGrouper::default(),
            parameters: AvcParameters::default(),
            origins: origins::AvcOrigins::default(),
            declared_pps: Vec::new(),
        }
    }

    fn update_parameters(&mut self, item: &RtpH264BufferItem) -> RtpH264Result<ParameterBinding> {
        let mut seeded;
        let units = if !self.declared_pps.is_empty()
            && item
                .nal_units
                .iter()
                .any(|n| n.header.nal_unit_type == NALUType::SPS)
        {
            seeded = self.declared_pps.clone();
            seeded.extend_from_slice(&item.nal_units);
            &seeded
        } else {
            &item.nal_units
        };
        let updates = self.origins.update(&mut self.parameters, units, item).ctx(
            RtpH264Error::ParameterUpdate,
            |e| {
                frame!(
                    "rtp.h264_parameters",
                    ssrc = item.rtp_header.ssrc,
                    timestamp = item.rtp_header.timestamp,
                    first_sequence = item.rtp_header.sequence_number,
                    complete = item.rtp_header.marker,
                    nalus = item.nal_units.len()
                )
                .with_reason(e.diagnostic())
            },
        )?;
        if self.parameters.active.is_some() {
            self.declared_pps.clear();
        }
        Ok(updates)
    }

    fn enqueue_decoder_buffer(&mut self, item: RtpH264BufferItem) -> RtpH264Result<()> {
        let grouped = self.timestamp_grouper.enqueue(item);
        // A new timestamp may expose a missing marker. Consume only complete
        // parameters from that group. Still process the new packet on failure.
        let previous = match grouped.incomplete {
            Some(incomplete) => self
                .update_parameters(&incomplete)
                .map(|updates| self.origins.defer(updates)),
            None => Ok(()),
        };
        let Some(mut item) = grouped.complete else {
            return previous;
        };
        let mut updates = self.update_parameters(&item)?;
        // An interleaved suffix may be released on its own at EOF.
        // Apply parameter updates, but never turn filler into a picture.
        if item
            .nal_units
            .iter()
            .all(|n| match self.packetization_mode {
                PacketizationMode::Interleaved => !n.header.nal_unit_type.is_vcl(),
                _ => matches!(n.header.nal_unit_type, NALUType::SPS | NALUType::PPS),
            })
        {
            self.origins.defer(updates);
            return previous;
        }
        if item.is_random_access()
            && let Some(active) = &self.parameters.active
        {
            item.nal_units
                .retain(|n| !matches!(n.header.nal_unit_type, NALUType::SPS | NALUType::PPS));
            item.nal_units.splice(..0, active.prefix.iter().cloned());
            updates.inserted_prefix = active.prefix.len();
        } else {
            updates.sample = std::mem::take(&mut item.parameters.sample);
        }
        item.config = self.parameters.active.clone();
        item.parameters = self.origins.finish(updates);

        if self.decoder_buffer.len() >= self.buffer_capacity {
            if let Some(evicted) = self.decoder_buffer.pop_front() {
                self.evicted_changes.defer(evicted.parameters);
            }
            if let Some(count) = self.evictions.record() {
                tracing::warn!(
                    operation = "rtp.h264_sequence",
                    code = "rtp.decoder_capacity",
                    capacity = self.buffer_capacity,
                    count,
                    "Discarding oldest buffered H.264 item"
                );
            }
        }

        self.decoder_buffer.push_back(item);
        previous
    }

    fn enqueue_nals(&mut self, mut item: RtpH264BufferItem, first: usize) -> RtpH264Result<()> {
        self.origins.capture(&mut item, first);
        if item.decode_order_number.is_none() {
            return self.enqueue_decoder_buffer(item);
        }
        if let Some(de_interleaving) = &mut self.de_interleaving_buffer {
            de_interleaving.enqueue(item)?;
            de_interleaving
                .try_dump()
                .into_iter()
                .try_for_each(|item| self.enqueue_decoder_buffer(item))?;
        }

        Ok(())
    }

    fn on_aggregated_packet(
        &mut self,
        rtp_header: RtpHeader,
        packet: AggregationNalUnits,
    ) -> RtpH264Result<()> {
        match packet.payload {
            AggregatedPayload::StapA(stap_a_packet) => {
                let item = RtpH264BufferItem::new(stap_a_packet.nal_units, rtp_header, None, None);
                self.enqueue_nals(item, 0)?;
            }
            AggregatedPayload::StapB(stap_b_packet) => {
                // STAP-B carries the first DON. Each subsequent NAL advances
                // it modulo 2^16, even if every NAL shares the RTP timestamp.
                let mut don = stap_b_packet.decode_order_number;
                let mut nalus = stap_b_packet.nal_units.into_iter().enumerate().peekable();
                while let Some((ordinal, nal)) = nalus.next() {
                    let mut header = rtp_header.clone();
                    header.marker &= nalus.peek().is_none();
                    self.enqueue_nals(
                        RtpH264BufferItem::new(vec![nal], header, Some(don), None),
                        ordinal,
                    )?;
                    don = don.wrapping_add(1);
                }
            }
            AggregatedPayload::Mtap16(mtap16_packet) => {
                mtap16_packet
                    .nal_units
                    .into_iter()
                    .enumerate()
                    .try_for_each(|(ordinal, item)| {
                        let item = RtpH264BufferItem::new(
                            vec![item.nal_unit],
                            rtp_header.clone(),
                            Some(
                                mtap16_packet
                                    .decode_order_number_base
                                    .wrapping_add(item.decode_order_number_diff as u16),
                            ),
                            Some(item.timestamp_offset as u32),
                        );
                        self.enqueue_nals(item, ordinal)
                    })?;
            }
            AggregatedPayload::Mtap24(mtap24_packet) => {
                mtap24_packet
                    .nal_units
                    .into_iter()
                    .enumerate()
                    .try_for_each(|(ordinal, item)| {
                        let item = RtpH264BufferItem::new(
                            vec![item.nal_unit],
                            rtp_header.clone(),
                            Some(
                                mtap24_packet
                                    .decode_order_number_base
                                    .wrapping_add(item.decode_order_number_diff as u16),
                            ),
                            Some(item.timestamp_offset),
                        );
                        self.enqueue_nals(item, ordinal)
                    })?;
            }
        }
        Ok(())
    }

    /// Reject wire and reassembly failures before grouping complete NALs.
    /// Parameter validation can still fail for a displaced, earlier picture.
    fn reject_access_unit(&mut self, sequence: u16) {
        self.budget.reject(sequence);
        self.fragments_buffer = RtpH264FragmentsBuffer::new(DEFAULT_FRAGMENT_BUFFER_CAPACITY);
        self.timestamp_grouper = TimestampGrouper::default();
    }

    fn on_fragmented(
        &mut self,
        rtp_header: RtpHeader,
        packet: FragmentedUnit,
    ) -> RtpH264Result<()> {
        let sequence = rtp_header.sequence_number;
        let fragment_item = RtpH264FragmentsBufferItem {
            rtp_header,
            fragment: packet,
        };
        let complete = self
            .fragments_buffer
            .enqueue(fragment_item)
            .inspect_err(|_| self.reject_access_unit(sequence))?;
        if let Some(packet) = complete {
            self.enqueue_nals(packet, 0)?;
        }

        Ok(())
    }

    fn check_packet(&mut self, packet: &RtpH264Packet) -> RtpH264Result<()> {
        use PacketizationMode::{Interleaved, NonInterleaved, SingleNalu};
        let mode = self.packetization_mode;
        let (kind, allowed) = match &packet.payload {
            RtpH264NalUnit::SingleNalu(_) => ("single", mode != Interleaved),
            RtpH264NalUnit::Aggregated(packet) => match packet.header.aggregate_type {
                AggregationPacketType::MTAP16 | AggregationPacketType::MTAP24 => {
                    ("mtap", mode == Interleaved)
                }
                AggregationPacketType::STAPA => ("stap-a", mode == NonInterleaved),
                AggregationPacketType::STAPB => ("stap-b", mode == Interleaved),
            },
            RtpH264NalUnit::Fragmented(FragmentedUnit::FuA(_)) => ("fu-a", mode != SingleNalu),
            RtpH264NalUnit::Fragmented(FragmentedUnit::FuB(_)) => ("fu-b", mode == Interleaved),
        };
        if !allowed {
            return Err(RtpH264Error::UnexpectedPacketType { kind, mode });
        }
        if !matches!(packet.payload, RtpH264NalUnit::Fragmented(_)) {
            self.fragments_buffer.begin_nal(&packet.header)?;
        }
        Ok(())
    }

    pub fn on_packet(&mut self, packet: RtpH264Packet) -> RtpH264Result<()> {
        self.check_packet(&packet)
            .inspect_err(|_| self.reject_access_unit(packet.header.sequence_number))?;
        let rtp_header = packet.header;
        match packet.payload {
            RtpH264NalUnit::SingleNalu(SingleNalUnit(nalu)) => {
                let item = RtpH264BufferItem::new(vec![nalu], rtp_header, None, None);
                self.enqueue_nals(item, 0)?;
            }
            RtpH264NalUnit::Aggregated(aggregation) => {
                self.on_aggregated_packet(rtp_header, aggregation)?;
            }
            RtpH264NalUnit::Fragmented(fragmentation) => {
                self.on_fragmented(rtp_header, fragmentation)?
            }
        }

        Ok(())
    }

    pub fn try_dump_packets(&mut self) -> Vec<RtpH264BufferItem> {
        // Evicting a picture does not roll back its parameter installations.
        // Join the retained prefix once per drain, even after many evictions.
        if let Some(first) = self.decoder_buffer.front_mut() {
            self.evicted_changes
                .append(std::mem::take(&mut first.parameters.prefix));
            first.parameters.prefix = std::mem::take(&mut self.evicted_changes);
        }
        let mut result: Vec<RtpH264BufferItem> = Vec::with_capacity(self.decoder_buffer.len());
        while let Some(item) = self.decoder_buffer.pop_front() {
            result.push(item);
        }
        result
    }
}

impl RtpBufferedSequencer for RtpH264Sequencer {
    fn begin_parameter_epoch(&mut self, epoch: u64) {
        self.origins.begin_epoch(epoch, &self.parameters);
    }

    fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        if self.budget.account_non_media(ssrc, sequence) {
            self.fragments_buffer.account_non_media(ssrc, sequence);
        }
    }

    fn enqueue(&mut self, packet: crate::packet::RtpTrivialPacket) -> Result<(), RtpError> {
        let sequence = packet.header.sequence_number;
        let h264_packet = self
            .budget
            .admit(&packet)
            .and_then(|()| {
                RtpH264Packet::try_from(packet).ctx(RtpError::H264SequenceFailed, |e| {
                    frame!("rtp.h264_decode", sequence).with_reason(e.diagnostic())
                })
            })
            .inspect_err(|_| self.reject_access_unit(sequence))?;
        self.on_packet(h264_packet)
            .ctx(RtpError::H264SequenceFailed, |e| {
                frame!("rtp.h264_sequence", sequence).with_reason(e.diagnostic())
            })
    }

    fn try_dump(&mut self) -> Vec<crate::packet::sequencer::RtpBufferItem> {
        let packets = self.try_dump_packets();
        packets
            .into_iter()
            .map(|item| RtpBufferItem::Video(RtpBufferVideoItem::H264(item)))
            .collect()
    }

    fn finish(&mut self) -> Vec<RtpBufferItem> {
        // Keep the existing ready prefix out of the bounded decoder queue
        // while draining the final reordering window.
        let mut ready = self.try_dump();
        if let Some(order) = &mut self.de_interleaving_buffer {
            let mut rejected = FailureCount::default();
            for item in order.finish() {
                // EOF has no error channel. A failed parameter update is
                // transactional and must not discard later independent AUs.
                if let Err(error) = self.enqueue_decoder_buffer(item)
                    && let Some(count) = rejected.record()
                {
                    log_failure!(
                        WARN,
                        "rtp.h264_finish",
                        &error,
                        error.diagnostic_or("rtp.h264_parameter_update"),
                        "Rejected invalid H.264 parameters at ordered EOF",
                        count = count
                    );
                }
            }
            ready.extend(self.try_dump());
        }
        // No synthetic marker: an unfinished FU or access unit stays out
        // of the decoder and cannot be completed by a later input.
        self.timestamp_grouper = TimestampGrouper::default();
        self.fragments_buffer = RtpH264FragmentsBuffer::new(DEFAULT_FRAGMENT_BUFFER_CAPACITY);
        self.budget = Default::default();
        ready
    }
}

#[test]
fn declared_interleaved_stream_requires_both_buffer_properties() {
    use wire_codec::TextInspect;

    for (text, missing) in [
        ("packetization-mode=2", "sprop-interleaving-depth"),
        (
            "packetization-mode=2;sprop-deint-buf-req=0",
            "sprop-interleaving-depth",
        ),
        (
            "packetization-mode=2;sprop-interleaving-depth=0",
            "sprop-deint-buf-req",
        ),
    ] {
        // The same text remains valid input for directionless inspection.
        for params in [
            text.parse::<RtpH264Fmtp>().unwrap(),
            RtpH264Fmtp::inspect_text(text).parsed.unwrap(),
        ] {
            assert_eq!(
                params.packetization_mode,
                Some(PacketizationMode::Interleaved)
            );
            let Err(error) = RtpH264Sequencer::try_from(&params) else {
                panic!("accepted a stream without {missing}");
            };
            assert!(
                matches!(error, H264SDPError::MissingStreamParameter(field) if field == missing)
            );
            assert_eq!(
                error.diagnostic().unwrap().code(),
                "h264.missing_stream_parameter"
            );
        }
    }
    for text in [
        "max-fs=102",
        "packetization-mode=0",
        "packetization-mode=1",
        "packetization-mode=2;sprop-interleaving-depth=0;sprop-deint-buf-req=0",
        "sprop-deint-buf-req=64000;packetization-mode=2;sprop-interleaving-depth=45",
    ] {
        let params = text.parse::<RtpH264Fmtp>().unwrap();
        RtpH264Sequencer::try_from(&params).unwrap();
    }
}

#[test]
fn fu_gaps_and_source_changes_cannot_splice_frames() {
    use crate::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    use bytes::Bytes;
    let packet = |ssrc, seq, end| {
        let hdr = RtpHeaderBuilder::new(Default::default())
            .ssrc(ssrc)
            .timestamp(12)
            .sequence_number(seq)
            .marker(end)
            .build();
        let body = if end {
            &[0x7c, 0x45, 0xbb][..]
        } else {
            &[0x7c, 0x85, 0xaa][..]
        };
        RtpTrivialPacket::new(hdr, Bytes::copy_from_slice(body))
    };
    let mut seq = RtpH264Sequencer::new(PacketizationMode::NonInterleaved, Default::default());
    seq.enqueue(packet(1, 1, false)).unwrap();
    let gap = seq.enqueue(packet(1, 3, true)).unwrap_err();
    assert_eq!(gap.diagnostic().unwrap().code(), "rtp.sequence_gap");
    seq.enqueue(packet(1, 4, false)).unwrap();
    // A source change starts a fresh access unit but cannot complete the old FU.
    let error = seq.enqueue(packet(2, 5, true)).unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<RtpH264Error>(&error),
        Some(RtpH264Error::FragmentGap)
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "rtp.h264_fragment_gap");
    assert_eq!(report.frames()[0].operation(), "rtp.h264_sequence");
    assert!(report.to_string().contains("sequence=5"));
    assert!(seq.try_dump().is_empty());
    seq.enqueue(packet(2, u16::MAX, false)).unwrap();
    seq.enqueue(packet(2, 0, true)).unwrap();
    let units = seq.try_dump_packets();
    assert_eq!(units.len(), 1);
    assert_eq!(&units[0].nal_units[0].body[..], &[0xaa, 0xbb]);
}

#[test]
fn stap_b_advances_don_at_wrap_and_applies_the_marker_only_to_the_last_nal() {
    use crate::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    let mut seq = RtpH264Sequencer::new(PacketizationMode::Interleaved, Default::default());
    let header = RtpHeaderBuilder::new(Default::default())
        .ssrc(1)
        .timestamp(12)
        .sequence_number(3)
        .marker(true)
        .build();
    // DONB = 65535, then two VCL NALs in one access unit.
    let payload = &[0x79, 0xff, 0xff, 0, 2, 0x61, 0x80, 0, 2, 0x61, 0x81][..];
    seq.enqueue(RtpTrivialPacket::new(header, payload.into()))
        .unwrap();
    let frames = seq.try_dump_packets();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].nal_units.len(), 2);
    assert!(frames[0].rtp_header.marker);
    assert_eq!(frames[0].decode_order_number, Some(u16::MAX));
    assert_eq!(
        seq.de_interleaving_buffer
            .as_ref()
            .unwrap()
            .last_delivered(),
        Some(0)
    );
}

#[cfg(test)]
mod interleaved_tests {
    use super::*;
    use crate::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    use wire_codec::WireEncode;

    // First picture of the x264 48x64 two-slice CAVLC sample, without
    // Annex B start codes. The same picture is decoded by codec-h264.
    const SAMPLE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../codec/h264/tests/fixtures/mbaff-skip-cavlc.264"
    ));

    fn slices() -> [&'static [u8]; 2] {
        [&SAMPLE[40..55], &SAMPLE[59..75]]
    }

    fn sequencer(depth: u64) -> RtpH264Sequencer {
        RtpH264Sequencer::new(
            PacketizationMode::Interleaved,
            RtpH264DeInterleavingParameters {
                sprop_interleaving_depth: Some(depth),
                ..Default::default()
            },
        )
    }

    fn header(sequence: u16, timestamp: u32, marker: bool) -> RtpHeader {
        RtpHeaderBuilder::new(Default::default())
            .ssrc(1)
            .timestamp(timestamp)
            .sequence_number(sequence)
            .marker(marker)
            .build()
    }

    fn stap_b(header: RtpHeader, don: u16, units: &[&[u8]]) -> RtpTrivialPacket {
        let mut payload = vec![0x79];
        payload.extend_from_slice(&don.to_be_bytes());
        for nal in units {
            payload.extend_from_slice(&u16::try_from(nal.len()).unwrap().to_be_bytes());
            payload.extend_from_slice(nal);
        }
        RtpTrivialPacket::new(header, payload.into())
    }

    fn picture(batch: &[RtpBufferItem], timestamp: u32, don: u16) -> &RtpH264BufferItem {
        let [RtpBufferItem::Video(RtpBufferVideoItem::H264(frame))] = batch else {
            panic!("expected a single H.264 picture, got {batch:?}");
        };
        assert_eq!(frame.rtp_header.timestamp, timestamp);
        assert!(frame.rtp_header.marker && frame.is_random_access());
        assert_eq!(frame.decode_order_number, Some(don));
        let idrs: Vec<_> = frame
            .nal_units
            .iter()
            .filter(|nal| nal.header.nal_unit_type == NALUType::IDRSlice)
            .map(|nal| nal.encode_to_vec().unwrap())
            .collect();
        assert_eq!(idrs, slices());
        frame
    }

    #[test]
    fn first_stap_b_never_releases_the_marked_slice_before_its_prefix() {
        for first in [0u16, 10, u16::MAX] {
            let mut seq = sequencer(1);
            seq.enqueue(stap_b(header(1, 90, true), first, &slices()))
                .unwrap();
            assert!(seq.try_dump().is_empty());
            let next = first.wrapping_add(2);
            seq.enqueue(stap_b(header(2, 180, true), next, &slices()))
                .unwrap();
            picture(&seq.try_dump(), 90, first);
            picture(&seq.finish(), 180, next);
            assert!(seq.finish().is_empty());
        }
    }

    #[test]
    fn stap_b_keeps_packet_positions_across_don_wrap_and_eof_reordering() {
        use crate::packet::sequencer::{PacketOrigins, ParameterOrigin};

        let mut seq = sequencer(4);
        seq.begin_parameter_epoch(7);
        let mut vcl = header(10, 90, true);
        vcl.origins = PacketOrigins::single(120);
        seq.enqueue(stap_b(vcl, 1, &slices())).unwrap();
        let mut sets = header(11, 90, false);
        sets.origins = PacketOrigins::single(121);
        seq.enqueue(stap_b(sets, u16::MAX, &[&SAMPLE[30..36], &SAMPLE[4..26]]))
            .unwrap();
        let batch = seq.finish();
        let frame = picture(&batch, 90, u16::MAX);
        assert_eq!(frame.rtp_header.origins.units(), &[121, 120]);
        let origins = frame.parameters.config.entries();
        assert_eq!(origins.len(), 2);
        for (index, expected) in [1, 0].into_iter().enumerate() {
            assert!(matches!(&origins[index],
                (ordinal, ParameterOrigin::Packets { epoch: 7, packet_nal, packets })
                    if *ordinal == index && *packet_nal == expected && packets.units() == [121]));
        }
    }

    #[test]
    fn dropping_a_buffered_picture_preserves_its_committed_parameters() {
        use crate::packet::sequencer::{PacketOrigins, ParameterOrigin};
        let [a, b] = slices();
        let mut seq = sequencer(0);
        seq.buffer_capacity = 1;
        seq.begin_parameter_epoch(0);
        let mut initial = header(1, 90, true);
        initial.origins = PacketOrigins::single(111);
        seq.enqueue(stap_b(initial, 0, &[&SAMPLE[4..26], &SAMPLE[30..36], a, b]))
            .unwrap();
        let mut next = header(2, 180, true);
        next.origins = PacketOrigins::single(112);
        seq.enqueue(stap_b(next, 4, &[a, b])).unwrap();
        let batch = seq.try_dump();
        let frame = picture(&batch, 180, 4);
        assert_eq!(frame.rtp_header.origins.units(), &[112]);
        assert_eq!(frame.parameters.version, 2);
        assert_eq!(frame.parameters.prefix.entries().len(), 2);
        for change in frame.parameters.prefix.entries() {
            assert!(change.sample_ordinal.is_none());
            assert!(
                matches!(&change.source, ParameterOrigin::Packets { packets, .. } if packets.units() == [111])
            );
        }
    }

    #[test]
    fn ordered_eof_releases_the_marker_on_a_trailing_non_vcl_unit() {
        let [a, b] = slices();
        let mut seq = sequencer(0);
        seq.enqueue(stap_b(
            header(1, 90, true),
            10,
            &[a, b, &[0x0c, 0xff, 0x80]],
        ))
        .unwrap();
        assert!(seq.try_dump().is_empty());
        let batch = seq.finish();
        let frame = picture(&batch, 90, 10);
        assert_eq!(frame.nal_units.len(), 3);
        assert_eq!(
            frame.nal_units[2].header.nal_unit_type,
            NALUType::FillerData
        );
        assert!(seq.finish().is_empty());
    }

    #[test]
    fn ordered_eof_keeps_ready_and_later_pictures_around_bad_parameters_and_orphan_filler() {
        let mut seq = sequencer(2);
        // The ready prefix must not compete with the tail for queue space.
        seq.buffer_capacity = 1;
        seq.enqueue(stap_b(header(1, 90, true), 0, &slices()))
            .unwrap();
        seq.enqueue(stap_b(header(2, 180, true), 2, &[&[0x67, 0x80]]))
            .unwrap();
        seq.enqueue(stap_b(header(3, 270, true), 3, &slices()))
            .unwrap();
        // A standalone, non-reference STAP-B containing only filler.
        seq.enqueue(RtpTrivialPacket::new(
            header(4, 360, true),
            (&[0x19, 0, 5, 0, 3, 0x0c, 0xff, 0x80][..]).into(),
        ))
        .unwrap();
        assert_eq!(seq.decoder_buffer.len(), 1);
        let batch = seq.finish();
        assert_eq!(batch.len(), 2);
        picture(&batch[..1], 90, 0);
        picture(&batch[1..], 270, 3);
        assert!(seq.finish().is_empty());
    }

    #[test]
    fn ordered_eof_applies_parameter_sets_and_drops_unmarked_and_fragmented_tails() {
        let [a, b] = slices();
        let mut seq = sequencer(4);
        seq.enqueue(stap_b(
            header(1, 90, true),
            u16::MAX,
            &[&SAMPLE[4..26], &SAMPLE[30..36], a, b],
        ))
        .unwrap();
        seq.enqueue(stap_b(header(2, 180, false), 3, &[a])).unwrap();
        // FU-B starts the second slice but no FU-A carrying its end arrives.
        seq.enqueue(RtpTrivialPacket::new(
            header(3, 180, false),
            (&[0x7d, 0x85, 0, 4, 0x20][..]).into(),
        ))
        .unwrap();
        assert!(seq.try_dump().is_empty());
        let batch = seq.finish();
        let frame = picture(&batch, 90, u16::MAX);
        assert!(frame.inband_config().is_some());
        assert_eq!(frame.nal_units.len(), 4);
        assert!(seq.finish().is_empty());
        // A late FU-A cannot complete a discarded fragment.
        assert!(
            seq.enqueue(RtpTrivialPacket::new(
                header(4, 180, true),
                (&[0x7c, 0x45, 0x88][..]).into(),
            ))
            .is_err()
        );
    }
}

#[cfg(test)]
mod access_unit_tests {
    use super::*;
    use crate::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    use bytes::Bytes;

    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const START: &[u8] = &[0x7c, 0x85, 0xaa];
    const CONTINUATION: &[u8] = &[0x7c, 0x05, 0xbb];
    const END: &[u8] = &[0x7c, 0x45, 0xcc];

    fn packet(seq: u16, ts: u32, marker: bool, payload: &'static [u8]) -> RtpTrivialPacket {
        let header = RtpHeaderBuilder::new(Default::default())
            .ssrc(5)
            .sequence_number(seq)
            .timestamp(ts)
            .marker(marker)
            .build();
        RtpTrivialPacket::new(header, Bytes::from_static(payload))
    }

    #[test]
    fn rejected_fragment_or_payload_discards_the_whole_access_unit() {
        for payload in [CONTINUATION, END, &[0x7c][..]] {
            let mut seq =
                RtpH264Sequencer::new(PacketizationMode::NonInterleaved, Default::default());
            seq.enqueue(packet(1, 100, false, IDR)).unwrap();
            let error = seq.enqueue(packet(2, 100, false, payload)).unwrap_err();
            if payload.len() > 1 {
                assert_eq!(error.diagnostic().unwrap().code(), "rtp.h264_fragment_gap");
            }
            let suffix = seq.enqueue(packet(3, 100, true, IDR)).unwrap_err();
            assert!(matches!(
                suffix,
                RtpError::IncompleteAccessUnit(crate::errors::ReassemblyError::RejectedPrefix {
                    sequence: 2
                })
            ));
            seq.enqueue(packet(4, 200, true, IDR)).unwrap();
            let frames = seq.try_dump_packets();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].rtp_header.timestamp, 200);
        }
    }

    #[test]
    fn marker_must_not_complete_an_unfinished_fu() {
        for (first, last) in [(IDR, START), (START, CONTINUATION), (START, IDR)] {
            let mut seq =
                RtpH264Sequencer::new(PacketizationMode::NonInterleaved, Default::default());
            seq.enqueue(packet(1, 100, false, first)).unwrap();
            let error = seq.enqueue(packet(2, 100, true, last)).unwrap_err();
            assert_eq!(
                error.diagnostic().unwrap().code(),
                "rtp.unfinished_fragment"
            );
            assert!(seq.try_dump().is_empty());
            // Neither the FU nor a complete NAL preceding it may cross the marker.
            seq.enqueue(packet(3, 100, true, IDR)).unwrap();
            let frames = seq.try_dump_packets();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].nal_units.len(), 1);
            assert_eq!(frames[0].rtp_header.sequence_number, 3);
        }
    }

    #[test]
    fn previous_parameter_error_preserves_the_new_unmarked_picture() {
        let mut seq = RtpH264Sequencer::new(PacketizationMode::NonInterleaved, Default::default());
        seq.enqueue(packet(1, 100, false, &[0x67, 0x42])).unwrap();
        let error = seq.enqueue(packet(2, 200, false, IDR)).unwrap_err();
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert!(report.to_string().contains("timestamp=100"));
        seq.enqueue(packet(3, 200, false, START)).unwrap();
        seq.enqueue(packet(4, 200, true, END)).unwrap();
        let frames = seq.try_dump_packets();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].rtp_header.timestamp, 200);
        assert_eq!(frames[0].nal_units.len(), 2);
        assert_eq!(&frames[0].nal_units[1].body[..], &[0xaa, 0xcc]);
    }
}
