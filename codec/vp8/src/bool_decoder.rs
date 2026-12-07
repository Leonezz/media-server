//! RFC 6386 §7.3 Boolean Arithmetic Entropy Decoder.
//!
//! Used to decode uncompressed-partition header fields (such as `color_space` and `clamping_type`
//! at the start of Partition 0 in RFC 6386 §9.2) that are arithmetic-coded rather than raw bits.

/// Exact RFC 6386 §7.3 boolean entropy decoder over a byte slice.
#[derive(Debug, Clone)]
pub struct Vp8BoolDecoder<'a> {
    input: &'a [u8],
    pos: usize,
    range: u32,
    value: u32,
    bit_count: u8,
}

impl<'a> Vp8BoolDecoder<'a> {
    /// Initialize a boolean decoder on Partition 0 bytes per RFC 6386 §7.3 (`init_bool_decoder`).
    pub fn new(input: &'a [u8]) -> Option<Self> {
        if input.is_empty() {
            return None;
        }
        let b0 = u32::from(input[0]);
        let b1 = input.get(1).copied().map_or(0, u32::from);
        Some(Self {
            input,
            pos: usize::min(2, input.len()),
            range: 255,
            value: (b0 << 8) | b1,
            bit_count: 0,
        })
    }

    /// Decode a single boolean with probability `prob` (`P(bit == 0) = prob / 256`, RFC 6386 §7.3).
    pub fn read_bool(&mut self, prob: u8) -> bool {
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        let big_split = split << 8;

        let bit = if self.value >= big_split {
            self.range -= split;
            self.value -= big_split;
            true
        } else {
            self.range = split;
            false
        };

        while self.range < 128 {
            self.value <<= 1;
            self.range <<= 1;
            self.bit_count += 1;
            if self.bit_count == 8 {
                self.bit_count = 0;
                let next = self.input.get(self.pos).copied().unwrap_or(0);
                if self.pos < self.input.len() {
                    self.pos += 1;
                }
                self.value |= u32::from(next);
            }
        }

        bit
    }

    /// Decode an unsigned `n`-bit equiprobable literal (`L(n)` with `prob = 128`, RFC 6386 §7.3).
    pub fn read_literal(&mut self, n: u8) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.read_bool(128));
        }
        v
    }
}
