//! VP9 §9.2. The range coder is shared with VP8. VP9 additionally
//! requires a zero marker at the start of every entropy stream.
use codec_vp8::bool_decoder::Vp8BoolDecoder;
use tokio_util::bytes::Bytes;
use wire_codec::{ByteCursor, FieldSpec};

use super::{Vp9Error, syntax::Syntax};

pub(super) type BoolDecoder = Vp8BoolDecoder<Bytes>;

pub(super) fn partition<T>(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    index: Option<u32>,
    len: usize,
    f: impl FnOnce(&mut BoolDecoder) -> Result<T, Vp9Error>,
) -> Result<T, Vp9Error> {
    let (data, trace) = c.take_partition(field, index, len)?;
    let mut d = BoolDecoder::from_partition(data, trace);
    let marker = d.bit(Syntax::F.marker_bit);
    let result = if d.exhausted() {
        Err(Vp9Error::Truncated)
    } else if marker {
        d.invalid(Syntax::F.marker_bit, "nonzero VP9 marker bit");
        Err(Vp9Error::Corrupt(
            "nonzero marker bit in arithmetic partition",
        ))
    } else {
        let decoded = f(&mut d);
        if d.exhausted() {
            Err(Vp9Error::Truncated)
        } else {
            decoded
        }
    };
    d.finish(c);
    result
}

#[cfg(test)]
pub(super) fn test_decoder(data: &[u8]) -> BoolDecoder {
    let mut d = BoolDecoder::from_partition(Bytes::copy_from_slice(data), Default::default());
    assert!(!d.bit(Syntax::F.marker_bit));
    d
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
    use crate::decode::bool_decoder::writer::Writer;

    #[test]
    fn hand_worked_bytes_decode_to_their_bools() {
        // The marker bool takes the top bit of the first byte (with the range at 255 and probability 128 the split
        // is 128): 0b0101_0000 then reads as 1, 0, 1, 0 after it.
        let mut d = test_decoder(&[0b0101_0000, 0, 0]);
        assert_eq!(
            [
                d.bit(Syntax::F.skip),
                d.bit(Syntax::F.skip),
                d.bit(Syntax::F.skip),
                d.bit(Syntax::F.skip)
            ],
            [true, false, true, false]
        );
        // A literal reads its bits most significant first
        let mut d = test_decoder(&[0x5a, 0x00, 0x00]);
        assert_eq!(d.literal(Syntax::F.tx_mode, 7), 0x5a);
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
        let mut d = test_decoder(&data);
        for (i, &(p, b)) in bools.iter().enumerate() {
            assert_eq!(d.read(Syntax::F.skip, p), b, "bool {i}");
        }
        assert!(!d.exhausted());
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
        let mut d = test_decoder(&data);
        assert_eq!(d.literal(Syntax::F.tx_mode, 5), 19);
        assert_eq!(
            d.tree(
                Syntax::F.interp_filter,
                &crate::decode::tables::INTERP_FILTER_TREE,
                &probs
            ),
            2
        );
    }

    #[test]
    fn running_out_of_data_reads_zeros_and_says_so() {
        let mut d = test_decoder(&[]);
        assert!((0..1000).all(|_| !d.bit(Syntax::F.skip)));
        assert!(d.exhausted());
        // One byte is the 8 bits the decoder starts with: the marker leaves the range at 128, so it takes no more,
        // but the next bool halves the range and needs a ninth bit
        let mut d = test_decoder(&[0x7f]);
        assert!(!d.exhausted());
        assert!(d.bit(Syntax::F.skip));
        assert!(d.exhausted());
    }
}
