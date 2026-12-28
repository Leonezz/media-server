use utils::traits::buffer::GenericFragmentComposer;

use crate::{
    codec::mpeg4_generic::{access_unit::AccessUnitFragment, errors::RtpMpeg4Error},
    header::RtpHeader,
};

use super::RtpMpeg4GenericBufferItem;

pub struct RtpMpeg4GenericFragmentBufferItem {
    fragment: AccessUnitFragment,
    origins: crate::packet::sequencer::PacketOrigins,
    ssrc: u32,
    timestamp: u32,
    next_seq: u16,
}

pub struct RtpMpeg4GenericFragmentationBuffer {
    current: Option<RtpMpeg4GenericFragmentBufferItem>,
    fragment_buffer_capacity: usize,
}

impl RtpMpeg4GenericFragmentationBuffer {
    pub(super) fn pending_timestamp(&self) -> Option<u32> {
        self.current.as_ref().map(|item| item.timestamp)
    }

    pub(super) fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        if let Some(part) = self.current.as_mut()
            && part.ssrc == ssrc
            && part.next_seq == sequence
        {
            part.next_seq = sequence.wrapping_add(1);
        }
    }

    pub(super) fn discard(&mut self) {
        self.current = None;
    }

    pub fn new(capacity: usize) -> Self {
        Self {
            current: None,
            fragment_buffer_capacity: capacity,
        }
    }
}

impl GenericFragmentComposer for RtpMpeg4GenericFragmentationBuffer {
    type Error = RtpMpeg4Error;
    type In = (RtpHeader, AccessUnitFragment);
    type Out = RtpMpeg4GenericBufferItem;
    fn enqueue(&mut self, packet: Self::In) -> Result<Option<Self::Out>, Self::Error> {
        let (mut rtp_header, packet) = packet;
        let reject = || RtpMpeg4Error::InvalidFragment;
        let previous = self.current.take();
        let declared = packet
            .header
            .au_size()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(reject)?;
        if declared > self.fragment_buffer_capacity || packet.body.len() > declared {
            return Err(reject());
        }
        let mut state = if let Some(mut state) = previous.filter(|state| {
            state.timestamp == rtp_header.timestamp && state.ssrc == rtp_header.ssrc
        }) {
            if state.next_seq != rtp_header.sequence_number
                || state.fragment.header.au_size() != packet.header.au_size()
                || state.fragment.header.au_index() != packet.header.au_index()
                || state.fragment.body.len().saturating_add(packet.body.len()) > declared
            {
                return Err(reject());
            }
            state.origins.append(&rtp_header.origins);
            state.fragment.body.extend_from_slice(&packet.body);
            state
        } else {
            RtpMpeg4GenericFragmentBufferItem {
                fragment: packet,
                origins: std::mem::take(&mut rtp_header.origins),
                ssrc: rtp_header.ssrc,
                timestamp: rtp_header.timestamp,
                next_seq: 0,
            }
        };
        if rtp_header.marker {
            if state.fragment.body.len() != declared {
                return Err(reject());
            }
            rtp_header.origins = state.origins;
            return Ok(Some(RtpMpeg4GenericBufferItem {
                access_unit: state.fragment.complete(),
                rtp_header,
            }));
        }
        state.next_seq = rtp_header.sequence_number.wrapping_add(1);
        self.current = Some(state);
        Ok(None)
    }
}
