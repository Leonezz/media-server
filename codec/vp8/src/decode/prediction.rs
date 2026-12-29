//! Prediction syntax (§§11, 16 and 17). The row cache contains only the
//! modes needed by the next macroblock. Frame-level history lives separately.
use wire_codec::{
    InspectLabel, InspectValues, RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable,
};

use super::{
    Bool, DecodeError, Reference,
    control::{Control, Probabilities},
    parameters::KEY_DIRECTIONS,
    syntax::Syntax,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, InspectLabel)]
#[inspect(table = "vp8.uv_mode", spec = media_standards::RFC6386, clause = "11.4")]
pub enum Intra {
    /// Predict a constant from the available edges.
    #[default]
    #[inspect(label = "DC_PRED")]
    Dc = 0,
    /// Copy the row above the block.
    #[inspect(label = "V_PRED")]
    Vertical = 1,
    /// Copy the column to the left of the block.
    #[inspect(label = "H_PRED")]
    Horizontal = 2,
    /// Add the left and top samples and subtract the top-left sample.
    #[inspect(label = "TM_PRED")]
    TrueMotion = 3,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, InspectLabel)]
#[inspect(table = "vp8.b_mode", spec = media_standards::RFC6386, clause = "11.3")]
pub enum Direction {
    /// Predict a 4x4 block from the average of its edges.
    #[default]
    #[inspect(label = "B_DC_PRED")]
    Dc = 0,
    /// Use true-motion prediction for the 4x4 block.
    #[inspect(label = "B_TM_PRED")]
    TrueMotion = 1,
    /// Predict vertically from the filtered top edge.
    #[inspect(label = "B_VE_PRED")]
    Vertical = 2,
    /// Predict horizontally from the filtered left edge.
    #[inspect(label = "B_HE_PRED")]
    Horizontal = 3,
    /// Predict diagonally down and to the left.
    #[inspect(label = "B_LD_PRED")]
    LeftDown = 4,
    /// Predict diagonally down and to the right.
    #[inspect(label = "B_RD_PRED")]
    RightDown = 5,
    /// Predict near vertical toward the right.
    #[inspect(label = "B_VR_PRED")]
    VerticalRight = 6,
    /// Predict near vertical toward the left.
    #[inspect(label = "B_VL_PRED")]
    VerticalLeft = 7,
    /// Predict near horizontal toward the bottom.
    #[inspect(label = "B_HD_PRED")]
    HorizontalDown = 8,
    /// Predict near horizontal toward the top.
    #[inspect(label = "B_HU_PRED")]
    HorizontalUp = 9,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Luma {
    Whole(Intra),
    Subblocks([Direction; 16]),
}

// Only luma adds the subblock selector to the four whole-block modes.
impl InspectValues for Luma {
    const TABLE: &'static ValueTable = {
        const WHOLE_MODES: &[ValueInfo] = Intra::TABLE.entries();
        const MODES: &[ValueInfo] = &[
            WHOLE_MODES[0],
            WHOLE_MODES[1],
            WHOLE_MODES[2],
            WHOLE_MODES[3],
            ValueInfo {
                key: ValueKey::Exact(4),
                label: "B_PRED",
                summary: Some(
                    "Signal an independent direction for each of the sixteen 4x4 luma blocks.",
                ),
                status: ValueStatus::Assigned,
                refs: &[],
            },
        ];
        static TABLE: ValueTable = ValueTable::new(
            "vp8.y_mode",
            &[media_standards::RFC6386.reference(RefRole::ValueTable, Some("11.2"))],
            MODES,
        );
        &TABLE
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "vp8.split_mv_partition", spec = media_standards::RFC6386, clause = "16.4")]
pub enum Split {
    /// Two 16x8 motion partitions stacked vertically.
    Horizontal = 0,
    /// Two 8x16 motion partitions side by side.
    Vertical = 1,
    /// Four 8x8 motion partitions.
    Quarters = 2,
    /// Sixteen 4x4 motion partitions.
    Sixteen = 3,
}

impl Split {
    pub fn dimensions(self) -> (usize, usize) {
        match self {
            Self::Horizontal => (16, 8),
            Self::Vertical => (8, 16),
            Self::Quarters => (8, 8),
            Self::Sixteen => (4, 4),
        }
    }
}

/// RFC 6386 §17 decodes the row before the column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionComponent {
    Row,
    Column,
}

/// Stored in quarter-luma units. A chroma vector has one eighth of a
/// chroma sample per unit, including the averaging rule for split blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Vector {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Zero,
    Nearest(Vector),
    Near(Vector),
    /// Validated displacement, before adjustment to a reference plane.
    New(Vector),
    Split(Split, [Vector; 16]),
}

impl Motion {
    pub(super) fn luma(self, index: usize) -> Vector {
        match self {
            Self::Zero => Vector::default(),
            Self::Nearest(v) | Self::Near(v) | Self::New(v) => v,
            Self::Split(_, vs) => vs[index],
        }
    }

    pub(super) fn chroma(self, index: usize, full_pixel: bool) -> Vector {
        let v = if let Self::Split(_, vs) = self {
            let first = (index / 2) * 8 + (index % 2) * 2;
            let group = [first, first + 1, first + 4, first + 5].map(|i| vs[i]);
            let mean = |values: [i32; 4]| {
                let sum = values.iter().sum::<i32>();
                (sum + 2 * sum.signum()) / 4
            };
            Vector {
                x: mean(group.map(|v| v.x)),
                y: mean(group.map(|v| v.y)),
            }
        } else {
            self.luma(0)
        };
        if full_pixel {
            Vector {
                x: v.x & !7,
                y: v.y & !7,
            }
        } else {
            v
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prediction {
    Intra {
        luma: Luma,
        chroma: Intra,
    },
    Inter {
        reference: Reference,
        motion: Motion,
    },
}

impl Default for Prediction {
    fn default() -> Self {
        Self::Intra {
            luma: Luma::Whole(Intra::Dc),
            chroma: Intra::Dc,
        }
    }
}

impl Prediction {
    pub fn separate_dc(self) -> bool {
        !matches!(
            self,
            Self::Intra {
                luma: Luma::Subblocks(_),
                ..
            } | Self::Inter {
                motion: Motion::Split(..),
                ..
            }
        )
    }

    fn direction(self, i: usize) -> Direction {
        match self {
            Self::Intra {
                luma: Luma::Subblocks(modes),
                ..
            } => modes[i],
            Self::Intra {
                luma: Luma::Whole(mode),
                ..
            } => match mode {
                Intra::Dc => Direction::Dc,
                Intra::Vertical => Direction::Vertical,
                Intra::Horizontal => Direction::Horizontal,
                Intra::TrueMotion => Direction::TrueMotion,
            },
            Self::Inter { .. } => Direction::Dc,
        }
    }

    fn vector(self, i: usize) -> Vector {
        match self {
            Self::Intra { .. } => Vector::default(),
            Self::Inter { motion, .. } => motion.luma(i),
        }
    }
}

#[derive(Default)]
pub(super) struct Neighbors {
    pub above: Prediction,
    pub left: Prediction,
    pub diagonal: Prediction,
}

const WHOLE: [Intra; 4] = [
    Intra::Dc,
    Intra::Vertical,
    Intra::Horizontal,
    Intra::TrueMotion,
];
const DIRECTIONS: [Direction; 10] = [
    Direction::Dc,
    Direction::TrueMotion,
    Direction::Vertical,
    Direction::Horizontal,
    Direction::LeftDown,
    Direction::RightDown,
    Direction::VerticalRight,
    Direction::VerticalLeft,
    Direction::HorizontalDown,
    Direction::HorizontalUp,
];

impl Neighbors {
    fn intra(&self, b: &mut Bool, key: bool, probs: &Probabilities) -> Prediction {
        let f = Syntax::F;
        let mode = if key {
            b.choice(
                f.y_mode,
                &[145, 156, 163, 128],
                &[[-4, 1], [2, 3], [0, -1], [-2, -3]],
            )
        } else {
            b.choice(f.y_mode, &probs.luma, &[[0, 1], [2, 3], [-1, -2], [-3, -4]])
        };
        let luma = if mode == 4 {
            let mut sub = [Direction::Dc; 16];
            for i in 0..16 {
                let p = if key {
                    let above = if i < 4 {
                        self.above.direction(12 + i)
                    } else {
                        sub[i - 4]
                    };
                    let left = if i % 4 == 0 {
                        self.left.direction(i + 3)
                    } else {
                        sub[i - 1]
                    };
                    &KEY_DIRECTIONS[above as usize * 10 + left as usize]
                } else {
                    &[120, 90, 79, 133, 87, 85, 80, 111, 151]
                };
                let selected = b.choice(
                    f.b_mode,
                    p,
                    &[
                        [0, 1],
                        [-1, 2],
                        [-2, 3],
                        [4, 6],
                        [-3, 5],
                        [-5, -6],
                        [-4, 7],
                        [-7, 8],
                        [-8, -9],
                    ],
                );
                sub[i] = DIRECTIONS[selected as usize];
            }
            Luma::Subblocks(sub)
        } else {
            Luma::Whole(WHOLE[mode as usize])
        };
        let p = if key { &[142, 114, 183] } else { &probs.chroma };
        let chroma = WHOLE[b.choice(f.uv_mode, p, &[[0, 1], [-1, 2], [-2, -3]]) as usize];
        Prediction::Intra { luma, chroma }
    }

    fn candidates(&self, bias: [bool; 3], target: Reference, pos: Position) -> Candidates {
        let mut zero = 0;
        let mut split = 0;
        let mut ranked = [(Vector::default(), 0); 2];
        for (neighbor, weight) in [(self.above, 2), (self.left, 2), (self.diagonal, 1)] {
            let Prediction::Inter { reference, motion } = neighbor else {
                continue;
            };
            if matches!(motion, Motion::Split(..)) {
                split += weight;
            }
            let mut v = motion.luma(15);
            if v == Vector::default() {
                zero += weight;
                continue;
            }
            if bias[reference as usize] != bias[target as usize] {
                v = Vector { x: -v.x, y: -v.y };
            }
            if let Some(slot) = ranked.iter_mut().find(|(mv, n)| *n == 0 || *mv == v) {
                *slot = (v, slot.1 + weight);
            }
        }
        if ranked[1].1 > ranked[0].1 {
            ranked.swap(0, 1);
        }
        let [first, second] = ranked.map(|(v, _)| pos.clamp(v));
        let best = if ranked[0].1 >= zero {
            first
        } else {
            Vector::default()
        };
        let counts = [zero, ranked[0].1, ranked[1].1, split];
        let contexts = [
            [7, 1, 1, 143],
            [14, 18, 14, 107],
            [135, 64, 57, 68],
            [60, 56, 128, 65],
            [159, 134, 128, 34],
            [234, 188, 128, 28],
        ];
        Candidates {
            first,
            second,
            best,
            rates: std::array::from_fn(|i| contexts[counts[i]][i]),
        }
    }

    fn split(
        &self,
        b: &mut Bool,
        probs: &Probabilities,
        base: Vector,
        pos: Position,
    ) -> Result<Motion, DecodeError> {
        let f = Syntax::F;
        let layout = [
            Split::Horizontal,
            Split::Vertical,
            Split::Quarters,
            Split::Sixteen,
        ][b.choice(
            f.split_mv_partition,
            &[110, 111, 150],
            &[[-3, 1], [-2, 2], [0, -1]],
        ) as usize];
        let (w, h) = layout.dimensions();
        let mut vectors = [Vector::default(); 16];
        for y in (0..4).step_by(h / 4) {
            for x in (0..4).step_by(w / 4) {
                let i = y * 4 + x;
                let left = if x == 0 {
                    self.left.vector(i + 3)
                } else {
                    vectors[i - 1]
                };
                let top = if y == 0 {
                    self.above.vector(i + 12)
                } else {
                    vectors[i - 4]
                };
                let zero = Vector::default();
                let rates = match (left == zero, top == zero) {
                    (true, true) => [208, 1, 1],
                    (true, false) => [106, 145, 1],
                    (false, true) => [179, 121, 1],
                    _ if left == top => [223, 1, 34],
                    _ => [147, 136, 18],
                };
                // SPLITMV uses the same absolute range as NEWMV, but
                // does not apply the secondary picture-edge clamp (§18.1).
                let vector = b.scope(f.subblock, Some(i as u32), |b| {
                    match b.choice(f.sub_mv_ref, &rates, &[[0, 1], [-1, 2], [-2, -3]]) {
                        0 => Ok(left),
                        1 => Ok(top),
                        2 => Ok(zero),
                        _ => pos.offset(b, probs, base, Some(i as u8)),
                    }
                })?;
                for row in vectors
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .skip(y)
                    .take(h / 4)
                {
                    row[x..x + w / 4].fill(vector);
                }
            }
        }
        Ok(Motion::Split(layout, vectors))
    }

    pub fn read(
        &self,
        b: &mut Bool,
        ctl: &Control,
        probs: &Probabilities,
        pos: Position,
    ) -> Result<Prediction, DecodeError> {
        let f = Syntax::F;
        let Some([intra, last, golden]) = ctl.inter else {
            return Ok(self.intra(b, true, probs));
        };
        if !b.flag(f.is_inter, intra) {
            return Ok(self.intra(b, false, probs));
        }
        let reference = if !b.flag(f.not_last, last) {
            Reference::Last
        } else if b.flag(f.use_altref, golden) {
            Reference::Altref
        } else {
            Reference::Golden
        };
        let candidates = self.candidates(ctl.bias, reference, pos);
        let mode = b.choice(
            f.mv_mode,
            &candidates.rates,
            &[[-7, 1], [-5, 2], [-6, 3], [-8, -9]],
        );
        let motion = match mode {
            5 => Motion::Nearest(pos.inferred(b, candidates.first)?),
            6 => Motion::Near(pos.inferred(b, candidates.second)?),
            7 => Motion::Zero,
            // Later macroblocks need the reconstructed vector. Clipping
            // it for this macroblock would change their differential base.
            8 => Motion::New(pos.offset(b, probs, candidates.best, None)?),
            _ => self.split(b, probs, candidates.best, pos)?,
        };
        Ok(Prediction::Inter { reference, motion })
    }
}

struct Candidates {
    first: Vector,
    second: Vector,
    best: Vector,
    rates: [u8; 4],
}

#[derive(Clone, Copy)]
pub(super) struct Position {
    pub column: usize,
    pub row: usize,
    pub columns: usize,
    pub rows: usize,
}

impl Position {
    fn clamp(self, v: Vector) -> Vector {
        // One macroblock of unrestricted motion beyond each edge.
        let limit =
            |value: i32, i: usize, n: usize| value.clamp(-64 * (i as i32 + 1), 64 * (n - i) as i32);
        Vector {
            x: limit(v.x, self.column, self.columns),
            y: limit(v.y, self.row, self.rows),
        }
    }

    fn checked(
        self,
        b: &mut Bool,
        field: wire_codec::FieldSpec,
        subblock: Option<u8>,
        component: MotionComponent,
        value: i32,
    ) -> Result<i32, DecodeError> {
        if b.exhausted() {
            return Err(DecodeError::Truncated);
        }
        // §18.1 bounds the integer part to -4096..=4095 pixels.
        // §18.2 obtains it with a signed shift, preserving two low
        // fractional bits here. Validate before scaling or edge clamping.
        if !(-4096..=4095).contains(&(value >> 2)) {
            b.invalid(field, "VP8 motion vector exceeds the full-pixel range");
            return Err(DecodeError::MotionVector {
                macroblock: (self.row * self.columns + self.column) as u32,
                subblock,
                component,
                value,
            });
        }
        Ok(value)
    }

    fn inferred(self, b: &mut Bool, vector: Vector) -> Result<Vector, DecodeError> {
        // Changing sign bias can turn the lowest legal negative value
        // into a positive displacement that no longer fits.
        for (component, value) in [
            (MotionComponent::Row, vector.y),
            (MotionComponent::Column, vector.x),
        ] {
            self.checked(b, Syntax::F.mv_mode, None, component, value)?;
        }
        Ok(vector)
    }

    fn offset(
        self,
        b: &mut Bool,
        probs: &Probabilities,
        base: Vector,
        subblock: Option<u8>,
    ) -> Result<Vector, DecodeError> {
        let f = Syntax::F;
        let mut read = |axis: MotionComponent, predictor: i32| {
            b.scope(f.motion_vector, Some(axis as u32), |b| {
                let p = &probs.motion[axis as usize];
                let n = if b.flag(f.mv_is_long, p[0]) {
                    let mut bits = 0;
                    for i in [0, 1, 2, 9, 8, 7, 6, 5, 4] {
                        bits |= i32::from(b.flag(f.mv_magnitude_bit, p[9 + i])) << i;
                    }
                    if bits < 16 || b.flag(f.mv_magnitude_bit, p[12]) {
                        bits |= 8;
                    }
                    bits
                } else {
                    i32::from(b.choice(
                        f.mv_short,
                        &p[2..9],
                        &[
                            [1, 4],
                            [2, 3],
                            [0, -1],
                            [-2, -3],
                            [5, 6],
                            [-4, -5],
                            [-6, -7],
                        ],
                    ))
                };
                let delta = if n != 0 && b.flag(f.mv_sign, p[1]) {
                    -n
                } else {
                    n
                };
                let field = if n == 0 { f.mv_short } else { f.mv_sign };
                self.checked(b, field, subblock, axis, predictor + delta)
            })
        };
        let y = read(MotionComponent::Row, base.y)?;
        let x = read(MotionComponent::Column, base.x)?;
        Ok(Vector { x, y })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn motion_component_bounds_precede_edge_clipping_and_column_decoding() {
        let pos = Position {
            column: 1,
            row: 2,
            columns: 300,
            rows: 300,
        };
        // Boolean-coded (row, column) deltas (+1,+1) and (-1,-1) with
        // the default probability tables. Each pair consumes seven shifts.
        for (bytes, last, step) in [
            ([0x38, 0x30, 0, 0], 16_383, 1),
            ([0x46, 0xa0, 0, 0], -16_384, -1),
        ] {
            let input = || Bool::new(Bytes::copy_from_slice(&bytes)).unwrap();
            let previous = Vector {
                x: last - step,
                y: last - step,
            };
            let mut b = input();
            let v = pos
                .offset(&mut b, &Probabilities::default(), previous, None)
                .unwrap();
            assert_eq!(v, Vector { x: last, y: last });
            assert_eq!(b.shifted_bits(), 7);
            for (base, axis) in [
                (v, MotionComponent::Row),
                (Vector { y: previous.y, ..v }, MotionComponent::Column),
            ] {
                let mut b = input();
                assert!(matches!(
                    pos.offset(&mut b, &Probabilities::default(), base, Some(8)),
                    Err(DecodeError::MotionVector {
                        macroblock: 601, subblock: Some(8), component, value,
                    }) if value == last + step && component == axis
                ));
                if axis == MotionComponent::Row {
                    assert!(b.shifted_bits() < 7);
                }
            }
        }
    }
}
