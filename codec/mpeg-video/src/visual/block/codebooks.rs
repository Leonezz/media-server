//! ISO/IEC 14496-2:2004, Annex B. Both texture tables use the same
//! codewords but assign different (LAST, RUN, LEVEL) events.
use super::{EscapeMode, Event, Symbol};
use crate::{codepoint::codebook, dc::DcSize};
use wire_codec::VlcTable;

// Tables B.13 and B.14. These words exclude the differential and marker.
pub(super) static LUMA: VlcTable<DcSize, 13> = codebook(&[
    ("011", DcSize(0)),
    ("11", DcSize(1)),
    ("10", DcSize(2)),
    ("010", DcSize(3)),
    ("001", DcSize(4)),
    ("0001", DcSize(5)),
    ("00001", DcSize(6)),
    ("000001", DcSize(7)),
    ("0000001", DcSize(8)),
    ("00000001", DcSize(9)),
    ("000000001", DcSize(10)),
    ("0000000001", DcSize(11)),
    ("00000000001", DcSize(12)),
]);
pub(super) static CHROMA: VlcTable<DcSize, 13> = codebook(&[
    ("11", DcSize(0)),
    ("10", DcSize(1)),
    ("01", DcSize(2)),
    ("001", DcSize(3)),
    ("0001", DcSize(4)),
    ("00001", DcSize(5)),
    ("000001", DcSize(6)),
    ("0000001", DcSize(7)),
    ("00000001", DcSize(8)),
    ("000000001", DcSize(9)),
    ("0000000001", DcSize(10)),
    ("00000000001", DcSize(11)),
    ("000000000001", DcSize(12)),
]);
pub(super) static ESCAPE_MODE: VlcTable<EscapeMode, 2> = codebook(&[
    ("0", EscapeMode::Level),
    ("10", EscapeMode::Run),
    ("11", EscapeMode::Fixed),
]);

const fn more(run: u8, level: u8) -> Event {
    Event::new(false, run, level)
}
const fn last(run: u8, level: u8) -> Event {
    Event::new(true, run, level)
}

// Columns: VLC (without sign), intra (B.16), inter (B.17).
const WORDS: [(&str, [Event; 2]); 102] = [
    ("10", [more(0, 1), more(0, 1)]),
    ("110", [more(0, 2), more(1, 1)]),
    ("0111", [last(0, 1), last(0, 1)]),
    ("1110", [more(1, 1), more(2, 1)]),
    ("1111", [more(0, 3), more(0, 2)]),
    ("01011", [more(2, 1), more(5, 1)]),
    ("01100", [more(0, 5), more(4, 1)]),
    ("01101", [more(0, 4), more(3, 1)]),
    ("001100", [last(0, 2), last(4, 1)]),
    ("001101", [more(5, 1), last(3, 1)]),
    ("001110", [last(2, 1), last(2, 1)]),
    ("001111", [last(1, 1), last(1, 1)]),
    ("010000", [more(4, 1), more(9, 1)]),
    ("010001", [more(3, 1), more(8, 1)]),
    ("010010", [more(0, 8), more(7, 1)]),
    ("010011", [more(0, 7), more(6, 1)]),
    ("010100", [more(1, 2), more(1, 2)]),
    ("010101", [more(0, 6), more(0, 3)]),
    ("0010000", [last(4, 1), last(8, 1)]),
    ("0010001", [last(3, 1), last(7, 1)]),
    ("0010010", [more(6, 1), last(6, 1)]),
    ("0010011", [last(5, 1), last(5, 1)]),
    ("0010100", [more(7, 1), more(12, 1)]),
    ("0010101", [more(2, 2), more(11, 1)]),
    ("0010110", [more(1, 3), more(10, 1)]),
    ("0010111", [more(0, 9), more(0, 4)]),
    ("00010011", [last(8, 1), last(16, 1)]),
    ("00010100", [last(7, 1), last(15, 1)]),
    ("00010101", [last(6, 1), last(14, 1)]),
    ("00010110", [last(0, 3), last(13, 1)]),
    ("00010111", [more(10, 1), last(12, 1)]),
    ("00011000", [more(9, 1), last(11, 1)]),
    ("00011001", [more(8, 1), last(10, 1)]),
    ("00011010", [last(9, 1), last(9, 1)]),
    ("00011011", [more(3, 2), more(14, 1)]),
    ("00011100", [more(1, 4), more(13, 1)]),
    ("00011101", [more(0, 12), more(2, 2)]),
    ("00011110", [more(0, 11), more(1, 3)]),
    ("00011111", [more(0, 10), more(0, 5)]),
    ("000010001", [last(14, 1), last(24, 1)]),
    ("000010010", [last(13, 1), last(23, 1)]),
    ("000010011", [last(12, 1), last(22, 1)]),
    ("000010100", [last(11, 1), last(21, 1)]),
    ("000010101", [last(10, 1), last(20, 1)]),
    ("000010110", [last(1, 2), last(19, 1)]),
    ("000010111", [last(0, 4), last(18, 1)]),
    ("000011000", [more(12, 1), last(17, 1)]),
    ("000011001", [more(11, 1), last(0, 2)]),
    ("000011010", [more(7, 2), more(22, 1)]),
    ("000011011", [more(6, 2), more(21, 1)]),
    ("000011100", [more(5, 2), more(20, 1)]),
    ("000011101", [more(3, 3), more(19, 1)]),
    ("000011110", [more(2, 3), more(18, 1)]),
    ("000011111", [more(1, 6), more(17, 1)]),
    ("000100000", [more(1, 5), more(16, 1)]),
    ("000100001", [more(0, 16), more(15, 1)]),
    ("000100010", [more(4, 2), more(4, 2)]),
    ("000100011", [more(0, 15), more(3, 2)]),
    ("000100100", [more(0, 14), more(0, 7)]),
    ("000100101", [more(0, 13), more(0, 6)]),
    ("0000000100", [last(2, 2), last(28, 1)]),
    ("0000000101", [last(1, 3), last(27, 1)]),
    ("0000000110", [last(0, 5), last(26, 1)]),
    ("0000000111", [more(13, 1), last(25, 1)]),
    ("0000001000", [more(5, 3), more(9, 2)]),
    ("0000001001", [more(8, 2), more(8, 2)]),
    ("0000001010", [more(4, 3), more(7, 2)]),
    ("0000001011", [more(3, 4), more(6, 2)]),
    ("0000001100", [more(2, 4), more(5, 2)]),
    ("0000001101", [more(1, 7), more(3, 3)]),
    ("0000001110", [more(0, 20), more(2, 3)]),
    ("0000001111", [more(0, 19), more(1, 4)]),
    ("0000100000", [more(0, 18), more(0, 9)]),
    ("0000100001", [more(0, 17), more(0, 8)]),
    ("00000000100", [last(0, 7), last(1, 2)]),
    ("00000000101", [last(0, 6), last(0, 3)]),
    ("00000000110", [more(0, 22), more(0, 11)]),
    ("00000000111", [more(0, 21), more(0, 10)]),
    ("00000100000", [more(0, 23), more(0, 12)]),
    ("00000100001", [more(0, 24), more(1, 5)]),
    ("00000100010", [more(1, 8), more(23, 1)]),
    ("00000100011", [more(9, 2), more(24, 1)]),
    ("00000100100", [last(3, 2), last(29, 1)]),
    ("00000100101", [last(4, 2), last(30, 1)]),
    ("00000100110", [last(15, 1), last(31, 1)]),
    ("00000100111", [last(16, 1), last(32, 1)]),
    ("000001010000", [more(0, 25), more(1, 6)]),
    ("000001010001", [more(0, 26), more(2, 4)]),
    ("000001010010", [more(0, 27), more(4, 3)]),
    ("000001010011", [more(1, 9), more(5, 3)]),
    ("000001010100", [more(6, 3), more(6, 3)]),
    ("000001010101", [more(1, 10), more(10, 2)]),
    ("000001010110", [more(2, 5), more(25, 1)]),
    ("000001010111", [more(7, 3), more(26, 1)]),
    ("000001011000", [more(14, 1), last(33, 1)]),
    ("000001011001", [last(0, 8), last(34, 1)]),
    ("000001011010", [last(5, 2), last(35, 1)]),
    ("000001011011", [last(6, 2), last(36, 1)]),
    ("000001011100", [last(17, 1), last(37, 1)]),
    ("000001011101", [last(18, 1), last(38, 1)]),
    ("000001011110", [last(19, 1), last(39, 1)]),
    ("000001011111", [last(20, 1), last(40, 1)]),
];
const ESCAPE: &str = "0000011";

// The escape limits (Tables B.19–B.22) are exactly the extrema of the
// regular events. Build them and the decoding trie from the same rows.
const LONGEST_RUN: usize = 40;
const LARGEST_LEVEL: usize = 27;
pub(super) struct Book {
    pub(super) codes: VlcTable<Symbol, 103>,
    levels: [[u8; LONGEST_RUN + 1]; 2],
    runs: [[u8; LARGEST_LEVEL + 1]; 2],
}
impl Book {
    const fn new(column: usize) -> Self {
        let mut entries = [(ESCAPE, Symbol::Escape); WORDS.len() + 1];
        let mut levels = [[0; LONGEST_RUN + 1]; 2];
        let mut runs = [[0; LARGEST_LEVEL + 1]; 2];
        let mut i = 0;
        while i < WORDS.len() {
            let (word, events) = WORDS[i];
            let v = events[column];
            entries[i] = (word, Symbol::Event(v));
            let last = v.last as usize;
            let run = v.run as usize;
            let magnitude = v.magnitude.get();
            if levels[last][run] < magnitude {
                levels[last][run] = magnitude;
            }
            if runs[last][magnitude as usize] < v.run {
                runs[last][magnitude as usize] = v.run;
            }
            i += 1;
        }
        Self {
            codes: codebook(&entries),
            levels,
            runs,
        }
    }
    pub(super) fn max_level(&self, v: Event) -> u8 {
        self.levels[v.last as usize][v.run as usize]
    }
    pub(super) fn max_run(&self, v: Event) -> u8 {
        self.runs[v.last as usize][v.magnitude.get() as usize]
    }
}
pub(super) static INTRA: Book = Book::new(0);
pub(super) static INTER: Book = Book::new(1);
