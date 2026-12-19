use super::RtpMpeg4GenericBufferItem;
use crate::codec::mpeg4_generic::errors::RtpMpeg4Error;
use std::{collections::VecDeque, time};
use utils::traits::buffer::GenericSequencer;
use yams_diagnostics::FailureCount;

pub struct RtpMpeg4GenericDeInterleavingBuffer {
    de_interleaving_buffer_capacity: usize,
    max_displacement: u64,
    buffer: VecDeque<RtpMpeg4GenericBufferItem>,

    next_au_index: u64,
    last_packet_dumping_instant: Option<time::Instant>,
    initial_buffer_size: usize,
    initial_buffering: bool,
    gaps: FailureCount,
    stale: FailureCount,
}

impl RtpMpeg4GenericDeInterleavingBuffer {
    pub fn new(capacity: usize, max_displacement: u64, initial_buffer_size: usize) -> Self {
        Self {
            de_interleaving_buffer_capacity: capacity,
            max_displacement,
            buffer: VecDeque::new(),
            next_au_index: 0,
            initial_buffer_size,
            last_packet_dumping_instant: None,
            initial_buffering: true,
            gaps: FailureCount::default(),
            stale: FailureCount::default(),
        }
    }
    fn smallest_au_index_item_index(&self) -> Option<(u64, usize)> {
        if self.buffer.is_empty() {
            return None;
        }
        let mut result = (u64::MAX, 0);
        for (i, item) in self.buffer.iter().enumerate() {
            let au_index = item
                .access_unit
                .header
                .au_index
                .expect("no au index is set for item of deinterleaving buffer")
                + item.rtp_header.sequence_number as u64;
            if au_index < result.0 {
                result = (au_index, i);
            }
        }
        Some(result)
    }
}

impl GenericSequencer for RtpMpeg4GenericDeInterleavingBuffer {
    type Error = RtpMpeg4Error;
    type In = Vec<RtpMpeg4GenericBufferItem>;
    type Out = RtpMpeg4GenericBufferItem;
    fn enqueue(&mut self, mut packet: Self::In) -> Result<(), Self::Error> {
        let bytes = self.buffer.iter().chain(&packet).fold(0usize, |n, item| {
            n.saturating_add(item.access_unit.body.len())
        });
        if bytes > crate::packet::sequencer::ReassemblyBudget::MAX_BYTES
            || self.buffer.len().saturating_add(packet.len()) > self.de_interleaving_buffer_capacity
        {
            return Err(crate::errors::RtpError::ReorderCapacity.into());
        }
        let _ = packet.iter_mut().fold(None, |prev, item| {
            item.access_unit.header.au_index = Some(if let Some(prev) = prev {
                prev + item.access_unit.header.au_index_delta.unwrap_or(0) + 1
            } else {
                item.access_unit.header.au_index.unwrap_or(0)
            });
            Some(item.access_unit.header.au_index.unwrap())
        });

        self.buffer.extend(packet);
        Ok(())
    }

    fn try_dump(&mut self) -> Vec<Self::Out> {
        if self.buffer.is_empty() {
            return vec![];
        }
        // The outer RTP sequence window already put these packets in order.
        // Fragmented access units consume several RTP sequence numbers, not several AU indices.
        if self.max_displacement == 0 {
            return self.buffer.drain(..).collect();
        }
        if self.initial_buffering && self.buffer.len() < self.initial_buffer_size {
            return vec![];
        }
        let mut result = vec![];
        if self.initial_buffering {
            self.initial_buffering = false;
            let (_, index) = self.smallest_au_index_item_index().unwrap_or((0, 0));

            let item = self.buffer.remove(index).unwrap();
            self.next_au_index = item.access_unit.header.au_index.unwrap_or(0)
                + item.rtp_header.sequence_number as u64
                + 1;
            result.push(item);
        }
        while let Some((min_au_index, index)) = self.smallest_au_index_item_index() {
            if self.next_au_index < min_au_index {
                if let Some(last_dumping) = self.last_packet_dumping_instant
                    && last_dumping.elapsed().as_millis() > 500
                {
                    if let Some(count) = self.gaps.record() {
                        tracing::warn!(
                            operation = "rtp.mpeg4_deinterleave",
                            code = "rtp.au_gap",
                            expected = self.next_au_index,
                            available = min_au_index,
                            count,
                            "Releasing next AAC access unit after gap timeout"
                        );
                    }
                    result.push(self.buffer.remove(index).unwrap());
                    self.next_au_index = min_au_index + 1;
                }
                break;
            }
            if self.next_au_index > min_au_index {
                let item = self.buffer.remove(index).unwrap();
                if self.next_au_index - min_au_index < 10000 {
                    if let Some(count) = self.stale.record() {
                        tracing::debug!(
                            operation = "rtp.mpeg4_deinterleave",
                            code = "rtp.stale_au",
                            expected = self.next_au_index,
                            received = min_au_index,
                            sequence = item.rtp_header.sequence_number,
                            count,
                            "Discarding late AAC access unit"
                        );
                    }
                } else {
                    result.push(item);
                    self.next_au_index = min_au_index + 1;
                }
                continue;
            }
            // here: min_au_index = self.next_au_index
            result.push(self.buffer.remove(index).unwrap());
            self.next_au_index = min_au_index + 1;
        }

        if !result.is_empty() {
            self.last_packet_dumping_instant = Some(time::Instant::now());
        }
        result
    }
}
