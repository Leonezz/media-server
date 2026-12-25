//! RFC 3533 §6. The Ogg generator runs most significant bit first,
//! with an all-zero initial register and no final XOR.
const TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut x = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            x = if x & 0x8000_0000 == 0 {
                x << 1
            } else {
                (x << 1) ^ 0x04c1_1db7
            };
            bit += 1;
        }
        table[i] = x;
        i += 1;
    }
    table
};

#[derive(Default)]
pub(crate) struct Crc(u32);

impl Crc {
    pub fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 << 8) ^ TABLE[usize::from((self.0 >> 24) as u8 ^ byte)];
        }
    }

    pub fn finish(self) -> u32 {
        self.0
    }
}
