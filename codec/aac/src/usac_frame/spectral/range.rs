//! USAC noiseless spectral coding, ISO/IEC 23003-3:2020 §7.4.3.
//!
//! Keep the 16-bit tag in the input window. Each symbol commits only
//! the bits shifted out by normalization. arith_finish consumes two more
//! bits, so the 14 lookahead bits never become part of this codeword.
use wire_codec::{FieldSpec, MsbBitCursor, WireCodecResult};

const TAG_BITS: u32 = 16;
const HALF: u32 = 1 << (TAG_BITS - 1);
const QUARTER: u32 = HALF / 2;
const PRECISION: u32 = 14;
pub(super) const FINISH_BITS: u32 = TAG_BITS - PRECISION;

pub(super) struct Decoder {
    low: u32,
    high: u32,
    inverted: bool,
}

impl Decoder {
    pub(super) fn new() -> Self {
        Self {
            low: 0,
            high: (1 << TAG_BITS) - 1,
            inverted: false,
        }
    }

    /// Missing lookahead at the end of an AU is zero-extended.
    /// Actual shifts and the final two bits always use checked reads.
    pub(super) fn symbol(
        &mut self,
        b: &mut impl MsbBitCursor,
        field: FieldSpec,
        cumulative: &[u16],
    ) -> WireCodecResult<u8> {
        let n = b.available_bits_up_to(TAG_BITS as usize) as u32;
        let mut tag = (b.peek_bits(n)? as u32) << (TAG_BITS - n);
        if self.inverted {
            tag ^= HALF;
        }
        let width = self.high - self.low + 1;
        let point = (((tag - self.low + 1) << PRECISION) - 1) / width;
        let index = cumulative.partition_point(|&count| u32::from(count) > point);
        if index > 0 {
            self.high = self.low + ((width * u32::from(cumulative[index - 1])) >> PRECISION) - 1;
        }
        self.low += (width * u32::from(cumulative[index])) >> PRECISION;
        let shifts = self.normalize();
        b.bits(field, shifts)?;
        Ok(index as u8)
    }

    fn normalize(&mut self) -> u32 {
        let mut shifts = 0;
        loop {
            let offset = if self.high < HALF {
                0
            } else if self.low >= HALF {
                HALF
            } else if self.low >= QUARTER && self.high < HALF + QUARTER {
                QUARTER
            } else {
                return shifts;
            };
            // Removing the middle half flips the next tag's top bit.
            // The next shift removes that bit, even on consecutive underflows.
            self.inverted = offset == QUARTER;
            self.low = (self.low - offset) << 1;
            self.high = ((self.high - offset) << 1) | 1;
            shifts += 1;
        }
    }
}
