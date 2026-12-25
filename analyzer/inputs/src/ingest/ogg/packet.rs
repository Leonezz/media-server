//! Reassemble only contiguous packet pieces in one logical stream.
//! Store source coordinates even when a page carries the zero-byte
//! terminator of a packet started on a previous page.
use std::ops::Range;

use ogg_formats::{Fragment, Page};

use crate::PacketId;

use super::Fault;

pub(super) const MAX_PACKET_BYTES: usize = 16 * 1024 * 1024;
const MAX_PACKET_PAGES: usize = 4096;

#[derive(Default)]
pub(super) struct Packet {
    pub pages: Vec<PacketId>,
    pub ranges: Vec<Range<usize>>,
    pub size: usize,
}

impl Packet {
    pub fn extent(&self) -> Range<usize> {
        self.ranges[0].start..self.ranges.last().expect("at least one fragment").end
    }

    pub fn bytes(
        &self,
        source: &crate::ByteSource,
    ) -> crate::AnalyzerResult<tokio_util::bytes::Bytes> {
        source.gather_bytes(&self.ranges, MAX_PACKET_BYTES)
    }

    fn append(&mut self, part: &Fragment, id: PacketId, start: usize) -> Result<(), Fault> {
        if part.continued == self.pages.is_empty() {
            return Err(Fault::Continuation);
        }
        if self.pages.len() >= MAX_PACKET_PAGES || part.range.len() > MAX_PACKET_BYTES - self.size {
            return Err(Fault::Budget {
                what: "packet fragments",
            });
        }
        self.pages.push(id);
        self.ranges
            .push(start + part.range.start..start + part.range.end);
        self.size += part.range.len();
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Assembly {
    expected: Option<u32>,
    pending: Packet,
}

impl Assembly {
    pub fn accept(
        &mut self,
        page: &Page,
        id: PacketId,
        start: usize,
    ) -> Result<Vec<Packet>, Fault> {
        if let Some(expected) = self.expected
            && expected != page.sequence_number
        {
            return Err(Fault::Sequence {
                expected,
                actual: page.sequence_number,
            });
        }
        self.expected = Some(page.sequence_number.wrapping_add(1));
        let mut packets = Vec::new();
        for piece in &page.fragments {
            self.pending.append(piece, id, start)?;
            if !piece.continues {
                packets.push(std::mem::take(&mut self.pending));
            }
        }
        if page.end && self.incomplete() {
            return Err(Fault::Continuation);
        }
        Ok(packets)
    }

    pub fn incomplete(&self) -> bool {
        !self.pending.pages.is_empty()
    }
}
