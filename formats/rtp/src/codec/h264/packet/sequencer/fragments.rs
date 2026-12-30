use crate::{
    codec::h264::{
        errors::RtpH264Error, fragmented::FragmentedUnit, packet::sequencer::RtpH264BufferItem,
    },
    errors::{ReassemblyError, RtpError},
    header::RtpHeader,
};
use bytes::{BufMut, BytesMut};
use codec_h264::nalu::NalUnit;
use utils::traits::buffer::GenericFragmentComposer;
use wire_codec::WireDecode;

pub struct FragmentItem {
    fragment: BytesMut,
    origins: crate::packet::sequencer::PacketOrigins,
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

    pub(super) fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        if let Some(part) = self.current.as_mut()
            && part.ssrc == ssrc
            && part.next_seq == sequence
        {
            part.next_seq = sequence.wrapping_add(1);
        }
    }

    /// A new NAL cannot interrupt a fragmented NAL in the same access unit.
    /// A different source or timestamp can start cleanly after a lost FU tail.
    pub(super) fn begin_nal(&mut self, header: &RtpHeader) -> Result<(), RtpH264Error> {
        if let Some(previous) = self.current.take()
            && previous.ssrc == header.ssrc
            && previous.timestamp == header.timestamp
        {
            return Err(if header.marker {
                unfinished_fragment(header)
            } else {
                RtpH264Error::FragmentGap
            });
        }
        Ok(())
    }
}

fn unfinished_fragment(header: &RtpHeader) -> RtpH264Error {
    RtpError::from(ReassemblyError::UnfinishedFragment {
        codec: "h264",
        sequence: header.sequence_number,
    })
    .into()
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
        let mut header = item.rtp_header;
        let nal_header = (indicator.nal_ref_idc << 5) | fu_header.nalu_type;
        let mut state = if fu_header.start_bit {
            self.begin_nal(&header)?;
            let mut fragment = BytesMut::new();
            fragment.put_u8(nal_header);
            FragmentItem {
                fragment,
                origins: std::mem::take(&mut header.origins),
                don,
                timestamp: header.timestamp,
                ssrc: header.ssrc,
                next_seq: header.sequence_number,
            }
        } else {
            let mut old = self
                .current
                .take()
                .filter(|old| {
                    old.timestamp == header.timestamp
                        && old.ssrc == header.ssrc
                        && old.next_seq == header.sequence_number
                        && old.fragment[0] == nal_header
                })
                .ok_or(RtpH264Error::FragmentGap)?;
            old.origins.append(&header.origins);
            old
        };
        if header.marker && !fu_header.end_bit {
            return Err(unfinished_fragment(&header));
        }
        if state.fragment.len().saturating_add(payload.len()) > self.fragment_buffer_capacity {
            return Err(RtpH264Error::FragmentCapacity {
                limit: self.fragment_buffer_capacity,
            });
        }
        state.fragment.extend_from_slice(&payload);
        state.next_seq = header.sequence_number.wrapping_add(1);
        if fu_header.end_bit {
            let nalu = NalUnit::decode_exact(state.fragment.freeze())?;
            header.origins = state.origins;
            return Ok(Some(RtpH264BufferItem::new(
                vec![nalu],
                header,
                state.don,
                None,
            )));
        }
        self.current = Some(state);
        Ok(None)
    }
}
