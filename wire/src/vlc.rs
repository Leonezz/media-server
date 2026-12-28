//! Prefix-free variable-length codes. Each table belongs to the syntax
//! that selects it. This module owns only validation and bit consumption.

use crate::{BitRead, WireCodecError, WireCodecResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum VlcTableError {
    #[error("empty VLC table")]
    Empty,
    #[error("VLC entry {entry} needs between 1 and 64 binary digits")]
    InvalidWord { entry: usize },
    #[error("VLC entry {entry} overlaps an earlier codeword")]
    Overlap { entry: usize },
    #[error("VLC table exceeds its branch capacity of {capacity}")]
    BranchLimit { capacity: usize },
}

#[derive(Debug, Clone, Copy)]
enum Edge<T> {
    Absent,
    Branch(usize),
    Leaf(T),
}

/// The code bits in transmission order, with the first bit most significant.
/// The width distinguishes words that contain leading zeroes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlcWord<T> {
    pub bits: u64,
    pub width: u8,
    pub symbol: T,
}

/// An immutable decoding tree with room for N branch nodes, including
/// the root. Incomplete tables are legal. Unassigned paths fail at the
/// first impossible bit without consuming any following symbol.
#[derive(Debug)]
pub struct VlcTable<T, const N: usize> {
    nodes: [[Edge<T>; 2]; N],
}

impl<T: Copy, const N: usize> VlcTable<T, N> {
    /// Spelling codes in transmission order also lets fixed tables be
    /// checked during constant evaluation. No strings survive construction.
    pub const fn try_new(entries: &[(&str, T)]) -> Result<Self, VlcTableError> {
        if entries.is_empty() {
            return Err(VlcTableError::Empty);
        }
        if N == 0 {
            return Err(VlcTableError::BranchLimit { capacity: N });
        }
        let mut nodes = [[Edge::Absent; 2]; N];
        let mut free = 1;
        let mut entry = 0;
        while entry < entries.len() {
            let (code, symbol) = entries[entry];
            let digits = code.as_bytes();
            if digits.is_empty() || digits.len() > u64::BITS as usize {
                return Err(VlcTableError::InvalidWord { entry });
            }
            let mut node = 0;
            let mut bit = 0;
            while bit < digits.len() {
                let side = match digits[bit] {
                    b'0' => 0,
                    b'1' => 1,
                    _ => return Err(VlcTableError::InvalidWord { entry }),
                };
                let edge = &mut nodes[node][side];
                bit += 1;
                match (*edge, bit == digits.len()) {
                    (Edge::Absent, true) => *edge = Edge::Leaf(symbol),
                    (Edge::Absent, false) => {
                        if free >= N {
                            return Err(VlcTableError::BranchLimit { capacity: N });
                        }
                        *edge = Edge::Branch(free);
                        node = free;
                        free += 1;
                    }
                    (Edge::Branch(child), false) => node = child,
                    _ => return Err(VlcTableError::Overlap { entry }),
                }
            }
            entry += 1;
        }
        Ok(Self { nodes })
    }

    /// Raw bit-reader primitive. Field grammars use [`crate::BitCursor::vlc`]
    /// so the codeword has exactly one node in the inspection tree.
    #[inline]
    pub fn read(&self, source: &mut (impl BitRead + ?Sized)) -> WireCodecResult<VlcWord<T>> {
        let mut node = 0;
        let mut bits = 0;
        let mut width = 0;
        loop {
            let bit = source.read_bit()?;
            bits = (bits << 1) | u64::from(bit);
            width += 1;
            match self.nodes[node][usize::from(bit)] {
                Edge::Absent => return Err(WireCodecError::InvalidData("unassigned VLC prefix")),
                Edge::Branch(child) => node = child,
                Edge::Leaf(symbol) => {
                    return Ok(VlcWord {
                        bits,
                        width,
                        symbol,
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LsbBitReader, MsbBitReader};

    #[test]
    fn validates_codewords_in_both_insertion_orders() {
        use VlcTableError::*;
        type Table = VlcTable<u8, 3>;
        assert_eq!(Table::try_new(&[]).unwrap_err(), Empty);
        for bad in ["", "x", "01x", &"1".repeat(65)] {
            assert_eq!(
                Table::try_new(&[(bad, 7)]).unwrap_err(),
                InvalidWord { entry: 0 }
            );
        }
        for words in [
            [("00", 1), ("00", 2)],
            [("0", 1), ("00", 2)],
            [("00", 1), ("0", 2)],
        ] {
            assert_eq!(Table::try_new(&words).unwrap_err(), Overlap { entry: 1 });
        }
        assert_eq!(
            VlcTable::<_, 0>::try_new(&[("1", ())]).unwrap_err(),
            BranchLimit { capacity: 0 }
        );
        assert_eq!(
            Table::try_new(&[("1001", 0)]).unwrap_err(),
            BranchLimit { capacity: 3 }
        );
    }

    #[test]
    fn reads_in_transmission_order_and_stops_at_the_first_impossible_bit() {
        let table = VlcTable::<_, 3>::try_new(&[("001", 47), ("1", 3)]).unwrap();
        fn check(mut r: impl BitRead, table: &VlcTable<u8, 3>) {
            assert_eq!(
                table.read(&mut r).unwrap(),
                VlcWord {
                    bits: 1,
                    width: 3,
                    symbol: 47
                }
            );
            assert_eq!(
                table.read(&mut r).unwrap(),
                VlcWord {
                    bits: 1,
                    width: 1,
                    symbol: 3
                }
            );
            assert!(matches!(
                table.read(&mut r),
                Err(WireCodecError::InvalidData(_))
            ));
            assert_eq!(r.available_bits_up_to(8), 2);
            assert!(r.read_bit().unwrap());
            assert!(!r.read_bit().unwrap());
        }
        check(MsbBitReader::new(&[0b0011_0110]), &table);
        check(LsbBitReader::new(&[0b0110_1100]), &table);
        let full = VlcTable::<_, 64>::try_new(&[(&"1".repeat(64), 7)]).unwrap();
        let mut src = MsbBitReader::new(&[0xff; 8]);
        assert_eq!(
            full.read(&mut src).unwrap(),
            VlcWord {
                bits: u64::MAX,
                width: 64,
                symbol: 7
            }
        );
        assert!(!src.has_bits(1));
    }
}
