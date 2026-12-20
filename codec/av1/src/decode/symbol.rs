//! The symbol decoder (section 8.2): AV1's arithmetic decoder, reading symbols with adaptive cumulative
//! distributions (CDFs), equal-probability bits (`L(n)`) and the uniform code `NS(n)`.

use super::syntax::Tile;
use wire_codec::{ArithmeticTrace, FieldSpec, SyntaxValue};

pub struct SymbolDecoder<'a> {
    pub(super) trace: ArithmeticTrace,
    data: &'a [u8],
    /// The bit position of the next bit to read.
    pos: usize,
    value: u32,
    range: u32,
    /// Bits left to read; negative once padding zeros are being used.
    max_bits: i64,
    update_cdfs: bool,
}

impl<'a> SymbolDecoder<'a> {
    /// `init_symbol(sz)`: starts decoding a tile's data.
    pub fn new(data: &'a [u8], disable_cdf_update: bool) -> SymbolDecoder<'a> {
        let size = data.len();
        let num_bits = (size * 8).min(15) as u32;
        let mut d = SymbolDecoder {
            trace: Default::default(),
            data,
            pos: 0,
            value: 0,
            range: 1 << 15,
            max_bits: 8 * size as i64 - 15,
            update_cdfs: !disable_cdf_update,
        };
        let buf = d.bits(num_bits);
        let padded = buf << (15 - num_bits);
        d.value = ((1 << 15) - 1) ^ padded;
        d
    }

    /// The next n bits (n up to 16) of the data, zeros past its end.
    #[inline]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let byte = self.pos >> 3;
        let mut w = 0u32;
        for i in 0..4 {
            w = (w << 8) | u32::from(*self.data.get(byte + i).unwrap_or(&0));
        }
        let v = (w << (self.pos & 7)) >> (32 - n);
        self.pos += n as usize;
        v
    }

    /// Exit process for symbol decoder (§8.2.3). A read can use at most 14
    /// padding bits. The unconsumed suffix must be a one followed by zeros.
    pub fn overrun(&self) -> bool {
        self.max_bits < -14
    }

    // The 15-bit arithmetic window is lookahead. Only renormalization
    // consumes the coded region, including when the window is zero padded.
    #[inline]
    fn consumed(&self) -> usize {
        self.data
            .len()
            .saturating_mul(8)
            .saturating_sub((self.max_bits + 15).max(0) as usize)
    }

    pub fn valid_end(&mut self) -> bool {
        let at = self.consumed();
        let Some((&byte, rest)) = self.data.get(at / 8..).and_then(|d| d.split_first()) else {
            // Recording at the partition boundary yields a truncated bit.
            self.trace.raw_bit(Tile::F.trailing_one_bit, false);
            return false;
        };
        let stop = 0x80u8 >> (at % 8);
        let present = byte & stop != 0;
        self.trace.raw_bit(Tile::F.trailing_one_bit, present);
        if !present {
            self.trace
                .invalid(Tile::F.trailing_one_bit, "missing tile stop bit");
            return false;
        }
        let bits = (7 - at % 8) as u8;
        if bits > 0 {
            let padding = byte & (stop - 1);
            self.trace
                .raw_bits(Tile::F.trailing_zero_bits, bits, u64::from(padding));
            if padding != 0 {
                self.trace
                    .invalid(Tile::F.trailing_zero_bits, "nonzero tile padding");
                return false;
            }
        }
        for &byte in rest {
            self.trace
                .raw_bits(Tile::F.trailing_zero_byte, 8, u64::from(byte));
            if byte != 0 {
                self.trace.invalid(
                    Tile::F.trailing_zero_byte,
                    "nonzero byte after tile stop bit",
                );
                return false;
            }
        }
        true
    }

    #[inline]
    fn record(&mut self, field: FieldSpec, value: u64) {
        self.trace.symbol(
            field,
            SyntaxValue::UInt(value),
            self.consumed(),
            self.overrun(),
        );
    }

    #[inline]
    pub fn symbol(&mut self, field: FieldSpec, cdf: &mut [u16]) -> usize {
        let value = self.raw_symbol(cdf);
        self.record(field, value as u64);
        value
    }

    #[inline]
    pub fn literal(&mut self, field: FieldSpec, n: u32) -> u32 {
        let value = self.raw_literal(n);
        self.record(field, u64::from(value));
        value
    }

    pub fn ns(&mut self, field: FieldSpec, n: u32) -> u32 {
        let value = self.raw_ns(n);
        self.record(field, u64::from(value));
        value
    }

    /// `read_symbol(cdf)`: a symbol from 0 to N - 1, where cdf holds N cumulative values (the last 32768) and a
    /// count, then adapts the CDF.
    fn raw_symbol(&mut self, cdf: &mut [u16]) -> usize {
        let n = cdf.len() - 1;
        let mut cur = self.range;
        let mut prev;
        let mut symbol = 0usize;
        loop {
            prev = cur;
            let f = (1u32 << 15) - u32::from(cdf[symbol]);
            cur = ((self.range >> 8) * (f >> 6)) >> 1;
            cur += 4 * (n - symbol - 1) as u32;
            if self.value >= cur || symbol + 1 >= n {
                break;
            }
            symbol += 1;
        }
        // A damaged CDF can leave the value below every bound; the last symbol takes what's left
        if self.value < cur {
            cur = 0;
        }
        self.range = prev.wrapping_sub(cur).max(1);
        self.value -= cur;
        self.renormalize();
        if self.update_cdfs {
            let count = u32::from(cdf[n]);
            let rate = 3
                + u32::from(count > 15)
                + u32::from(count > 31)
                + (31 - (n as u32).leading_zeros()).min(2);
            let mut tmp = 0u32;
            for (i, c) in cdf.iter_mut().take(n - 1).enumerate() {
                if i == symbol {
                    tmp = 1 << 15;
                }
                let v = u32::from(*c);
                *c = if tmp < v {
                    (v - ((v - tmp) >> rate)) as u16
                } else {
                    (v + ((tmp - v) >> rate)) as u16
                };
            }
            if count < 32 {
                cdf[n] += 1;
            }
        }
        symbol
    }

    #[inline]
    fn renormalize(&mut self) {
        let bits = 15 - (31 - self.range.leading_zeros());
        if bits == 0 {
            return;
        }
        self.range <<= bits;
        let num_bits = i64::from(bits).min(self.max_bits.max(0)) as u32;
        let new_data = self.bits(num_bits);
        let padded = new_data << (bits - num_bits);
        self.value = padded ^ (((self.value + 1) << bits) - 1);
        self.max_bits -= i64::from(bits);
    }

    /// `read_bool()`: one bit, each value equally likely.
    fn raw_bool(&mut self) -> bool {
        let mut cdf = [1u16 << 14, 1 << 15, 0];
        let update = self.update_cdfs;
        self.update_cdfs = false;
        let b = self.raw_symbol(&mut cdf) == 1;
        self.update_cdfs = update;
        b
    }

    /// `L(n)`: n equal-probability bits as a number.
    fn raw_literal(&mut self, n: u32) -> u32 {
        let mut x = 0;
        for _ in 0..n {
            x = (x << 1) | u32::from(self.raw_bool());
        }
        x
    }

    /// `NS(n)`: a number below n, in as few equal-probability bits as fit.
    fn raw_ns(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        let w = 32 - n.leading_zeros();
        let m = (1u32 << w) - n;
        let v = self.raw_literal(w - 1);
        if v < m {
            return v;
        }
        let extra = self.raw_literal(1);
        (v << 1) - m + extra
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn exit_requires_a_stop_bit_and_only_zero_padding() {
        for (data, valid) in [([0x80, 0], true), ([0, 0], false), ([0x80, 1], false)] {
            assert_eq!(super::SymbolDecoder::new(&data, true).valid_end(), valid);
        }
        let mut d = super::SymbolDecoder::new(&[1], true);
        d.max_bits = -14;
        assert!(d.valid_end());
        d.max_bits = -15;
        assert!(!d.valid_end());
    }

    use super::*;

    /// The encoder side of the same arithmetic coder (libaom's od_ec_encode_q15 and od_ec_enc_done, written from
    /// the specification's decoding process), so tests can make data whose symbols are known.
    struct Encoder {
        low: u64,
        rng: u32,
        cnt: i32,
        precarry: Vec<u16>,
    }

    impl Encoder {
        fn new() -> Encoder {
            Encoder {
                low: 0,
                rng: 0x8000,
                cnt: -9,
                precarry: Vec::new(),
            }
        }

        /// Codes symbol s of a CDF given as the specification stores it (cumulative, last 32768).
        fn encode(&mut self, cdf: &[u16], s: usize) {
            let n = cdf.len() - 1;
            let icdf = |i: usize| 32768 - u32::from(cdf[i]);
            let fl = if s > 0 { icdf(s - 1) } else { 32768 };
            let fh = icdf(s);
            let r = self.rng;
            let mut l = self.low;
            let u;
            let v = (((r >> 8) * (fh >> 6)) >> 1) + 4 * (n - s - 1) as u32;
            if fl < 32768 {
                u = (((r >> 8) * (fl >> 6)) >> 1) + 4 * (n - (s - 1) - 1) as u32;
                l += u64::from(r - u);
                self.rng = u - v;
            } else {
                self.rng = r - v;
            }
            self.normalize(l);
        }

        fn normalize(&mut self, mut low: u64) {
            let d = 16 - (32 - self.rng.leading_zeros() as i32);
            let mut c = self.cnt;
            let mut s = c + d;
            if s >= 0 {
                c += 16;
                let mut m = (1u64 << c) - 1;
                if s >= 8 {
                    self.precarry.push((low >> c) as u16);
                    low &= m;
                    c -= 8;
                    m >>= 8;
                }
                self.precarry.push((low >> c) as u16);
                s = c + d - 24;
                low &= m;
            }
            self.low = low << d;
            self.rng <<= d;
            self.cnt = s;
        }

        fn finish(mut self) -> Vec<u8> {
            let mut c = self.cnt;
            let m = 0x3fffu64;
            let mut e = ((self.low + m) & !m) | (m + 1);
            let mut s = c + 10;
            if s > 0 {
                let mut n = (1u64 << (c + 16)) - 1;
                loop {
                    self.precarry.push((e >> (c + 16)) as u16);
                    e &= n;
                    s -= 8;
                    c -= 8;
                    n >>= 8;
                    if s <= 0 {
                        break;
                    }
                }
            }
            let mut carry = 0u32;
            let mut out = vec![0u8; self.precarry.len()];
            for i in (0..self.precarry.len()).rev() {
                carry += u32::from(self.precarry[i]);
                out[i] = carry as u8;
                carry >>= 8;
            }
            out
        }
    }

    #[test]
    fn symbols_coded_by_the_matching_encoder_decode() {
        let cdf = [8000u16, 16000, 30000, 32768, 0];
        let symbols = [0usize, 3, 2, 2, 1, 0, 0, 3, 1, 2, 2, 2, 0, 1, 3, 3, 0];
        let mut e = Encoder::new();
        for &s in &symbols {
            e.encode(&cdf, s);
        }
        let data = e.finish();
        let mut d = SymbolDecoder::new(&data, true);
        let mut c = cdf;
        for &s in &symbols {
            assert_eq!(d.raw_symbol(&mut c), s);
        }
        assert_eq!(c, cdf, "with updates off the CDF stays");
    }

    #[test]
    fn cdfs_adapt_toward_the_symbols_read() {
        // Hand-worked: N = 4, count 0, so rate = 3 + 0 + 0 + min(FloorLog2(4), 2) = 5; reading symbol 1 moves
        // cdf[0] toward 0 and cdf[1], cdf[2] toward 32768 by 1/32 of the gap
        let mut e = Encoder::new();
        e.encode(&[8000, 16000, 30000, 32768, 0], 1);
        let data = e.finish();
        let mut d = SymbolDecoder::new(&data, false);
        let mut c = [8000u16, 16000, 30000, 32768, 0];
        assert_eq!(d.raw_symbol(&mut c), 1);
        assert_eq!(
            c,
            [
                8000 - (8000 >> 5),
                16000 + ((32768 - 16000) >> 5),
                30000 + ((32768 - 30000) >> 5),
                32768,
                1
            ]
        );
        // After 16 reads the rate is one slower, and the count stops at 32
        let mut c = [8000u16, 16000, 30000, 32768, 16];
        let mut d = SymbolDecoder::new(&[0; 8], false);
        let s = d.raw_symbol(&mut c);
        assert_eq!(c[4], 17);
        // rate 6 now: cdf[2] moves 1/64 of its gap either way
        let want = if s <= 2 {
            30000 + ((32768 - 30000) >> 6)
        } else {
            30000 - (30000 >> 6)
        };
        assert_eq!(c[2], want);
        let mut c = [8000u16, 16000, 30000, 32768, 32];
        d.raw_symbol(&mut c);
        assert_eq!(c[4], 32);
    }

    #[test]
    fn literals_and_uniform_codes() {
        let half = [16384u16, 32768, 0];
        let bits = [1, 0, 1, 1, 0, 0, 1, 1, 1];
        let mut e = Encoder::new();
        for &b in &bits {
            e.encode(&half, b);
        }
        let data = e.finish();
        let mut d = SymbolDecoder::new(&data, false);
        assert_eq!(d.raw_literal(4), 0b1011);
        // NS(5): two bits 00 is 0, then 101 is 4
        assert_eq!(d.raw_ns(5), 0);
        assert_eq!(d.raw_ns(5), 4);
    }

    #[test]
    fn empty_and_random_data_never_panics() {
        let mut d = SymbolDecoder::new(&[], true);
        let mut c = [10923u16, 21845, 32768, 0];
        for _ in 0..3000 {
            assert!(d.raw_symbol(&mut c) < 3);
        }
        assert!(d.overrun());
        let mut seed = 7u32;
        let data: Vec<u8> = (0..64)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (seed >> 16) as u8
            })
            .collect();
        let mut d = SymbolDecoder::new(&data, false);
        let mut c = [0u16, 0, 32768, 32768, 0];
        for _ in 0..1000 {
            assert!(d.raw_symbol(&mut c) < 4);
        }
    }
}
