//! Plain bits, most significant first, as the uncompressed frame header is written (`f(n)` and `s(n)` in the
//! specification, section 9.1).

use crate::Vp9Error;

pub struct BitReader<'a> {
    data: &'a [u8],
    /// Bits read so far.
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> BitReader<'a> {
        BitReader { data, pos: 0 }
    }

    /// One bit.
    pub fn bit(&mut self) -> Result<bool, Vp9Error> {
        let byte = *self.data.get(self.pos >> 3).ok_or(Vp9Error::Truncated)?;
        let bit = byte >> (7 - (self.pos & 7)) & 1;
        self.pos += 1;
        Ok(bit != 0)
    }

    /// An unsigned number of `n` bits (`f(n)`).
    pub fn f(&mut self, n: u32) -> Result<u32, Vp9Error> {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | u32::from(self.bit()?);
        }
        Ok(v)
    }

    /// A magnitude of `n` bits, then its sign (`s(n)`).
    pub fn s(&mut self, n: u32) -> Result<i32, Vp9Error> {
        let v = self.f(n)? as i32;
        Ok(if self.bit()? { -v } else { v })
    }

    /// How many whole bytes have been read, counting a partly read one (`trailing_bits` then the position).
    pub fn bytes_read(&self) -> usize {
        self.pos.div_ceil(8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_come_most_significant_first() {
        let mut r = BitReader::new(&[0b1010_0110, 0b0100_0000]);
        assert_eq!(r.f(2).unwrap(), 2);
        assert_eq!(r.f(3).unwrap(), 0b100);
        assert_eq!(r.bytes_read(), 1);
        // A magnitude of 4 bits then its sign: 1100 = 12, then sign 1
        let mut r = BitReader::new(&[0b1100_1000]);
        assert_eq!(r.s(4).unwrap(), -12);
        assert_eq!(r.bytes_read(), 1);
    }

    #[test]
    fn reading_past_the_end_is_an_error() {
        let mut r = BitReader::new(&[0xff]);
        assert_eq!(r.f(8).unwrap(), 255);
        assert_eq!(r.bit(), Err(Vp9Error::Truncated));
    }
}
