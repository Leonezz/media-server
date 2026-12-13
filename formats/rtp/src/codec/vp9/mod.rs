//! RFC 9628 RTP Payload Format for VP9 Video (`VP9/90000`).

pub mod descriptor;
pub mod parameters;

use codec_vp9::{
    config::inspect_vp9_sample,
    header::{Vp9IntraFrameInfo, Vp9Profile},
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
            RtpPacketizerItem, RtpPacketizerVideoItem, RtpTrivialPacketPacketizer,
            rtp_timestamp_from_pts_ns,
        },
        sequencer::{
            RtpBufferItem, RtpBufferVideoItem, RtpBufferedSequencer, RtpTrivialSequencer,
            drain_ordered,
        },
    },
    payload_types::rtp_payload_type::VP9_VIDEO,
};

pub use descriptor::{
    Vp9LayerHeader, Vp9PDiff, Vp9PDiffList, Vp9PayloadDescriptor, Vp9PictureGroupEntry,
    Vp9PictureId, Vp9ReferenceMode, Vp9ScalabilityStructure, Vp9SpatialResolution,
};
pub use parameters::RtpVp9Fmtp;

pub const VP9_RTP_CLOCK_RATE: u64 = 90_000;
const MAX_DESCRIPTOR_LENGTH: usize = 4;

/// Reassembled VP9 frame output by [`RtpVp9Sequencer`].
#[derive(Debug, Clone)]
pub struct RtpVp9BufferItem {
    pub rtp_header: RtpHeader,
    pub descriptor: Vp9PayloadDescriptor,
    pub frame: Bytes,
    pub is_keyframe: bool,
    pub profile: Vp9Profile,
    pub intra_info: Option<Vp9IntraFrameInfo>,
}

/// RFC 9628 §4.3 VP9 RTP packetizer with 15-bit `PictureID` tracking.
#[derive(Debug, Clone)]
pub struct RtpVp9Packetizer {
    header: RtpHeader,
    mtu: usize,
    next_picture_id: u16,
    origin_ns: Option<u64>,
    base_rtp_ts: u32,
    frame_timestamp_ns: u64,
    pending_packets: Vec<RtpTrivialPacket>,
}

impl RtpVp9Packetizer {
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
            next_picture_id: random_u16() & 0x7FFF,
            origin_ns: None,
            base_rtp_ts,
            frame_timestamp_ns: 0,
            pending_packets: Vec::new(),
        }
    }

    pub fn with_mtu_and_ssrc(mtu: usize, ssrc: u32) -> Self {
        Self::new(
            mtu,
            ssrc,
            VP9_VIDEO.try_into().expect("static RTP payload type"),
        )
    }
}

impl RtpTrivialPacketPacketizer for RtpVp9Packetizer {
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
        VP9_RTP_CLOCK_RATE
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError> {
        let frames = match item {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vp9(vp9)) => vp9.frames,
            other => {
                return Err(RtpError::Vp9PacketizationFailed(format!(
                    "expected vp9 video item, got {:?}",
                    other
                )));
            }
        };

        let max_slice_len =
            (self.mtu & !3).saturating_sub(self.header.encoded_len() + MAX_DESCRIPTOR_LENGTH);
        if max_slice_len == 0 {
            return Err(RtpError::MTUTooSmall(self.mtu));
        }

        let base_wc = self.origin_ns.unwrap_or(self.frame_timestamp_ns);
        let rtp_ts = rtp_timestamp_from_pts_ns(
            self.frame_timestamp_ns,
            base_wc,
            u64::from(self.base_rtp_ts),
            VP9_RTP_CLOCK_RATE,
        );

        for frame in frames {
            if frame.is_empty() {
                continue;
            }
            let is_key = inspect_vp9_sample(&frame).is_ok_and(|h| h.is_keyframe());
            let picture_id = Vp9PictureId::from_15bit_masked(self.next_picture_id);
            self.next_picture_id = (self.next_picture_id.wrapping_add(1)) & 0x7FFF;

            let total_len = frame.len();
            let mut offset = 0usize;
            while offset < total_len {
                let end = (offset + max_slice_len).min(total_len);
                let is_first = offset == 0;
                let is_last = end == total_len;

                let desc = Vp9PayloadDescriptor {
                    picture_id: Some(picture_id),
                    reference_mode: Vp9ReferenceMode::NonFlexible {
                        inter_picture_predicted: !is_key,
                        layer: None,
                    },
                    start_of_frame: is_first,
                    end_of_frame: is_last,
                    scalability_structure: None,
                    non_reference_for_upper_spatial: false,
                };

                let mut payload = BytesMut::with_capacity(desc.encoded_len() + (end - offset));
                {
                    let mut writer = ByteWriter::new(&mut payload);
                    desc.encode(&mut writer)?;
                    writer.write_slice(&frame[offset..end]);
                }

                let mut hdr = self.header.clone();
                hdr.timestamp = rtp_ts;
                hdr.marker = is_last;
                self.header.sequence_number = self.header.sequence_number.wrapping_add(1);
                self.pending_packets
                    .push(RtpTrivialPacket::new(hdr, payload.freeze()));

                offset = end;
            }
        }

        Ok(())
    }

    fn build(&mut self) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        Ok(std::mem::take(&mut self.pending_packets))
    }
}

#[derive(Debug)]
struct InFlightVp9Frame {
    first_header: RtpHeader,
    first_descriptor: Vp9PayloadDescriptor,
    expected_next_seq: u16,
    buf: BytesMut,
}

/// RFC 9628 §4.4 VP9 RTP depacketizer & frame reassembler.
#[derive(Debug)]
pub struct RtpVp9Sequencer {
    pkt_sequencer: RtpTrivialSequencer,
    in_flight: Option<InFlightVp9Frame>,
    budget: crate::packet::sequencer::ReassemblyBudget,
    ready: Vec<RtpBufferItem>,
}

impl RtpVp9Sequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        Self {
            pkt_sequencer: RtpTrivialSequencer::new(capacity, initial_buffer_packets),
            in_flight: None,
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_realtime(capacity: usize) -> Self {
        Self {
            pkt_sequencer: RtpTrivialSequencer::new_realtime(capacity),
            in_flight: None,
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    pub fn new_passthru() -> Self {
        Self {
            pkt_sequencer: RtpTrivialSequencer::new_passthru(),
            in_flight: None,
            budget: Default::default(),
            ready: Vec::new(),
        }
    }

    fn process_ordered_packet(&mut self, pkt: RtpTrivialPacket) -> Result<(), RtpError> {
        self.budget.admit(&pkt)?;
        if pkt.payload.is_empty() {
            return Ok(());
        }
        let mut reader = ByteReader::from_bytes(pkt.payload);
        let desc = Vp9PayloadDescriptor::decode(&mut reader)?;
        let vp9_slice = reader.read_remaining_bytes();
        if vp9_slice.is_empty() {
            return Err(RtpError::EmptyPayload);
        }

        let ends_frame = desc.end_of_frame || pkt.header.marker;

        if desc.start_of_frame && ends_frame {
            self.in_flight = None;
            return self.emit_complete_frame(pkt.header, desc, vp9_slice);
        }

        if desc.start_of_frame {
            let mut buf = BytesMut::with_capacity(vp9_slice.len() * 2);
            buf.extend_from_slice(&vp9_slice);
            self.in_flight = Some(InFlightVp9Frame {
                expected_next_seq: pkt.header.sequence_number.wrapping_add(1),
                first_header: pkt.header,
                first_descriptor: desc,
                buf,
            });
            return Ok(());
        }

        let Some(mut state) = self.in_flight.take() else {
            return Ok(());
        };

        if pkt.header.sequence_number != state.expected_next_seq
            || pkt.header.timestamp != state.first_header.timestamp
            || pkt.header.ssrc != state.first_header.ssrc
        {
            return Ok(());
        }

        state.buf.extend_from_slice(&vp9_slice);
        state.expected_next_seq = pkt.header.sequence_number.wrapping_add(1);

        if ends_frame {
            let mut hdr = state.first_header;
            hdr.marker = pkt.header.marker;
            self.emit_complete_frame(hdr, state.first_descriptor, state.buf.freeze())?;
        } else {
            self.in_flight = Some(state);
        }

        Ok(())
    }

    fn emit_complete_frame(
        &mut self,
        rtp_header: RtpHeader,
        descriptor: Vp9PayloadDescriptor,
        frame: Bytes,
    ) -> Result<(), RtpError> {
        let parsed_hdr = inspect_vp9_sample(&frame)
            .map_err(|error| RtpError::Vp9SequenceFailed(error.to_string()))?;
        let is_keyframe = parsed_hdr.is_keyframe();
        let profile = parsed_hdr.profile;
        let intra_info = parsed_hdr.intra_info().copied();
        self.ready
            .push(RtpBufferItem::Video(RtpBufferVideoItem::Vp9(
                RtpVp9BufferItem {
                    rtp_header,
                    descriptor,
                    frame,
                    is_keyframe,
                    profile,
                    intra_info,
                },
            )));
        Ok(())
    }
}

impl RtpBufferedSequencer for RtpVp9Sequencer {
    fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        let queued = self.pkt_sequencer.enqueue(packet);
        let drained = drain_ordered(self.pkt_sequencer.try_dump(), |pkt| {
            self.process_ordered_packet(pkt).inspect_err(|_| {
                self.in_flight = None;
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

    use codec_vp8::vpcc::VpBitDepth;
    use codec_vp9::header::{
        Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
    };

    use super::*;
    use crate::packet::packetizer::RtpTrivialPacketizerVp9Item;

    #[test]
    fn test_rfc9628_vp9_descriptor_flexible_and_scalability_structure_roundtrip() {
        let desc = Vp9PayloadDescriptor {
            picture_id: Some(Vp9PictureId::try_fifteen_bit(0x1234).unwrap()),
            reference_mode: Vp9ReferenceMode::Flexible {
                layer: Some(Vp9LayerHeader::try_new(1, true, 0, false).unwrap()),
                p_diffs: Vp9PDiffList::try_from_u8_slice(&[1, 2]).unwrap(),
            },
            start_of_frame: true,
            end_of_frame: false,
            scalability_structure: Some(
                Vp9ScalabilityStructure::try_new(
                    1,
                    Some(vec![
                        Vp9SpatialResolution::try_from((640u16, 360u16)).unwrap(),
                        Vp9SpatialResolution::try_from((1280u16, 720u16)).unwrap(),
                    ]),
                    Some(vec![
                        Vp9PictureGroupEntry::try_new(
                            0,
                            true,
                            Vp9PDiffList::try_from([1u8]).unwrap(),
                        )
                        .unwrap(),
                    ]),
                )
                .unwrap(),
            ),
            non_reference_for_upper_spatial: true,
        };
        let encoded = desc.encode_to_bytes().unwrap();
        assert_eq!(encoded.len(), desc.encoded_len());
        assert_eq!(Vp9PayloadDescriptor::decode_exact(encoded).unwrap(), desc);
        for raw in 0u8..=255 {
            let lh = Vp9LayerHeader::from(raw);
            assert_eq!(u8::from(lh), raw);
        }
    }

    #[test]
    fn test_rfc9628_vp9_packetize_and_reassemble_keyframe() {
        let kf_hdr = Vp9FrameHeader {
            profile: Vp9Profile::Profile0,
            kind: Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info: Vp9IntraFrameInfo {
                    color_config: Vp9ColorConfig {
                        bit_depth: VpBitDepth::Bit8,
                        color_space: Vp9ColorSpace::Bt709,
                        color_range: Vp9ColorRange::StudioSwing,
                        subsampling_x: true,
                        subsampling_y: true,
                    },
                    width: NonZeroU32::new(1920).unwrap(),
                    height: NonZeroU32::new(1080).unwrap(),
                    render_width: NonZeroU32::new(1920).unwrap(),
                    render_height: NonZeroU32::new(1080).unwrap(),
                },
            },
        };
        let tail: Vec<u8> = (0..500u16).map(|i| (i & 0xFF) as u8).collect();
        let kf_bytes = Bytes::from(kf_hdr.encode_prefix_with_tail(&tail).unwrap());

        let mut packetizer = RtpVp9Packetizer::new(200, 0x9988_7766, 100u8.try_into().unwrap());
        packetizer.set_frame_timestamp_ns(500);
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vp9(
                RtpTrivialPacketizerVp9Item {
                    frames: vec![kf_bytes.clone()],
                },
            )))
            .unwrap();
        let pkts = packetizer.build().unwrap();
        assert!(pkts.len() >= 3);

        let mut seq = RtpVp9Sequencer::new_realtime(64);
        for pkt in pkts {
            seq.enqueue(pkt).unwrap();
        }
        let items = seq.try_dump();
        assert_eq!(items.len(), 1);
        let RtpBufferItem::Video(RtpBufferVideoItem::Vp9(ref vp9_item)) = items[0] else {
            panic!("expected Vp9 buffer item");
        };
        assert!(vp9_item.is_keyframe);
        assert_eq!(vp9_item.frame, kf_bytes);
        assert_eq!(vp9_item.intra_info.unwrap().width.get(), 1920);
    }

    #[test]
    fn test_rfc9628_vp9_fmtp_parse_and_display() {
        let fmtp: RtpVp9Fmtp = "profile-id=2;max-fr=60;max-fs=8160".parse().unwrap();
        assert_eq!(fmtp.profile_id, Some(Vp9Profile::Profile2));
        assert_eq!(fmtp.to_string().parse::<RtpVp9Fmtp>().unwrap(), fmtp);
        assert!("profile-id=4".parse::<RtpVp9Fmtp>().is_err());

        let bad = <RtpVp9Fmtp as wire_codec::TextInspect>::inspect_text("profile-id=9");
        assert!(bad.parsed.is_err());
        let bad_node = bad.tree.find_by_path("profile_id").unwrap();
        assert_eq!(bad_node.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(bad.tree.diagnostics[0].node_id, bad_node.id);
    }
}
