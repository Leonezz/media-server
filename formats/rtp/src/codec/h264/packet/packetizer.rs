use crate::codec::h264::aggregation::{AggregatedHeader, AggregatedPayload};
use crate::codec::h264::errors::{RtpH264Error, RtpH264Result};
use crate::codec::h264::fragmented::FuIndicator;
use crate::codec::h264::packet::{AvcParameters, RtpH264Packet};
use crate::codec::h264::paramters::packetization_mode::PacketizationMode;
use crate::errors::RtpError;
use crate::header::RtpHeaderBuilder;
use crate::packet::RtpTrivialPacket;
use crate::packet::packetizer::{RtpTrivialPacketPacketizer, rtp_timestamp_from_pts_ns};
use crate::payload_types::rtp_payload_type::{get_video_rtp_payload_type, video_get_rtp_clockrate};
use crate::{
    codec::h264::{
        RtpH264NalUnit,
        aggregation::{AggregationNalUnits, AggregationPacketType, stap::StapAFormat},
        fragmented::{FUAPacket, FUHeader, FragmentationUnitPacketType, FragmentedUnit},
        single_nalu::SingleNalUnit,
    },
    header::RtpHeader,
};
use codec_common::video::VideoCodecCommon;
use codec_h264::nalu::NalUnit;
use codec_h264::nalu_type::NALUType;
use num::ToPrimitive;
use std::cmp;
use utils::random::{random_u16, random_u32};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

const DEFAULT_MTU: usize = 1455;

#[derive(Debug)]
pub struct RtpH264PacketPacketizer {
    packetization_mode: PacketizationMode,
    header: RtpHeader,
    mtu: usize,
    nal_units: Vec<NalUnit>,
    parameters: AvcParameters,
    staged_parameters: Option<AvcParameters>,
    first_frame_timestamp: Option<u64>,
    last_frame_timestamp: Option<u64>,
    rtp_timestamp_base: u64,
    rtp_clockrate: u64,
}

impl Default for RtpH264PacketPacketizer {
    fn default() -> Self {
        Self {
            packetization_mode: PacketizationMode::SingleNalu,
            header: RtpHeaderBuilder::new(
                get_video_rtp_payload_type(VideoCodecCommon::AVC)
                    .unwrap()
                    .try_into()
                    .expect("static RTP payload type"),
            )
            .sequence_number(random_u16())
            .build(),
            mtu: DEFAULT_MTU,
            nal_units: Default::default(),
            parameters: AvcParameters::default(),
            staged_parameters: None,
            first_frame_timestamp: None,
            last_frame_timestamp: None,
            rtp_clockrate: video_get_rtp_clockrate(VideoCodecCommon::AVC).unwrap(),
            rtp_timestamp_base: random_u32().to_u64().unwrap(),
        }
    }
}

impl RtpH264PacketPacketizer {
    pub fn new(mtu: usize, mode: PacketizationMode, ssrc: u32) -> Self {
        let mut default = Self::default();
        default.header.ssrc = ssrc;
        Self {
            packetization_mode: mode,
            mtu,
            rtp_clockrate: video_get_rtp_clockrate(VideoCodecCommon::AVC).unwrap(),
            ..default
        }
    }

    pub fn packetization_mode(&mut self, mode: PacketizationMode) -> RtpH264Result<&mut Self> {
        if mode == PacketizationMode::Interleaved {
            return Err(RtpH264Error::UnsupportedPacketizationMode(mode));
        }
        self.packetization_mode = mode;
        Ok(self)
    }

    pub fn mtu(&mut self, mtu: usize) -> &mut Self {
        self.mtu = mtu;
        self
    }

    fn add_units(&mut self, mut units: Vec<NalUnit>) -> Result<(), RtpError> {
        let current = self.staged_parameters.as_ref().unwrap_or(&self.parameters);
        if !current.sets.needs_update(&units) {
            self.nal_units.extend(units);
            return Ok(());
        }
        let is_parameter =
            |n: &NalUnit| matches!(n.header.nal_unit_type, NALUType::SPS | NALUType::PPS);
        let mut staged = if units.iter().all(is_parameter)
            && units
                .iter()
                .any(|n| n.header.nal_unit_type == NALUType::SPS)
            && units
                .iter()
                .any(|n| n.header.nal_unit_type == NALUType::PPS)
        {
            // An explicit complete configuration replaces the previous declaration.
            AvcParameters::default()
        } else {
            current.clone()
        };
        staged
            .update(&units)
            .ctx(RtpError::H264PacketizationFailed, |e| {
                frame!("rtp.h264_parameters", nalus = units.len()).with_reason(e.diagnostic())
            })?;
        units.retain(|n| !is_parameter(n));
        if self.nal_units.is_empty() && units.is_empty() {
            self.parameters = staged;
        } else {
            self.staged_parameters = Some(staged);
            self.nal_units.extend(units);
        }
        Ok(())
    }

    fn packetize_sps_pps(&self) -> RtpH264Result<Vec<RtpH264NalUnit>> {
        let parameters = self.staged_parameters.as_ref().unwrap_or(&self.parameters);
        let Some(active) = &parameters.active else {
            return Ok(Vec::new());
        };
        let sets = active.prefix.iter();
        if !matches!(self.packetization_mode, PacketizationMode::SingleNalu)
            && let Ok(res) = self.packetize_aggregated_nalu(sets.clone().cloned().collect())
        {
            return Ok(vec![res]);
        }

        let mut result = vec![];
        for item in sets.cloned() {
            if let Ok(res) = self.packetize_single_nalu(item.clone()) {
                result.push(res);
            } else if matches!(self.packetization_mode, PacketizationMode::SingleNalu) {
                return Err(RtpH264Error::ParameterSetTooLarge {
                    bytes: item.encoded_len(),
                    mtu: self.mtu,
                });
            } else {
                result.extend(self.packetize_fragmented_nalu(item)?);
            }
        }
        Ok(result)
    }

    fn packetize_fragmented_nalu(&self, nalu: NalUnit) -> RtpH264Result<Vec<RtpH264NalUnit>> {
        let max_fragment_size = (self.mtu & !3) as isize - 2 - self.header.encoded_len() as isize; // indicator + fu_header

        if max_fragment_size <= 0 {
            return Err(RtpH264Error::InvalidMTU(self.mtu));
        }

        let max_frag = max_fragment_size as usize;
        let body_len = nalu.body.len();
        let mut result = Vec::with_capacity(body_len.div_ceil(max_frag));
        let mut offset = 0usize;
        let mut start_fragment = true;
        while offset < body_len {
            let end = (offset + max_frag).min(body_len);
            let fragment_payload = nalu.body.slice(offset..end);
            offset = end;
            let is_end = offset == body_len;
            result.push(RtpH264NalUnit::Fragmented(FragmentedUnit::FuA(FUAPacket {
                indicator: FuIndicator {
                    forbidden_zero_bit: false,
                    nal_ref_idc: nalu.header.nal_ref_idc,
                    fu_type: FragmentationUnitPacketType::FUA,
                },
                fu_header: FUHeader {
                    start_bit: start_fragment,
                    end_bit: is_end,
                    reserved_bit: false,
                    nalu_type: nalu.header.nal_unit_type.into(),
                },
                payload: fragment_payload,
            })));

            start_fragment = false;
        }
        Ok(result)
    }

    fn packetize_single_nalu(&self, nalu: NalUnit) -> RtpH264Result<RtpH264NalUnit> {
        if self.single_nalu_check_mtu_with_length(&nalu) {
            return Ok(RtpH264NalUnit::SingleNalu(SingleNalUnit(nalu)));
        }

        Err(RtpH264Error::InvalidMTU(self.mtu))
    }

    fn single_nalu_check_mtu_with_length(&self, nalu: &NalUnit) -> bool {
        nalu.encoded_len() + self.header.encoded_len() <= (self.mtu & !3)
    }

    fn aggreated_check_mtu_with_length(&self, nalu_total_size: usize, nalu_cnt: usize) -> bool {
        nalu_total_size
            + self.header.encoded_len()
            + 1 // stap-a nal hdr
            + nalu_cnt * 2
            <= (self.mtu & !3)
    }

    fn aggreated_check_mtu(&self, nalus: &[NalUnit]) -> bool {
        let nalu_bytes_length = nalus.iter().map(|item| item.encoded_len()).sum();
        self.aggreated_check_mtu_with_length(nalu_bytes_length, nalus.len())
    }

    fn packetize_aggregated_nalu(&self, nalus: Vec<NalUnit>) -> RtpH264Result<RtpH264NalUnit> {
        if !self.aggreated_check_mtu(&nalus) {
            return Err(RtpH264Error::InvalidMTU(self.mtu));
        }

        let nal_ref_idc = nalus
            .iter()
            .fold(0, |prev, item| cmp::max(prev, item.header.nal_ref_idc));
        Ok(RtpH264NalUnit::Aggregated(AggregationNalUnits {
            header: AggregatedHeader {
                forbidden_zero_bit: false,
                nal_ref_idc,
                aggregate_type: AggregationPacketType::STAPA,
            },
            payload: AggregatedPayload::StapA(StapAFormat { nal_units: nalus }),
        }))
    }

    fn packetize_non_interleaved(&self) -> RtpH264Result<Vec<RtpH264NalUnit>> {
        if self.nal_units.is_empty() {
            return Ok(vec![]);
        }
        let mut result = vec![];
        let has_idr = self
            .nal_units
            .iter()
            .any(|n| matches!(n.header.nal_unit_type, NALUType::IDRSlice));
        if has_idr {
            result.extend(self.packetize_sps_pps()?);
        }

        let mut fragments = vec![];
        let (mut start_idx, mut total_size) = (0, 0);
        let nalus = &self.nal_units;
        for (idx, nalu) in nalus.iter().enumerate() {
            let nalu_size = nalu.encoded_len();

            // Check if this NALU fits if we add it
            let nalu_cnt = idx - start_idx + 1;
            if self.aggreated_check_mtu_with_length(total_size + nalu_size, nalu_cnt) {
                total_size += nalu_size;
                continue;
            }

            // Current NALU doesn't fit -> emit previous group if non-empty
            if idx > start_idx {
                fragments.push((start_idx, idx - start_idx));
            }

            // Now handle current NALU individually
            if self.aggreated_check_mtu_with_length(nalu_size, 1) {
                // Start a new group with this NALU
                start_idx = idx;
                total_size = nalu_size;
            } else {
                // Too big -> FU-A fragmentation
                fragments.push((idx, 1));
                start_idx = idx + 1;
                total_size = 0;
            }
        }
        if start_idx < nalus.len() {
            fragments.push((start_idx, nalus.len() - start_idx));
        }

        for (start, len) in fragments {
            let mut nalus_slice: Vec<NalUnit> = nalus[start..start + len].to_vec();
            if nalus_slice.len() == 1 {
                let nalu = nalus_slice.remove(0);
                if self.single_nalu_check_mtu_with_length(&nalu) {
                    result.push(self.packetize_single_nalu(nalu)?);
                } else {
                    result.extend(self.packetize_fragmented_nalu(nalu)?);
                }
            } else {
                result.push(self.packetize_aggregated_nalu(nalus_slice)?);
            }
        }

        Ok(result)
    }

    fn make_packets(&self) -> RtpH264Result<Vec<RtpH264NalUnit>> {
        let mut result = vec![];
        match self.packetization_mode {
            PacketizationMode::SingleNalu => {
                let has_idr = self
                    .nal_units
                    .iter()
                    .any(|n| matches!(n.header.nal_unit_type, NALUType::IDRSlice));
                if has_idr {
                    result.extend(self.packetize_sps_pps()?);
                }
                for nalu in self.nal_units.iter().cloned() {
                    result.push(self.packetize_single_nalu(nalu)?);
                }
            }
            PacketizationMode::NonInterleaved => {
                result.extend(self.packetize_non_interleaved()?);
            }
            // it is not reasonable to support interleaved packetization mode for a media server
            PacketizationMode::Interleaved => {
                return Err(RtpH264Error::UnsupportedPacketizationMode(
                    self.packetization_mode,
                ));
            }
        };
        Ok(result)
    }
}

impl RtpTrivialPacketPacketizer for RtpH264PacketPacketizer {
    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let Some(last) = self.last_frame_timestamp else {
            return Err(RtpError::MissingTimestamp { codec: "h264" });
        };
        let first = self.first_frame_timestamp.unwrap_or(last);
        let packets = self
            .make_packets()
            .ctx(RtpError::H264PacketizationFailed, |e| {
                frame!("rtp.h264_packetize", mtu = self.mtu).with_reason(e.diagnostic())
            })?;
        let packets_cnt = packets.len();

        let mut header = self.rtp_header().clone();
        header.timestamp =
            rtp_timestamp_from_pts_ns(last, first, self.rtp_timestamp_base, self.rtp_clockrate);
        let mut result = vec![];
        for (idx, item) in packets.into_iter().enumerate() {
            header.marker = idx == packets_cnt - 1;
            let trivial_packet: RtpTrivialPacket = RtpH264Packet {
                header: header.clone(),
                payload: item,
            }
            .try_into()
            .ctx(RtpError::H264PacketizationFailed, |e: &RtpH264Error| {
                frame!("rtp.h264_encode", idx).with_reason(e.diagnostic())
            })?;
            header.sequence_number = header.sequence_number.wrapping_add(1);
            result.push(trivial_packet);
        }
        if !result.is_empty() {
            self.first_frame_timestamp.get_or_insert(last);
        }
        if let Some(staged) = self.staged_parameters.take() {
            self.parameters = staged;
        }
        self.nal_units.clear();
        self.header.sequence_number = header.sequence_number;
        Ok(result)
    }

    fn packetize(
        &mut self,
        item: crate::packet::packetizer::RtpPacketizerItem,
    ) -> Result<(), RtpError> {
        match item {
            crate::packet::packetizer::RtpPacketizerItem::Video(
                crate::packet::packetizer::RtpPacketizerVideoItem::H264(h264_item),
            ) => self.add_units(h264_item.nalus),
            _ => Err(RtpError::WrongPacketizer { expected: "h264" }),
        }
    }

    fn set_rtp_header(&mut self, mut header: RtpHeader) {
        header.sequence_number = self.header.sequence_number;
        self.header = header;
    }

    fn discard_unbuilt(&mut self) {
        self.staged_parameters = None;
        self.nal_units.clear();
    }

    fn get_rtp_clockrate(&self) -> u64 {
        self.rtp_clockrate
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        if self
            .last_frame_timestamp
            .is_some_and(|previous| previous != timestamp)
        {
            self.discard_unbuilt();
        }
        self.last_frame_timestamp = Some(timestamp);
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }
}

#[test]
fn invalid_mode_and_missing_timestamp_leave_packetizer_ready_to_retry() {
    use wire_codec::WireDecode;
    let mut packetizer = RtpH264PacketPacketizer::default();
    assert!(matches!(
        packetizer.packetization_mode(PacketizationMode::Interleaved),
        Err(RtpH264Error::UnsupportedPacketizationMode(
            PacketizationMode::Interleaved
        ))
    ));
    assert_eq!(packetizer.packetization_mode, PacketizationMode::SingleNalu);
    packetizer
        .add_units(vec![NalUnit::decode_exact(&[0x61_u8, 0x80][..]).unwrap()])
        .unwrap();
    let seq = packetizer.rtp_header().sequence_number;
    assert!(matches!(
        packetizer.build(),
        Err(RtpError::MissingTimestamp { codec: "h264" })
    ));
    packetizer.set_frame_timestamp_ns(0);
    let packets = packetizer.build().unwrap();
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].header.sequence_number, seq);
}

#[test]
fn failed_h264_build_keeps_the_batch_retryable_and_does_not_start_the_clock() {
    use wire_codec::WireDecode;
    for mode in [
        PacketizationMode::SingleNalu,
        PacketizationMode::NonInterleaved,
    ] {
        let mut p = RtpH264PacketPacketizer::new(12, mode, 42);
        let unit = NalUnit::decode_exact(&[0x61_u8, 0x80][..]).unwrap();
        let sequence = p.header.sequence_number;
        p.set_frame_timestamp_ns(0);
        p.add_units(vec![unit.clone()]).unwrap();
        for _ in 0..2 {
            let error = p.build().unwrap_err();
            assert!(matches!(
                yams_diagnostics::find_source::<RtpH264Error>(&error),
                Some(RtpH264Error::InvalidMTU(12))
            ));
            assert_eq!(p.header.sequence_number, sequence);
        }
        p.set_frame_timestamp_ns(1_000_000_000);
        p.mtu(1200).add_units(vec![unit]).unwrap();
        let output = p.build().unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].header.timestamp, p.rtp_timestamp_base as u32);
        assert_eq!(output[0].header.sequence_number, sequence);
    }
}
