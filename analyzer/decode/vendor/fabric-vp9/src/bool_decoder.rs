//! VP9's boolean entropy decoder (specification section 9.2): each bool is read with an 8-bit probability that it's
//! zero. Past the end of its data it reads zero bits, so damaged data gives wrong values but never a panic, and
//! [`BoolDecoder::past_end`] tells when that has happened, which a well-made stream never needs.

/// Reads bools from one compressed header or tile.
pub struct BoolDecoder<'a> {
    data: &'a [u8],
    at: usize,
    /// The bits being read, the byte compared against the split in the top 8 bits and more below it.
    value: u64,
    /// How many bits below the top byte of `value` are real data, plus [`EXHAUSTED`] once the data has run out.
    count: i32,
    range: u32,
    exhausted: bool,
}

/// Added to the count once the data has run out, so `fill` isn't tried again: zero bits come in from then on.
const EXHAUSTED: i32 = 0x4000_0000;

impl<'a> BoolDecoder<'a> {
    /// A decoder over `data`, its first bool (the marker, which should be zero) already read (`init_bool`).
    pub fn new(data: &'a [u8]) -> BoolDecoder<'a> {
        let mut d = BoolDecoder {
            data,
            at: 0,
            value: 0,
            count: -8,
            range: 255,
            exhausted: false,
        };
        d.fill();
        d.read(128);
        d
    }

    fn fill(&mut self) {
        while self.count <= 48 {
            match self.data.get(self.at) {
                Some(&byte) => {
                    self.value |= u64::from(byte) << (48 - self.count);
                    self.at += 1;
                    self.count += 8;
                }
                None => {
                    if !self.exhausted {
                        self.exhausted = true;
                        self.count += EXHAUSTED;
                    }
                    return;
                }
            }
        }
    }

    /// Whether more bits have been read than the data holds.
    pub fn past_end(&self) -> bool {
        self.exhausted && self.count < EXHAUSTED
    }

    /// One bool, zero with the chance `prob / 256`.
    #[inline]
    pub fn read(&mut self, prob: u8) -> bool {
        if self.count < 8 {
            self.fill();
        }
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        let big = u64::from(split) << 56;
        let bit = if self.value >= big {
            self.range -= split;
            self.value -= big;
            true
        } else {
            self.range = split;
            false
        };
        // The range is 1 to 255 here: shift it back to 128 or more
        let shift = self.range.leading_zeros() - 24;
        self.range <<= shift;
        self.value <<= shift;
        self.count -= shift as i32;
        bit
    }

    /// One bool as likely to be one as zero.
    #[inline]
    pub fn bit(&mut self) -> bool {
        self.read(128)
    }

    /// An unsigned number of `bits` bits, most significant first (`L(n)`).
    pub fn literal(&mut self, bits: u32) -> u32 {
        let mut v = 0;
        for _ in 0..bits {
            v = (v << 1) | u32::from(self.bit());
        }
        v
    }

    /// A value read down a tree, with a probability for each pair of entries.
    pub fn tree(&mut self, tree: &[i8], probs: &[u8]) -> u8 {
        let mut i = 0usize;
        loop {
            let prob = probs.get(i >> 1).copied().unwrap_or(128);
            let next = tree
                .get(i + usize::from(self.read(prob)))
                .copied()
                .unwrap_or(0);
            if next <= 0 {
                return (-next) as u8;
            }
            i = next as usize;
        }
    }
}

#[cfg(test)]
pub mod writer {
    /// Writes bools as the encoder does, to check the decoder against, starting with the zero marker bool.
    pub struct Writer {
        out: Vec<u8>,
        range: u32,
        bottom: u32,
        bit_count: i32,
    }

    impl Writer {
        pub fn new() -> Writer {
            let mut w = Writer {
                out: Vec::new(),
                range: 255,
                bottom: 0,
                bit_count: 24,
            };
            w.write(128, false);
            w
        }

        fn add_one_to_output(&mut self) {
            let mut i = self.out.len();
            while i > 0 {
                i -= 1;
                if self.out[i] == 255 {
                    self.out[i] = 0;
                } else {
                    self.out[i] += 1;
                    break;
                }
            }
        }

        pub fn write(&mut self, prob: u8, bit: bool) {
            let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
            if bit {
                self.bottom = self.bottom.wrapping_add(split);
                self.range -= split;
            } else {
                self.range = split;
            }
            while self.range < 128 {
                self.range <<= 1;
                if self.bottom & (1 << 31) != 0 {
                    self.add_one_to_output();
                }
                self.bottom <<= 1;
                self.bit_count -= 1;
                if self.bit_count == 0 {
                    self.out.push((self.bottom >> 24) as u8);
                    self.bottom &= (1 << 24) - 1;
                    self.bit_count = 8;
                }
            }
        }

        pub fn literal(&mut self, bits: u32, value: u32) {
            for i in (0..bits).rev() {
                self.write(128, value >> i & 1 != 0);
            }
        }

        pub fn finish(mut self) -> Vec<u8> {
            for _ in 0..32 {
                self.write(128, false);
            }
            self.out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bool_decoder::writer::Writer;

    #[test]
    fn hand_worked_bytes_decode_to_their_bools() {
        // The marker bool takes the top bit of the first byte (with the range at 255 and probability 128 the split
        // is 128): 0b0101_0000 then reads as 1, 0, 1, 0 after it.
        let mut d = BoolDecoder::new(&[0b0101_0000, 0, 0]);
        assert_eq!(
            [d.bit(), d.bit(), d.bit(), d.bit()],
            [true, false, true, false]
        );
        // A literal reads its bits most significant first
        let mut d = BoolDecoder::new(&[0x5a, 0x00, 0x00]);
        assert_eq!(d.literal(7), 0x5a);
    }

    #[test]
    fn what_the_encoder_writes_reads_back() {
        let mut seed = 12345u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            seed >> 16
        };
        let bools: Vec<(u8, bool)> = (0..5000)
            .map(|_| {
                let prob = (next() % 255 + 1) as u8;
                (prob, (next() % 256) as u8 >= prob)
            })
            .collect();
        let mut w = Writer::new();
        for &(p, b) in &bools {
            w.write(p, b);
        }
        let data = w.finish();
        let mut d = BoolDecoder::new(&data);
        for (i, &(p, b)) in bools.iter().enumerate() {
            assert_eq!(d.read(p), b, "bool {i}");
        }
        assert!(!d.past_end());
    }

    #[test]
    fn literals_and_trees_read_as_written() {
        let mut w = Writer::new();
        w.literal(5, 19);
        // The interpolation filter tree to EIGHTTAP_SHARP (2): right at node 0, right at node 2
        let probs = [235, 162];
        w.write(probs[0], true);
        w.write(probs[1], true);
        let data = w.finish();
        let mut d = BoolDecoder::new(&data);
        assert_eq!(d.literal(5), 19);
        assert_eq!(d.tree(&crate::tables::INTERP_FILTER_TREE, &probs), 2);
    }

    #[test]
    fn running_out_of_data_reads_zeros_and_says_so() {
        let mut d = BoolDecoder::new(&[]);
        assert!((0..1000).all(|_| !d.bit()));
        assert!(d.past_end());
        // One byte is the 8 bits the decoder starts with: the marker leaves the range at 128, so it takes no more,
        // but the next bool halves the range and needs a ninth bit
        let mut d = BoolDecoder::new(&[0x7f]);
        assert!(!d.past_end());
        assert!(d.bit());
        assert!(d.past_end());
    }
}
