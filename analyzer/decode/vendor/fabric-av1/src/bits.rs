//! Reading the headers' plain bits: fixed-width numbers most significant bit first (`f(n)`), and the
//! specification's other plain codes (`leb128`, `uvlc`, `su`, `ns`, `le`). Reading past the end gives zeros and
//! marks the reader as overrun, which the callers turn into an error.

pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    overrun: bool,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> BitReader<'a> {
        BitReader {
            data,
            pos: 0,
            overrun: false,
        }
    }

    /// The position in bits from the start.
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Whether anything was read past the end of the data.
    pub fn overrun(&self) -> bool {
        self.overrun
    }

    pub fn bit(&mut self) -> u32 {
        let byte = self.pos >> 3;
        let bit = match self.data.get(byte) {
            Some(b) => u32::from(b >> (7 - (self.pos & 7))) & 1,
            None => {
                self.overrun = true;
                0
            }
        };
        self.pos += 1;
        bit
    }

    /// `f(n)`: n bits as a number, n up to 32.
    pub fn f(&mut self, n: u32) -> u32 {
        let mut x: u64 = 0;
        for _ in 0..n.min(32) {
            x = (x << 1) | u64::from(self.bit());
        }
        x as u32
    }

    pub fn flag(&mut self) -> bool {
        self.bit() == 1
    }

    /// `su(n)`: an n-bit two's complement number.
    pub fn su(&mut self, n: u32) -> i32 {
        let value = self.f(n) as i64;
        let sign_mask = 1i64 << (n - 1);
        (if value & sign_mask != 0 {
            value - 2 * sign_mask
        } else {
            value
        }) as i32
    }

    /// `ns(n)`: a number below n in as few bits as fit.
    pub fn ns(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        let w = 32 - n.leading_zeros();
        let m = (1u32 << w) - n;
        let v = self.f(w - 1);
        if v < m {
            return v;
        }
        let extra = self.bit();
        (v << 1) - m + extra
    }

    /// `uvlc()`: an Exp-Golomb style number.
    pub fn uvlc(&mut self) -> u32 {
        let mut leading_zeros = 0;
        loop {
            if self.overrun {
                return 0;
            }
            if self.bit() == 1 {
                break;
            }
            leading_zeros += 1;
        }
        if leading_zeros >= 32 {
            return u32::MAX;
        }
        let value = self.f(leading_zeros);
        value.saturating_add((1u32 << leading_zeros) - 1)
    }

    /// `byte_alignment()`: skips to the next whole byte.
    pub fn byte_align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }
}

/// Reads a `leb128` number from the start of `data`, giving it and how many bytes it took.
pub fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (i, &byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (i * 7);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_width_numbers_are_read_most_significant_bit_first() {
        let mut r = BitReader::new(&[0b1011_0011, 0xff]);
        assert_eq!(r.f(1), 1);
        assert_eq!(r.f(3), 0b011);
        assert_eq!(r.f(8), 0b0011_1111);
        assert_eq!(r.position(), 12);
        assert!(!r.overrun());
        assert_eq!(r.f(8), 0b1111_0000);
        assert!(r.overrun());
    }

    #[test]
    fn signed_and_uniform_codes() {
        // su(7) of 0b1111111 is -1, of 0b0000011 is 3
        let mut r = BitReader::new(&[0b1111_1110, 0b0000_1100]);
        assert_eq!(r.su(7), -1);
        assert_eq!(r.su(7), 3);
        // ns(5): w = 3, m = 3; values 0..2 take 2 bits, 3 and 4 take 3
        let mut r = BitReader::new(&[0b1011_1000]);
        assert_eq!(r.ns(5), 2);
        assert_eq!(r.ns(5), 4);
        assert_eq!(BitReader::new(&[]).ns(1), 0);
    }

    #[test]
    fn variable_length_codes() {
        assert_eq!(leb128(&[0x96, 0x01]), Some((150, 2)));
        assert_eq!(leb128(&[0x05]), Some((5, 1)));
        assert_eq!(leb128(&[0x80]), None);
        // uvlc: 00101 is 4 (2 leading zeros, then 01, plus 3)
        let mut r = BitReader::new(&[0b0010_1000]);
        assert_eq!(r.uvlc(), 4);
        // A long run of zeros ends with the data instead of reading forever
        let mut r = BitReader::new(&[0; 2]);
        assert_eq!(r.uvlc(), 0);
        assert!(r.overrun());
    }
}
