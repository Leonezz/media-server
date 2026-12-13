//! RFC 7741 RTP Payload Format for VP8 Video (`VP8/90000`).

pub mod descriptor;
pub mod parameters;

use codec_vp8::frame::{Vp8FrameHeader, Vp8KeyFrameHeader};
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
    payload_types::rtp_payload_type::VP8_VIDEO,
};

pub use descriptor::{
    PictureId7, PictureId15, Vp8KeyIndex, Vp8PartitionIndex, Vp8PayloadDescriptor, Vp8PictureId,
    Vp8TemporalKeyField, Vp8TemporalLayerIndex,
};
pub use parameters::RtpVp8Fmtp;

pub const VP8_RTP_CLOCK_RATE: u64 = 90_000;
const MAX_DESCRIPTOR_LENGTH: usize = 4;

/// Reassembled VP8 frame output by [`RtpVp8Sequencer`].
#[derive(Debug, Clone)]
pub struct RtpVp8BufferItem {
    pub rtp_header: RtpHeader,
    pub descriptor: Vp8PayloadDescriptor,
    pub frame: Bytes,
    pub is_keyframe: bool,
    pub keyframe_header: Option<Vp8KeyFrameHeader>,
}

/// RFC 7741 §4.4 VP8 RTP packetizer with 15-bit `PictureID` tracking.
#[derive(Debug, Clone)]
pub struct RtpVp8Packetizer {
    header: RtpHeader,
    mtu: usize,
    next_picture_id: u16,
    origin_ns: Option<u64>,
    base_rtp_ts: u32,
    frame_timestamp_ns: u64,
    pending_packets: Vec<RtpTrivialPacket>,
}

impl RtpVp8Packetizer {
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
            VP8_VIDEO.try_into().expect("static RTP payload type"),
        )
    }
}

impl RtpTrivialPacketPacketizer for RtpVp8Packetizer {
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
        VP8_RTP_CLOCK_RATE
    }

    fn rtp_header(&self) -> &RtpHeader {
        &self.header
    }

    fn packetize(&mut self, item: RtpPacketizerItem) -> Result<(), RtpError> {
        let frames = match item {
            RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vp8(vp8)) => vp8.frames,
            other => {
                return Err(RtpError::Vp8PacketizationFailed(format!(
                    "expected vp8 video item, got {:?}",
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
            VP8_RTP_CLOCK_RATE,
        );

        for frame in frames {
            if frame.is_empty() {
                continue;
            }
            let non_reference =
                Vp8FrameHeader::inspect(&frame).is_ok_and(|h| !h.is_keyframe() && !h.show_frame);
            let picture_id = Vp8PictureId::from_15bit_masked(self.next_picture_id);
            self.next_picture_id = (self.next_picture_id.wrapping_add(1)) & 0x7FFF;

            let total_len = frame.len();
            let mut offset = 0usize;
            while offset < total_len {
                let end = (offset + max_slice_len).min(total_len);
                let is_first = offset == 0;
                let is_last = end == total_len;

                let desc = Vp8PayloadDescriptor {
                    non_reference,
                    start_of_partition: is_first,
                    partition_index: Vp8PartitionIndex::P0,
                    picture_id: Some(picture_id),
                    tl0_pic_idx: None,
                    temporal_key: None,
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
struct InFlightVp8Frame {
    first_header: RtpHeader,
    first_descriptor: Vp8PayloadDescriptor,
    expected_next_seq: u16,
    buf: BytesMut,
}

/// RFC 7741 §4.5 VP8 RTP depacketizer & frame reassembler.
#[derive(Debug)]
pub struct RtpVp8Sequencer {
    pkt_sequencer: RtpTrivialSequencer,
    in_flight: Option<InFlightVp8Frame>,
    budget: crate::packet::sequencer::ReassemblyBudget,
    ready: Vec<RtpBufferItem>,
}

impl RtpVp8Sequencer {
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
            // Pure RTP padding probe packet (e.g. WebRTC BWE padding)
            return Ok(());
        }
        let mut reader = ByteReader::from_bytes(pkt.payload);
        let desc = Vp8PayloadDescriptor::decode(&mut reader)?;
        let vp8_slice = reader.read_remaining_bytes();
        if vp8_slice.is_empty() {
            return Err(RtpError::EmptyPayload);
        }

        // Zero-copy fast path: single-packet VP8 frame (`S=1, PID=0` and `M=1`)
        if desc.is_start_of_frame() && pkt.header.marker {
            self.in_flight = None;
            return self.emit_complete_frame(pkt.header, desc, vp8_slice);
        }

        if desc.is_start_of_frame() {
            let mut buf = BytesMut::with_capacity(vp8_slice.len() * 2);
            buf.extend_from_slice(&vp8_slice);
            self.in_flight = Some(InFlightVp8Frame {
                expected_next_seq: pkt.header.sequence_number.wrapping_add(1),
                first_header: pkt.header,
                first_descriptor: desc,
                buf,
            });
            return Ok(());
        }

        let Some(mut state) = self.in_flight.take() else {
            // Mid-frame continuation arrived without its `S=1, PID=0` start packet; drop until next frame start.
            return Ok(());
        };

        if pkt.header.sequence_number != state.expected_next_seq
            || pkt.header.timestamp != state.first_header.timestamp
            || pkt.header.ssrc != state.first_header.ssrc
        {
            // Packet loss or timestamp discontinuity mid-frame; discard partial corrupted frame.
            return Ok(());
        }

        state.buf.extend_from_slice(&vp8_slice);
        state.expected_next_seq = pkt.header.sequence_number.wrapping_add(1);

        if pkt.header.marker {
            let mut hdr = state.first_header;
            hdr.marker = true;
            self.emit_complete_frame(hdr, state.first_descriptor, state.buf.freeze())?;
        } else {
            self.in_flight = Some(state);
        }

        Ok(())
    }

    fn emit_complete_frame(
        &mut self,
        rtp_header: RtpHeader,
        descriptor: Vp8PayloadDescriptor,
        frame: Bytes,
    ) -> Result<(), RtpError> {
        let parsed_hdr = Vp8FrameHeader::inspect(&frame)
            .map_err(|error| RtpError::Vp8SequenceFailed(error.to_string()))?;
        let is_keyframe = parsed_hdr.is_keyframe();
        let keyframe_header = parsed_hdr.keyframe().copied();
        self.ready
            .push(RtpBufferItem::Video(RtpBufferVideoItem::Vp8(
                RtpVp8BufferItem {
                    rtp_header,
                    descriptor,
                    frame,
                    is_keyframe,
                    keyframe_header,
                },
            )));
        Ok(())
    }
}

impl RtpBufferedSequencer for RtpVp8Sequencer {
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
    use codec_vp8::frame::{
        Vp8Dimension, Vp8Frame, Vp8FrameKind, Vp8Partition0Size, Vp8UpscaleFactor, Vp8Version,
    };

    use super::*;
    use crate::packet::packetizer::RtpTrivialPacketizerVp8Item;

    #[test]
    fn buffered_release_consumes_valid_frames_after_a_bad_descriptor() {
        let mut seq = RtpVp8Sequencer::new(16, 2);
        let packet = |sequence, payload| {
            let header = RtpHeaderBuilder::new(Default::default())
                .sequence_number(sequence)
                .timestamp(u32::from(sequence))
                .marker(true)
                .build();
            RtpTrivialPacket::new(header, Bytes::from_static(payload))
        };
        seq.enqueue(packet(5, &[0x80])).unwrap();
        assert!(seq.try_dump().is_empty());
        assert!(seq.enqueue(packet(6, &[0x10, 0x31, 0, 0, 0x55])).is_err());
        let ready = seq.try_dump();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].get_sequence_number(), 6);
        assert!(seq.try_dump().is_empty());
    }

    #[test]
    fn mtu_counts_csrcs_extensions_and_padding() {
        use crate::header::RtpHeaderExtension;
        let mut p = RtpVp8Packetizer::with_mtu_and_ssrc(51, 42);
        let hdr = RtpHeaderBuilder::new(Default::default())
            .ssrc(42)
            .csrc(888)
            .unwrap()
            .extension(RtpHeaderExtension::try_new(0xbede, Bytes::from_static(&[0; 8])).unwrap())
            .build();
        p.set_rtp_header(hdr);
        p.set_frame_timestamp_ns(0);
        p.packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vp8(
            RtpTrivialPacketizerVp8Item {
                frames: vec![Bytes::from(vec![1; 47])],
            },
        )))
        .unwrap();
        let packets = p.build().unwrap();
        assert!(packets.len() > 1);
        for pkt in packets {
            assert!(pkt.encode_to_bytes().unwrap().len() <= 51);
        }
    }

    #[test]
    fn test_rfc7741_vp8_descriptor_all_extensions_roundtrip() {
        let desc = Vp8PayloadDescriptor {
            non_reference: true,
            start_of_partition: true,
            partition_index: Vp8PartitionIndex::try_from(2u8).unwrap(),
            picture_id: Some(Vp8PictureId::from(
                PictureId15::try_from(0x3456u16).unwrap(),
            )),
            tl0_pic_idx: Some(0x9A),
            temporal_key: Some(Vp8TemporalKeyField::from((
                Vp8TemporalLayerIndex::try_new(2, true).unwrap(),
                Vp8KeyIndex::try_from(19u8).unwrap(),
            ))),
        };
        let encoded = desc.encode_to_bytes().unwrap();
        assert_eq!(encoded.len(), 6);
        assert_eq!(Vp8PayloadDescriptor::decode_exact(encoded).unwrap(), desc);
    }

    #[test]
    fn test_rfc7741_vp8_multi_packet_fragmentation_and_reassembly_with_loss_guard() {
        let kf_hdr = Vp8FrameHeader {
            version: Vp8Version::BicubicNormalLoop,
            show_frame: true,
            first_partition_size: Vp8Partition0Size::try_new(16).unwrap(),
            kind: Vp8FrameKind::Key(Vp8KeyFrameHeader {
                width: Vp8Dimension::try_new("width", 1920).unwrap(),
                horizontal_scale: Vp8UpscaleFactor::None,
                height: Vp8Dimension::try_new("height", 1080).unwrap(),
                vertical_scale: Vp8UpscaleFactor::None,
                color_space: None,
                clamping: None,
            }),
        };
        let payload = Bytes::from((0..650u16).map(|i| (i & 0xFF) as u8).collect::<Vec<u8>>());
        let kf_bytes = Vp8Frame::new(kf_hdr, payload)
            .unwrap()
            .encode_to_bytes()
            .unwrap();

        let mut packetizer = RtpVp8Packetizer::new(240, 0x1122_3344, 98u8.try_into().unwrap());
        packetizer.set_frame_timestamp_ns(1000);
        packetizer
            .packetize(RtpPacketizerItem::Video(RtpPacketizerVideoItem::Vp8(
                RtpTrivialPacketizerVp8Item {
                    frames: vec![kf_bytes.clone()],
                },
            )))
            .unwrap();
        let pkts = packetizer.build().unwrap();
        assert!(pkts.len() >= 3);
        assert!(!pkts[0].header.marker);
        assert!(pkts.last().unwrap().header.marker);

        let mut seq = RtpVp8Sequencer::new_realtime(64);
        for pkt in pkts {
            seq.enqueue(pkt).unwrap();
        }
        let items = seq.try_dump();
        assert_eq!(items.len(), 1);
        let RtpBufferItem::Video(RtpBufferVideoItem::Vp8(ref vp8_item)) = items[0] else {
            panic!("expected Vp8 buffer item");
        };
        assert!(vp8_item.is_keyframe);
        assert_eq!(vp8_item.frame, kf_bytes);
        assert_eq!(
            vp8_item.keyframe_header.unwrap().display_dimensions(),
            (1920, 1080)
        );
    }

    #[test]
    fn test_rfc7741_vp8_fmtp_parse_and_display() {
        let fmtp: RtpVp8Fmtp = "max-fr=30;max-fs=3600;unknown=1".parse().unwrap();
        assert_eq!(fmtp.max_fr.unwrap().get(), 30);
        assert_eq!(fmtp.max_fs.unwrap().get(), 3600);
        assert_eq!(fmtp.max_luma_pixels(), Some(3600 * 256));
        assert_eq!(fmtp.to_string().parse::<RtpVp8Fmtp>().unwrap(), fmtp);
        assert!("max-fr=0".parse::<RtpVp8Fmtp>().is_err());
    }
}
