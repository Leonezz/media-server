//! A child grammar with an exact logical bit budget. Read the parent's
//! bits directly so that a child may start between bytes, cross an escape
//! and return to the middle of a byte without losing the wire coordinates.

use super::{
    BitCursor, BitOrder, BitPos, BitRead, TracedBitSource, WireCodecError, WireCodecResult,
};

pub(super) struct Section<'a, R, F> {
    source: &'a mut R,
    remaining: u32,
    filled: u8,
    byte: u8,
    observe: F,
}

impl<'a, R: BitRead, F: FnMut(u8)> Section<'a, R, F> {
    pub(super) fn new(source: &'a mut R, bits: u32, observe: F) -> Self {
        Self {
            source,
            remaining: bits,
            filled: 0,
            byte: 0,
            observe,
        }
    }

    pub(super) fn finish(&self) -> WireCodecResult<()> {
        if self.remaining == 0 {
            return Ok(());
        }
        let needed = self.remaining as usize;
        let available = self.source.available_bits_up_to(needed);
        if available < needed {
            Err(WireCodecError::eof_bits(needed, available))
        } else {
            Err(WireCodecError::InvalidData(
                "unconsumed bits in MSB section",
            ))
        }
    }
}

impl<R: BitRead, F: FnMut(u8)> BitRead for Section<'_, R, F> {
    fn read_bit(&mut self) -> WireCodecResult<bool> {
        if self.remaining == 0 {
            return Err(WireCodecError::eof_bits(1, 0));
        }
        let bit = self.source.read_bit()?;
        self.remaining -= 1;
        self.byte = (self.byte << 1) | u8::from(bit);
        self.filled += 1;
        if self.filled == u8::BITS as u8 {
            (self.observe)(self.byte);
            self.filled = 0;
        }
        Ok(bit)
    }

    fn is_byte_aligned(&self) -> bool {
        self.filled == 0
    }

    fn byte_align(&mut self) {
        while !self.is_byte_aligned() && self.has_bits(1) {
            if self.read_bit().is_err() {
                break;
            }
        }
    }

    fn has_bits(&self, count: usize) -> bool {
        count <= self.remaining as usize && self.source.has_bits(count)
    }

    fn section_remaining_bits(&self) -> Option<u32> {
        Some(self.remaining)
    }

    fn available_bits_up_to(&self, limit: usize) -> usize {
        self.source
            .available_bits_up_to(limit.min(self.remaining as usize))
    }
}

impl<R: BitRead, F: FnMut(u8)> BitCursor for Section<'_, R, F> {}

impl<S: TracedBitSource, F: FnMut(u8)> TracedBitSource for Section<'_, S, F> {
    const BIT_ORDER: BitOrder = S::BIT_ORDER;

    fn wire_pos(&self, base_byte: u32) -> BitPos {
        self.source.wire_pos(base_byte)
    }

    fn logical_bits_read(&self) -> u32 {
        self.source.logical_bits_read()
    }

    fn eof_pos(&self, base_byte: u32) -> (BitPos, u32) {
        // All reads advance one bit at a time, including a short final
        // field. Parent EOF may be in an entirely different record.
        (self.wire_pos(base_byte), self.logical_bits_read())
    }

    fn prepare_field_start(&mut self, base_byte: u32, escapes: &mut Vec<u32>) {
        if self.remaining > 0 {
            self.source.prepare_field_start(base_byte, escapes);
        }
    }

    fn flush_escapes(&mut self, base_byte: u32, escapes: &mut Vec<u32>) {
        self.source.flush_escapes(base_byte, escapes);
    }
}
