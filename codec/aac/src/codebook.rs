//! Canonical AAC Huffman codes. The scalefactor table is shared by
//! MPEG-4 Audio raw blocks, USAC scalefactors and stereo prediction.
//! Check prefix completeness and the symbol count at compile time.

pub(crate) mod ordered;

/// Right-pad only the lookahead. The field read still needs the full symbol.
pub(crate) fn lookahead(
    b: &impl wire_codec::MsbBitCursor,
) -> Result<u32, wire_codec::WireCodecError> {
    let available = b.available_bits_up_to(u32::BITS as usize) as u32;
    Ok((b.peek_bits(available)? << (u32::BITS - available)) as u32)
}

pub(crate) struct Book {
    counts: &'static [u16],
    indices: &'static [u16],
}

impl Book {
    pub(crate) const fn new(counts: &'static [u16], indices: &'static [u16]) -> Self {
        let (mut available, mut n, mut i) = (1, 0, 0);
        while i < counts.len() {
            available = 2 * available - counts[i] as i32;
            assert!(available >= 0);
            n += counts[i] as usize;
            i += 1;
        }
        assert!(available == 0 && n == indices.len() && counts.len() <= 20);
        Self { counts, indices }
    }

    /// A short prefix selects a tentative code width. Only the caller's
    /// subsequent field read may consume bits, within the current AU.
    pub(crate) fn peek_centered(
        &self,
        b: &impl wire_codec::MsbBitCursor,
    ) -> Result<(i16, u32), wire_codec::WireCodecError> {
        Ok(self.centered(lookahead(b)?))
    }

    /// The first available bit is at the high end of the word.
    pub(crate) fn centered(&self, word: u32) -> (i16, u32) {
        let (symbol, width) = self.lookup(word);
        (symbol as i16 - (self.indices.len() / 2) as i16, width)
    }

    pub(crate) fn lookup(&self, word: u32) -> (u16, u32) {
        let (mut base, mut first) = (0usize, 0);
        for (index, &count) in self.counts.iter().enumerate() {
            let width = index as u32 + 1;
            let relative = (word >> (32 - width)) - first;
            if relative < u32::from(count) {
                return (self.indices[base + relative as usize], width);
            }
            base += usize::from(count);
            first = (first + u32::from(count)) << 1;
        }
        unreachable!("complete prefix code")
    }
}

/// ISO/IEC 14496-3, Annex 4.A, Table 4.A.1.
#[rustfmt::skip]
pub(crate) static SCALE_FACTOR: Book = Book::new(&[1, 0, 1, 3, 2, 4, 3, 5, 4, 6, 6, 6, 5, 8, 4, 7, 3, 7, 46], &[
        60, 59, 61, 58, 62, 57, 63, 56, 64, 55, 65, 66, 54, 67, 53,
        68, 52, 69, 51, 70, 50, 49, 71, 72, 48, 73, 47, 74, 46, 76,
        75, 77, 78, 45, 43, 44, 79, 42, 41, 80, 40, 81, 39, 82, 38,
        83, 37, 35, 85, 33, 36, 34, 84, 32, 87, 89, 30, 31, 86, 29,
        26, 27, 28, 24, 88, 25, 22, 23, 90, 21, 19, 3, 1, 2, 0,
        98, 99, 100, 101, 102, 117, 97, 91, 92, 93, 94, 95, 96, 104, 111,
        112, 113, 114, 115, 116, 110, 105, 106, 107, 108, 109, 118, 6, 8, 9,
        10, 5, 103, 120, 119, 4, 7, 15, 16, 18, 20, 17, 11, 12, 14,
        13,
    ]);
