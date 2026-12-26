//! Non-reflected MSB-first CRC-32/MPEG-2 used by ISO/IEC 13818-1 PSI sections.
//!
//! Polynomial: `0x04C11DB7`, init: `0xFFFFFFFF`, xorout: `0x00000000`,
//! `refin = false`, `refout = false`.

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

/// Compute the MPEG-2 PSI CRC-32 checksum over `bytes`.
pub const fn crc32_mpeg2(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    let mut i = 0;
    while i < bytes.len() {
        let idx = ((crc >> 24) ^ (bytes[i] as u32)) as usize;
        crc = (crc << 8) ^ TABLE[idx];
        i += 1;
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::crc32_mpeg2;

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
