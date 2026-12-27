//! Media checksums with explicit register initialisation and bit order.
//! Container-specific coverage and checksum byte order belong to the caller.

/// Reflected IEEE CRC-32, used by the STUN FINGERPRINT attribute before its XOR.
pub use crc32fast::hash as crc32_ieee;

const CRC32_MPEG2_POLY: u32 = 0x04C1_1DB7;

const fn build_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            if crc & 0x8000_0000 != 0 {
                crc = (crc << 1) ^ CRC32_MPEG2_POLY;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const TABLE: [u32; 256] = build_table();

/// Non-reflected CRC-32 with no final XOR. ISO/IEC 13818-1 uses an
/// all-ones initial register and RFC 3533 §6 uses a zero register.
#[derive(Clone, Copy, Debug)]
pub struct Crc32Msb(u32);

impl Crc32Msb {
    pub const fn mpeg2() -> Self {
        Self(u32::MAX)
    }
    pub const fn ogg() -> Self {
        Self(0)
    }

    pub const fn update(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            let idx = ((self.0 >> 24) ^ bytes[i] as u32) as usize;
            self.0 = (self.0 << 8) ^ TABLE[idx];
            i += 1;
        }
    }

    pub const fn finish(self) -> u32 {
        self.0
    }
}

pub const fn crc32_mpeg2(bytes: &[u8]) -> u32 {
    let mut crc = Crc32Msb::mpeg2();
    crc.update(bytes);
    crc.finish()
}

pub fn crc32_mpeg2_chunks(chunks: &[&[u8]]) -> u32 {
    let mut crc = Crc32Msb::mpeg2();
    for chunk in chunks {
        crc.update(chunk);
    }
    crc.finish()
}

/// Castagnoli CRC-32C (RFC 9260 Appendix B), reflected, all-ones init and xorout.
pub fn crc32c(chunks: &[&[u8]]) -> u32 {
    const POLYNOMIAL: u32 = 0x82F6_3B78;
    let mut crc = u32::MAX;
    for chunk in chunks {
        for &byte in *chunk {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (POLYNOMIAL & (crc & 1).wrapping_neg());
            }
        }
    }
    !crc
}

/// MSB-first x^8 + x^2 + x + 1, including the frame header in RFC 9639 §9.1.8.
/// Supply the previous register for the next fragment. There is no final XOR.
pub fn crc8_07(mut crc: u8, data: &[u8]) -> u8 {
    const POLYNOMIAL: u8 = 0x07;
    for &octet in data {
        crc ^= octet;
        for _ in 0..8 {
            crc = (crc << 1) ^ if crc & 0x80 != 0 { POLYNOMIAL } else { 0 };
        }
    }
    crc
}

/// MSB-first polynomial x^16 + x^15 + x^2 + 1.
pub fn crc16_8005(mut crc: u16, data: &[u8]) -> u16 {
    const TABLE: [u16; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < table.len() {
            let mut v = (i as u16) << 8;
            let mut n = 0;
            while n < 8 {
                v = (v << 1) ^ if v & 0x8000 != 0 { 0x8005 } else { 0 };
                n += 1;
            }
            table[i] = v;
            i += 1;
        }
        table
    };
    for &byte in data {
        crc = (crc << 8) ^ TABLE[usize::from((crc >> 8) as u8 ^ byte)];
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_check_values_are_invariant_under_fragmentation() {
        let data = b"123456789";
        assert_eq!(crc32_ieee(data), 0xcbf4_3926);
        for at in 0..=data.len() {
            let (first, second) = data.split_at(at);
            assert_eq!(crc32_mpeg2_chunks(&[first, second]), 0x0376_e6e7);
            let mut ogg = Crc32Msb::ogg();
            ogg.update(first);
            ogg.update(second);
            assert_eq!(ogg.finish(), 0x89a1_897f);
            assert_eq!(crc32c(&[first, second]), 0xe306_9283);
            assert_eq!(crc8_07(crc8_07(0, first), second), 0xf4);
            assert_eq!(crc16_8005(crc16_8005(0, first), second), 0xfee8);
            assert_eq!(crc16_8005(crc16_8005(u16::MAX, first), second), 0xaee7);
        }
    }

    #[test]
    fn standard_check_vector_and_zero_residue() {
        assert_eq!(crc32_mpeg2(b"123456789"), 0x0376_E6E7);
        let payload = b"123456789";
        let crc = crc32_mpeg2(payload);
        let mut with_crc = payload.to_vec();
        with_crc.extend_from_slice(&crc.to_be_bytes());
        assert_eq!(crc32_mpeg2(&with_crc), 0);
    }
}
