//! VP9 §§6.4.5–6.4.17 and 9.3.2. Segment prediction and transform
//! selection share the causal top/left neighborhood of a mode-info cell.
use super::{
    BLOCK_8X8, DecodeError, MiInfo,
    boolean::Bool,
    probabilities::{Coding, ReferenceMode},
    syntax::Syntax,
    tables::{KF_UV_MODE_PROBS, KF_Y_MODE_PROBS},
    tiles::Picture,
};

const INTRA: [[i8; 2]; 9] = [
    [0, 1],
    [-9, 2],
    [-1, 3],
    [4, 6],
    [-2, 5],
    [-4, -5],
    [-3, 7],
    [-8, 8],
    [-6, -7],
];
const SEGMENT: [[i8; 2]; 7] = [
    [1, 2],
    [3, 4],
    [5, 6],
    [0, -1],
    [-2, -3],
    [-4, -5],
    [-6, -7],
];

pub(super) struct Subblock {
    pub index: usize,
    mask: u8,
}

impl Subblock {
    pub fn assign<T: Copy>(&self, slots: &mut [T; 4], value: T) {
        for (i, dst) in slots.iter_mut().enumerate() {
            if self.mask & (1 << i) != 0 {
                *dst = value;
            }
        }
    }
}

pub(super) fn subblocks(size: u8) -> impl Iterator<Item = Subblock> {
    let masks: &[u8] = match size {
        0 => &[1, 2, 4, 8],
        1 => &[5, 10],
        2 => &[3, 12],
        _ => &[15],
    };
    masks.iter().map(|&mask| Subblock {
        index: mask.trailing_zeros() as usize,
        mask,
    })
}

impl Picture<'_> {
    pub fn modes(
        &mut self,
        b: &mut Bool<'_>,
        col: usize,
        row: usize,
        size: u8,
    ) -> Result<MiInfo, DecodeError> {
        let f = Syntax::F;
        let above = (row > 0).then(|| self.grid[(row - 1) * self.cols + col]);
        let left = (col > self.tile_start).then(|| self.grid[row * self.cols + col - 1]);
        let adjacent = [above, left];
        let count = |predicate: fn(&MiInfo) -> bool| {
            adjacent.iter().flatten().filter(|m| predicate(m)).count()
        };
        let mut mi = MiInfo {
            size,
            ..MiInfo::default()
        };
        let seg = &self.h.segmentation;
        if seg.enabled {
            if seg.update
                && !self.h.intra
                && let Some(probs) = seg.temporal
            {
                mi.segment_predicted =
                    b.flag(f.seg_id_predicted, probs[count(|m| m.segment_predicted)]);
            }
            if seg.update && !mi.segment_predicted {
                mi.segment_id = b.tree(f.segment_id, &SEGMENT, |b, node| b.raw(seg.tree[node]));
            } else if !self.h.intra && !self.segments.is_empty() {
                let (w, h) = mi.mi_size();
                mi.segment_id = 7;
                for y in row..(row + h).min(self.rows) {
                    let first = y * self.cols + col;
                    for &id in &self.segments[first..first + w.min(self.cols - col)] {
                        mi.segment_id = mi.segment_id.min(id);
                    }
                }
            }
        }
        let force_skip = seg.features.skip(mi.segment_id);
        mi.skip = force_skip || b.binary(f.skip, &mut self.model.skip[count(|m| m.skip)]);
        let forced_reference = seg.features.reference(mi.segment_id);
        let inter = !self.h.intra
            && forced_reference.map_or_else(
                || {
                    let intra = count(|m| !m.is_inter());
                    let ctx = match (above, left) {
                        (Some(_), Some(_)) => {
                            if intra == 2 {
                                3
                            } else {
                                intra
                            }
                        }
                        _ => 2 * intra,
                    };
                    b.binary(f.is_inter, &mut self.model.is_inter[ctx])
                },
                |reference| reference != 0,
            );
        let max = (size / 3).min(3);
        mi.tx_size = if self.coding.tx_mode == 4 && max != 0 && (!mi.skip || !inter) {
            let value = |m: MiInfo| if m.skip { max } else { m.tx_size };
            let a = above.or(left).map_or(max, value);
            let l = left.or(above).map_or(max, value);
            let ctx = usize::from(a + l > max);
            let probs = &mut self.model.tx[usize::from(max)][ctx];
            b.ordinal(f.tx_size, &mut probs[..usize::from(max)])
        } else {
            max.min(self.coding.tx_mode)
        };
        if inter {
            mi.ref_frame = if let Some(r) = forced_reference {
                [r, 0]
            } else {
                self.references(b, adjacent)
            };
            self.inter_modes(b, col, row, &mut mi, adjacent, force_skip)?;
        } else {
            for sub in subblocks(size) {
                let i = sub.index;
                let mode = if self.h.intra {
                    let a = if i >= 2 {
                        mi.sub_modes[i - 2]
                    } else {
                        above.map_or(0, |m| m.sub_modes[i + 2])
                    };
                    let l = if i % 2 == 1 {
                        mi.sub_modes[i - 1]
                    } else {
                        left.map_or(0, |m| m.sub_modes[i + 1])
                    };
                    let probs = &KF_Y_MODE_PROBS[usize::from(a)][usize::from(l)];
                    b.tree(f.default_intra_mode, &INTRA, |b, node| b.raw(probs[node]))
                } else {
                    let field = if size < BLOCK_8X8 {
                        f.sub_intra_mode
                    } else {
                        f.intra_mode
                    };
                    b.choice(
                        field,
                        &INTRA,
                        &mut self.model.luma[usize::from((size / 3).min(3))],
                    )
                };
                sub.assign(&mut mi.sub_modes, mode);
            }
            mi.y_mode = mi.sub_modes[3];
            let y = usize::from(mi.y_mode);
            mi.uv_mode = if self.h.intra {
                b.tree(f.default_uv_mode, &INTRA, |b, node| {
                    b.raw(KF_UV_MODE_PROBS[y][node])
                })
            } else {
                b.choice(f.uv_mode, &INTRA, &mut self.model.chroma[y])
            };
        }
        b.check()?;
        Ok(mi)
    }

    fn references(&mut self, b: &mut Bool<'_>, adjacent: [Option<MiInfo>; 2]) -> [u8; 2] {
        let f = Syntax::F;
        let neighbors = Pair::new(adjacent);
        let compound = match self.coding.references {
            ReferenceMode::Single => false,
            ReferenceMode::Compound => true,
            ReferenceMode::Select => {
                let ctx = neighbors.compound(self.coding.fixed);
                b.binary(f.comp_mode, &mut self.model.compound[ctx])
            }
        };
        if compound {
            let mut refs = [0; 2];
            let i = usize::from(self.h.sign_bias()[usize::from(self.coding.fixed)]);
            let ctx = neighbors.variable(&self.coding, 1 - i);
            let var = b.binary(f.comp_ref, &mut self.model.comp_ref[ctx]);
            refs[i] = self.coding.fixed;
            refs[1 - i] = self.coding.variable[usize::from(var)];
            refs
        } else {
            let r = if !b.binary(
                f.single_ref_p1,
                &mut self.model.single_ref[neighbors.last()][0],
            ) {
                1
            } else if !b.binary(
                f.single_ref_p2,
                &mut self.model.single_ref[neighbors.golden()][1],
            ) {
                2
            } else {
                3
            };
            [r, 0]
        }
    }
}

// The reference contexts are symmetric in the above and left neighbors.
// Normalize their order once so every available combination has one rule.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Edge {
    Missing,
    Intra,
    Single(u8),
    Both([u8; 2]),
}
use Edge::*;

struct Pair(Edge, Edge);

impl Pair {
    fn new(neighbors: [Option<MiInfo>; 2]) -> Self {
        let [a, b] = neighbors.map(|m| match m.map(|m| m.ref_frame) {
            None => Missing,
            Some([0, _]) => Intra,
            Some([r, 0]) => Single(r),
            Some(pair) => Both(pair),
        });
        Self(a.min(b), a.max(b))
    }

    fn compound(&self, fixed: u8) -> usize {
        match (self.0, self.1) {
            (Missing, Missing) => 1,
            (Missing, Both(_)) => 3,
            (Missing | Intra, Single(r)) => usize::from(r == fixed),
            (Intra, Both(_)) => 3,
            (Single(a), Single(b)) => usize::from((a == fixed) ^ (b == fixed)),
            (Single(r), Both(_)) => 2 + usize::from(r == fixed),
            (Both(_), Both(_)) => 4,
            _ => 0,
        }
    }

    fn variable(&self, coding: &Coding, index: usize) -> usize {
        let [first, last] = coding.variable;
        match (self.0, self.1) {
            (Missing, Single(r)) => 3 * usize::from(r != last),
            (Missing, Both(r)) => 4 * usize::from(r[index] != last),
            (Intra, Single(r)) => 1 + 2 * usize::from(r != last),
            (Intra, Both(r)) => 1 + 2 * usize::from(r[index] != last),
            (Single(a), Single(b)) => {
                if a == b {
                    if a == last { 0 } else { 3 }
                } else if [a, b].contains(&first) && [a, b].contains(&coding.fixed) {
                    4
                } else {
                    1
                }
            }
            (Single(a), Both(b)) => match (a == last, b[index] == last) {
                (true, true) => 0,
                (false, true) => 1,
                (true, false) => 2,
                (false, false) => 4,
            },
            (Both(a), Both(b)) if a[index] == b[index] => {
                if a[index] == last {
                    0
                } else {
                    4
                }
            }
            _ => 2,
        }
    }

    fn last(&self) -> usize {
        match (self.0, self.1) {
            (Missing | Intra, Single(r)) => 4 * usize::from(r == 1),
            (Missing | Intra, Both(r)) => 1 + usize::from(r.contains(&1)),
            (Single(a), Single(b)) => 2 * (usize::from(a == 1) + usize::from(b == 1)),
            (Single(a), Both(b)) => 3 * usize::from(a == 1) + usize::from(b.contains(&1)),
            (Both(a), Both(b)) => 1 + usize::from(a.contains(&1) || b.contains(&1)),
            _ => 2,
        }
    }

    fn golden(&self) -> usize {
        match (self.0, self.1) {
            (Missing, Single(1)) => 2,
            (Intra | Single(1), Single(1)) => 3,
            (Missing | Intra | Single(1), Single(r)) => 4 * usize::from(r == 2),
            (Missing, Both(r)) => 3 * usize::from(r.contains(&2)),
            (Intra | Single(1), Both(r)) => 1 + 2 * usize::from(r.contains(&2)),
            (Single(a), Single(b)) => 2 * (usize::from(a == 2) + usize::from(b == 2)),
            (Single(a), Both(b)) => 3 * usize::from(a == 2) + usize::from(b.contains(&2)),
            (Both(a), Both(b)) if a == b => 3 * usize::from(a.contains(&2)),
            _ => 2,
        }
    }
}
