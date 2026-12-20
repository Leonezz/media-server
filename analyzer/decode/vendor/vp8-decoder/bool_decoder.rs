// Adapted from vp8-decoder 0.1.3. See LICENSE-MIT and NOTICE.
// Analyzer changes: detect partition exhaustion, allow row-level cancellation,
// and observe decisions before transform, filtering and reference replacement.
//! The boolean entropy decoder (RFC 6386 Section 7).

/// Bits held in `value` beyond the 8 that are compared against the split.
const VALUE_BITS: i32 = 64;

pub(crate) struct BoolDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    /// The window, left-aligned: the top 8 bits are compared with the split.
    value: u64,
    /// Valid bits in `value` below the top 8. Refilled when it goes negative.
    count: i32,
    range: u32,
    // A prefetch may run off the end at any time. Only a *read* beyond
    // the partition is damage. Normalize just like the arithmetic coder.
    remaining: i64,
    exhausted: bool,
}

impl<'a> BoolDecoder<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut d = BoolDecoder {
            data,
            pos: 0,
            value: 0,
            count: -8,
            range: 255,
            remaining: (data.len() as i64) * 8,
            exhausted: false,
        };
        d.fill();
        d
    }

    #[inline]
    fn fill(&mut self) {
        let mut shift = VALUE_BITS - 8 - (self.count + 8);
        while shift >= 0 {
            match self.data.get(self.pos) {
                Some(&b) => {
                    self.value |= (b as u64) << shift;
                    self.pos += 1;
                    self.count += 8;
                    shift -= 8;
                }
                None => {
                    // Past the end: the rest is zeros. Never refill again.
                    self.count = 0x4000_0000;
                    return;
                }
            }
        }
    }

    pub(super) fn exhausted(&self) -> bool {
        self.exhausted
    }

    /// One bool whose probability of being 0 is `prob / 256`.
    #[inline]
    pub(crate) fn read(&mut self, prob: u8) -> bool {
        let split = 1 + (((self.range - 1) * prob as u32) >> 8);
        if self.count < 0 {
            self.fill();
        }
        let big_split = (split as u64) << (VALUE_BITS - 8);
        let bit = if self.value >= big_split {
            self.range -= split;
            self.value -= big_split;
            true
        } else {
            self.range = split;
            false
        };
        // Normalise so that range is in 128..=255.
        let shift = self.range.leading_zeros() - 24;
        self.range <<= shift;
        self.value <<= shift;
        self.count -= shift as i32;
        self.remaining -= shift as i64;
        // Normalization must preserve the full 8-bit comparison window.
        // Bytes speculatively prefetched by fill() do not count as input.
        self.exhausted |= self.remaining < 8;
        bit
    }

    #[inline]
    pub(crate) fn read_bit(&mut self) -> bool {
        self.read(128)
    }

    /// An unsigned `n`-bit literal, most significant bit first (`L(n)`).
    pub(crate) fn read_literal(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.read_bit() as u32;
        }
        v
    }

    /// A flag, then (if set) an `n`-bit magnitude and a sign bit; 0 if unset.
    pub(crate) fn read_optional_signed(&mut self, n: u32) -> i32 {
        if !self.read_bit() {
            return 0;
        }
        let v = self.read_literal(n) as i32;
        if self.read_bit() { -v } else { v }
    }

    /// A tree-coded value (RFC 6386 Section 8.1). Leaves are stored as
    /// non-positive numbers (`-value`); index 0 is only ever the root.
    #[inline]
    pub(crate) fn read_tree(&mut self, tree: &[i8], probs: &[u8]) -> u8 {
        self.read_tree_from(tree, probs, 0)
    }

    #[inline]
    pub(crate) fn read_tree_from(&mut self, tree: &[i8], probs: &[u8], start: usize) -> u8 {
        let mut i = start;
        loop {
            let n = tree[i + self.read(probs[i >> 1]) as usize];
            if n <= 0 {
                return (-n) as u8;
            }
            i = n as usize;
        }
    }
}
