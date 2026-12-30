//! One tile's adaptive CDFs. Store N-1 thresholds and one update count per
//! alphabet. The last threshold is always 2^15. Flatten only the context
//! dimensions so independent motion components and loop-filter deltas cannot
//! accidentally share adaptation state.
use super::TileError;

struct Seed {
    alphabet: usize,
    copies: usize,
    groups: usize,
    values: &'static [u16],
}

macro_rules! tables {
    ($($name:ident($n:literal, $copies:literal, $groups:literal) => $values:expr,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Model {
            $($name,)*
        }

        const SEEDS: &[Seed] = &[$(Seed {
            alphabet: $n,
            copies: $copies,
            groups: $groups,
            values: &$values,
        },)*];
    };
}

include!("defaults.rs");

impl Model {
    /// Number of raw symbols in each row, including the implicit last symbol.
    pub(super) const fn alphabet(self) -> usize {
        SEEDS[self as usize].alphabet
    }
}

#[derive(Clone, Copy)]
struct Layout {
    start: usize,
    end: usize,
    rows: usize,
    width: usize,
}

const LAYOUT: [Layout; SEEDS.len()] = {
    let mut layouts = [Layout {
        start: 0,
        end: 0,
        rows: 0,
        width: 0,
    }; SEEDS.len()];
    let mut at = 0;
    let mut i = 0;
    while i < SEEDS.len() {
        let seed = &SEEDS[i];
        let width = seed.alphabet;
        let span = (width - 1) * seed.groups;
        assert!(seed.values.len().is_multiple_of(span));
        let rows = seed.values.len() / span * seed.copies;
        let end = at + rows * width;
        layouts[i] = Layout {
            start: at,
            end,
            rows,
            width,
        };
        at = end;
        i += 1;
    }
    layouts
};

#[derive(Clone, Debug)]
pub(super) struct Cdfs(Box<[u16]>);

impl Cdfs {
    pub(super) fn new(qindex: u8) -> Self {
        let group = match qindex {
            0..=20 => 0,
            21..=60 => 1,
            61..=120 => 2,
            _ => 3,
        };
        let mut cdfs = Self(vec![0; LAYOUT[LAYOUT.len() - 1].end].into_boxed_slice());
        for (i, seed) in SEEDS.iter().enumerate() {
            let set = if seed.groups == 1 { 0 } else { group };
            cdfs.initialize(i, set);
        }
        cdfs
    }

    fn initialize(&mut self, index: usize, group: usize) {
        let seed = &SEEDS[index];
        let layout = LAYOUT[index];
        let len = seed.values.len() / seed.groups;
        let source = &seed.values[group * len..(group + 1) * len];
        let rows = self.0[layout.start..layout.end].chunks_exact_mut(layout.width);
        for (row, initial) in rows.zip(source.chunks_exact(layout.width - 1).cycle()) {
            row[..layout.width - 1].copy_from_slice(initial);
            row[layout.width - 1] = 0;
        }
    }

    /// A primary reference contributes probabilities, never adaptation counts.
    /// The intra-frame luma table is reset independently for every tile.
    pub(super) fn prepare_reference(&mut self) {
        for layout in &LAYOUT {
            for row in self.0[layout.start..layout.end].chunks_exact_mut(layout.width) {
                row[layout.width - 1] = 0;
            }
        }
        self.initialize(Model::IntraFrameYMode as usize, 0);
    }

    #[inline]
    pub(super) fn row(&mut self, model: Model, context: usize) -> Result<&mut [u16], TileError> {
        let layout = LAYOUT[model as usize];
        if context >= layout.rows {
            return Err(TileError::Invalid("CDF context index outside model"));
        }
        let start = layout.start + layout.width * context;
        Ok(&mut self.0[start..start + layout.width])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_monotone_and_copies_are_independent() {
        for q in [0, 21, 61, 121] {
            let mut tables = Cdfs::new(q);
            for layout in &LAYOUT {
                for row in tables.0[layout.start..layout.end].chunks_exact(layout.width) {
                    let (counter, thresholds) = row.split_last().unwrap();
                    assert_eq!(*counter, 0);
                    assert!(thresholds[0] > 0 && thresholds[thresholds.len() - 1] < 32768);
                    assert!(thresholds.windows(2).all(|pair| pair[0] < pair[1]));
                }
            }
            tables.row(Model::MvBit, 0).unwrap()[0] = 999;
            assert_eq!(tables.row(Model::MvBit, 10).unwrap()[0], 136 * 128);
            assert!(tables.row(Model::MvBit, 40).is_err());
        }
    }

    #[test]
    fn reference_preserves_only_inheritable_probabilities() {
        let mut tables = Cdfs::new(60);
        tables
            .row(Model::Skip, 0)
            .unwrap()
            .copy_from_slice(&[12345, 7]);
        tables.row(Model::IntraFrameYMode, 0).unwrap()[0] = 42;
        tables.prepare_reference();
        assert_eq!(tables.row(Model::Skip, 0).unwrap(), &[12345, 0]);
        assert_eq!(tables.row(Model::IntraFrameYMode, 0).unwrap()[0], 15588);
    }
}
