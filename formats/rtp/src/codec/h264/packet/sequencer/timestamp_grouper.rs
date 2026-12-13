use crate::codec::h264::{errors::RtpH264Error, packet::sequencer::RtpH264BufferItem};
use utils::traits::buffer::GenericFragmentComposer;

// we must respect the frame boundaries, i.e., nalus at the same timestamp if of the same frame
#[derive(Default)]
pub struct TimestampGrouper {
    buffer: Option<RtpH264BufferItem>,
}

impl TimestampGrouper {
    pub fn new() -> Self {
        Default::default()
    }
}

impl GenericFragmentComposer for TimestampGrouper {
    type Error = RtpH264Error;
    type In = RtpH264BufferItem;
    type Out = RtpH264BufferItem;
    fn enqueue(&mut self, packet: Self::In) -> Result<Option<Self::Out>, Self::Error> {
        let marker = packet.rtp_header.marker;
        if let Some(buffer) = self.buffer.as_mut() {
            if packet.rtp_header.ssrc != buffer.rtp_header.ssrc {
                self.buffer = None;
            } else if packet.rtp_header.timestamp == buffer.rtp_header.timestamp
                && packet.timestamp_offset == buffer.timestamp_offset
                && packet.decode_order_number == buffer.decode_order_number
            {
                buffer.merge(packet);
                if marker {
                    buffer.rtp_header.marker = true;
                    return Ok(self.buffer.take());
                }
                return Ok(None);
            } else {
                return Ok(self.buffer.replace(packet));
            }
        }
        if marker {
            Ok(Some(packet))
        } else {
            self.buffer = Some(packet);
            Ok(None)
        }
    }
}
