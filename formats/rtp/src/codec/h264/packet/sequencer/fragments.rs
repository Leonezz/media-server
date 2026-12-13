use crate::{
    codec::h264::{
        errors::RtpH264Error, fragmented::FragmentedUnit, packet::sequencer::RtpH264BufferItem,
    },
    header::RtpHeader,
};
use codec_h264::nalu::NalUnit;
use tokio_util::bytes::{BufMut, BytesMut};
use utils::traits::buffer::GenericFragmentComposer;
use wire_codec::WireDecode;

pub struct FragmentItem {
    fragment: BytesMut,
    timestamp: u32,
    ssrc: u32,
    next_seq: u16,
    don: Option<u16>,
}
pub struct RtpH264FragmentsBuffer {
    current: Option<FragmentItem>,
    fragment_buffer_capacity: usize,
}

impl RtpH264FragmentsBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            current: None,
            fragment_buffer_capacity: capacity,
        }
    }
}

pub struct RtpH264FragmentsBufferItem {
    pub rtp_header: RtpHeader,
    pub fragment: FragmentedUnit,
}

impl GenericFragmentComposer for RtpH264FragmentsBuffer {
    type In = RtpH264FragmentsBufferItem;
    type Out = RtpH264BufferItem;
    type Error = RtpH264Error;
    fn enqueue(&mut self, item: Self::In) -> Result<Option<Self::Out>, Self::Error> {
        let (indicator, fu_header, don, payload) = match item.fragment {
            FragmentedUnit::FuA(packet) => {
                (packet.indicator, packet.fu_header, None, packet.payload)
            }
            FragmentedUnit::FuB(packet) => (
                packet.indicator,
                packet.fu_header,
                Some(packet.decode_order_number),
                packet.payload,
            ),
        };
        // RFC 6184 requires consecutive FU packets. Multiple unfinished timestamps
        // cannot be valid and must not retain a map of stale allocations.
        let header = item.rtp_header;
        let nal_header = (indicator.nal_ref_idc << 5) | fu_header.nalu_type;
        let previous = self.current.take();
        let mut state = if fu_header.start_bit {
            let mut fragment = BytesMut::new();
            fragment.put_u8(nal_header);
            FragmentItem {
                fragment,
                don,
                timestamp: header.timestamp,
                ssrc: header.ssrc,
                next_seq: header.sequence_number,
            }
        } else {
            previous
                .filter(|old| {
                    old.timestamp == header.timestamp
                        && old.ssrc == header.ssrc
                        && old.next_seq == header.sequence_number
                        && old.fragment[0] == nal_header
                })
                .ok_or_else(|| {
                    RtpH264Error::SequenceFUPacketsFailed(
                        "missing or discontinuous H.264 FU".into(),
                    )
                })?
        };
        if state.fragment.len().saturating_add(payload.len()) > self.fragment_buffer_capacity {
            return Err(RtpH264Error::SequenceFUPacketsFailed(
                "H.264 FU exceeds reassembly capacity".into(),
            ));
        }
        state.fragment.extend_from_slice(&payload);
        state.next_seq = header.sequence_number.wrapping_add(1);
        if fu_header.end_bit {
            let nalu = NalUnit::decode_exact(state.fragment.freeze())?;
            return Ok(Some(RtpH264BufferItem::new(
                vec![nalu],
                header,
                state.don,
                None,
                None,
                None,
            )));
        }
        self.current = Some(state);
        Ok(None)
    }
}
