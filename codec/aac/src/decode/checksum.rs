//! MSB-first CRCs over selected syntax ranges of an AAC packet.

use std::ops::Range;

use super::DecodeError;

pub(super) struct Checksum {
    register: u16,
    width: u32,
    polynomial: u16,
}

impl Checksum {
    /// ISO/IEC 11172-3 §2.4.3.1, used by the ADTS error checks.
    pub(super) const ADTS: Self = Self {
        register: 0xffff,
        width: 16,
        polynomial: 0x8005,
    };

    /// ISO/IEC 14496-3 §4.5.2.8.1, EXT_SBR_DATA_CRC.
    pub(super) const SBR: Self = Self {
        register: 0,
        width: 10,
        polynomial: 0x233,
    };

    /// Short protected ADTS elements are zero-extended. A CPE can protect
    /// overlapping bits twice, once with the element and once with the right ICS.
    pub(super) fn feed(&mut self, data: &[u8], bits: Range<usize>, count: usize) {
        let high = 1 << (self.width - 1);
        for i in bits.start..bits.start + count {
            let bit = i < bits.end && data[i / 8] & (0x80 >> (i % 8)) != 0;
            let feedback = bit ^ (self.register & high != 0);
            self.register <<= 1;
            if feedback {
                self.register ^= self.polynomial;
            }
        }
    }

    pub(super) fn check(&self, bit: usize, actual: u16) -> Result<u16, DecodeError> {
        let expected = self.register & (u16::MAX >> (16 - self.width));
        if actual != expected {
            return Err(DecodeError::Checksum {
                bit,
                expected,
                actual,
            });
        }
        Ok(actual)
    }
}
