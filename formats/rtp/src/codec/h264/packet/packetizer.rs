use crate::codec::h264::aggregation::{AggregatedHeader, AggregatedPayload};
use crate::codec::h264::errors::{RtpH264Error, RtpH264Result};
use crate::codec::h264::fragmented::FuIndicator;
use crate::codec::h264::packet::RtpH264Packet;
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

const DEFAULT_MTU: usize = 1455;

#[derive(Debug)]
pub struct RtpH264PacketPacketizer {
    packetization_mode: PacketizationMode,
    header: RtpHeader,
    mtu: usize,
    nal_units: Vec<NalUnit>,
    sps_nalus: Vec<NalUnit>,
    pps_nalus: Vec<NalUnit>,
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
            sps_nalus: Default::default(),
            pps_nalus: Default::default(),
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

    pub fn packetization_mode(&mut self, mode: PacketizationMode) -> &mut Self {
        if mode == PacketizationMode::Interleaved {
            tracing::error!("Interleaved packetization mode is not supported");
            return self;
        }
        self.packetization_mode = mode;
        self
    }

    pub fn mtu(&mut self, mtu: usize) -> &mut Self {
        self.mtu = mtu;
        self
    }

    pub fn nalu(&mut self, nalu: NalUnit) -> &mut Self {
        self.nal_units.push(nalu);
        self
    }

    fn packetize_sps_pps(&self) -> RtpH264Result<Vec<RtpH264NalUnit>> {
        if self.sps_nalus.is_empty() || self.pps_nalus.is_empty() {
            return Ok(Vec::new());
        }
        let sets = self.sps_nalus.iter().chain(&self.pps_nalus);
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
                return Err(RtpH264Error::InvalidPacketizationMode(format!(
                    "cannot packetize nalu {:?} of size {} in single nalu mode",
                    item.header,
                    item.encoded_len()
                )));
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

    fn packetize_non_interleaved(&mut self) -> RtpH264Result<Vec<RtpH264NalUnit>> {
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
        let nalus = std::mem::take(&mut self.nal_units);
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

    fn make_packets(&mut self) -> RtpH264Result<Vec<RtpH264NalUnit>> {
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
                let nalus = std::mem::take(&mut self.nal_units);
                for nalu in nalus {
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
        self.nal_units.clear();
        Ok(result)
    }
}

impl RtpTrivialPacketPacketizer for RtpH264PacketPacketizer {
    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let packets = self
            .make_packets()
            .map_err(|e| RtpError::H264PacketizationFailed(format!("{}", e)))?;
        let packets_cnt = packets.len();

        let mut header = self.rtp_header().clone();
        header.timestamp = rtp_timestamp_from_pts_ns(
            self.last_frame_timestamp.unwrap(),
            self.first_frame_timestamp.unwrap(),
            self.rtp_timestamp_base,
            self.rtp_clockrate,
        );
        let mut result = vec![];
        for (idx, item) in packets.into_iter().enumerate() {
            header.marker = idx == packets_cnt - 1;
            let trivial_packet: RtpTrivialPacket = RtpH264Packet {
                header: header.clone(),
                payload: item,
            }
            .try_into()
            .map_err(|err| {
                RtpError::H264PacketizationFailed(format!(
                    "convert to trivial packet failed: {}",
                    err
                ))
            })?;
            header.sequence_number = header.sequence_number.wrapping_add(1);
            result.push(trivial_packet);
        }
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
            ) => {
                // A configuration update replaces each supplied kind as a set.
                let mut sps = Vec::new();
                let mut pps = Vec::new();
                for nalu in h264_item.nalus {
                    if matches!(nalu.header.nal_unit_type, NALUType::SPS) {
                        sps.push(nalu);
                    } else if matches!(nalu.header.nal_unit_type, NALUType::PPS) {
                        pps.push(nalu);
                    } else {
                        self.nal_units.push(nalu);
                    }
                }
                if !sps.is_empty() {
                    self.sps_nalus = sps;
                }
                if !pps.is_empty() {
                    self.pps_nalus = pps;
                }
                Ok(())
            }
            _ => {
                debug_assert!(false, "only h264 video item is supported");
                Err(RtpError::H264PacketizationFailed(
                    "only h264 video item is supported".to_string(),
                ))
            }
        }
    }

    fn set_rtp_header(&mut self, mut header: RtpHeader) {
        header.sequence_number = self.header.sequence_number;
        self.header = header;
    }

    fn get_rtp_clockrate(&self) -> u64 {
        self.rtp_clockrate
    }

    fn set_frame_timestamp_ns(&mut self, timestamp: u64) {
        self.last_frame_timestamp = Some(timestamp);
        if self.first_frame_timestamp.is_none() {
            self.first_frame_timestamp = Some(timestamp)
        }
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }
}
