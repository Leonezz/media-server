//! ISO/IEC 14496-2 §§7.6.3, 7.6.5 and 7.7. Store vectors in frame
//! units for spatial prediction. A field's own vertical displacement
//! is measured in that field's grid until the two fields are combined.
use crate::{
    VideoError, VideoResult,
    raster::Parity,
    visual::picture::{BackwardReferences, FieldReferences, ForwardMotion, MotionVector},
};
use std::num::NonZeroU8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LumaPrecision {
    Half,
    Quarter,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Vector {
    pub(super) x: i32,
    pub(super) y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Motion {
    Frame(Vector),
    Four([Vector; 4]),
    Fields {
        references: [Parity; 2],
        vectors: [Vector; 2],
    },
}

fn select(bottom: bool) -> Parity {
    if bottom { Parity::Bottom } else { Parity::Top }
}

impl FieldReferences {
    pub(super) fn parities(self) -> [Parity; 2] {
        [
            self.forward_top_field_reference,
            self.forward_bottom_field_reference,
        ]
        .map(select)
    }
}

impl BackwardReferences {
    pub(super) fn parities(self) -> [Parity; 2] {
        [
            self.backward_top_field_reference,
            self.backward_bottom_field_reference,
        ]
        .map(select)
    }
}

impl Vector {
    pub(super) const ZERO: Self = Self { x: 0, y: 0 };

    fn wrap(value: i32, half: i32) -> i32 {
        (value + half).rem_euclid(half * 2) - half
    }

    pub(super) fn decode(self, coded: MotionVector, fcode: NonZeroU8) -> VideoResult<Self> {
        let width = u32::from(fcode.get() - 1);
        let half = 32 << width;
        let dx = coded
            .horizontal_mv_data
            .delta(width, coded.horizontal_mv_residual)?;
        let dy = coded
            .vertical_mv_data
            .delta(width, coded.vertical_mv_residual)?;
        for value in [dx, dy] {
            if !(-half..half).contains(&value) {
                return Err(VideoError::MotionRange {
                    value,
                    low: -half,
                    high: half - 1,
                });
            }
        }
        Ok(Self {
            x: Self::wrap(self.x + dx, half),
            y: Self::wrap(self.y + dy, half),
        })
    }

    // Cor.1 §7.6.3 halves only the reconstructed vertical range.
    // The differential keeps its full width, including at the seam.
    pub(super) fn decode_field(self, coded: MotionVector, fcode: NonZeroU8) -> VideoResult<Self> {
        let v = self.decode(coded, fcode)?;
        let half = 16 << (fcode.get() - 1);
        Ok(Self {
            x: v.x,
            y: Self::wrap(v.y, half),
        })
    }

    /// Four quarter-position residues map to 0, 1, 1, 1 half positions.
    /// A signed shift retains the floor for a negative odd displacement.
    fn div2_round(v: i32) -> i32 {
        (v >> 1) | (v & 1)
    }

    fn chroma(self) -> Self {
        Self {
            x: Self::div2_round(self.x),
            y: Self::div2_round(self.y),
        }
    }

    fn chroma_four(vectors: [Self; 4]) -> Self {
        // All four luma blocks are present for a rectangular VOP.
        // Table 7-10, in sixteenths of a chroma sample.
        fn round(sum: i32) -> i32 {
            let increment = match sum.rem_euclid(16) {
                0..=2 => 0,
                3..=13 => 1,
                _ => 2,
            };
            2 * sum.div_euclid(16) + increment
        }
        Self {
            x: round(vectors.iter().map(|v| v.x).sum()),
            y: round(vectors.iter().map(|v| v.y).sum()),
        }
    }
}

fn candidate(a: Option<Vector>, b: Option<Vector>, c: Option<Vector>) -> Vector {
    // A single neighbour supplies all three inputs. Otherwise each
    // missing input contributes zero to the component-wise median.
    match (a, b, c) {
        (Some(v), None, None) | (None, Some(v), None) | (None, None, Some(v)) => v,
        _ => {
            let [a, b, c] = [a, b, c].map(Option::unwrap_or_default);
            let median = |a: i32, b: i32, c: i32| c.clamp(a.min(b), a.max(b));
            Vector {
                x: median(a.x, b.x, c.x),
                y: median(a.y, b.y, c.y),
            }
        }
    }
}

impl Motion {
    /// ISO/IEC 14496-2 §§7.6.5 and 7.7. Chroma always uses half-sample units.
    /// Convert each quarter-sample displacement *before* summing four
    /// vectors. Truncating the sum instead changes small signed offsets.
    pub(super) fn chroma(self, precision: LumaPrecision) -> Self {
        let half = |v: Vector| match precision {
            LumaPrecision::Half => v,
            LumaPrecision::Quarter => Vector {
                x: v.x / 2,
                y: v.y / 2,
            },
        };
        match self {
            Self::Frame(v) => Self::Frame(half(v).chroma()),
            Self::Four(v) => Self::Frame(Vector::chroma_four(v.map(half))),
            Self::Fields {
                references,
                vectors,
            } => Self::Fields {
                references,
                vectors: vectors.map(|v| {
                    // Field vectors here are in field lines. The reference
                    // model scales y in frame lines and drops the low bit
                    // when stepping by two rows (mvLookupUV, motionCompFieldUV).
                    // In field units this floors before chroma rounding:
                    // -1 quarter luma step gives -1 half chroma step, +1 gives 0.
                    match precision {
                        LumaPrecision::Half => v,
                        LumaPrecision::Quarter => Vector {
                            x: v.x / 2,
                            y: v.y.div_euclid(2),
                        },
                    }
                    .chroma()
                }),
            },
        }
    }

    fn neighbours(self) -> [Vector; 4] {
        match self {
            Self::Frame(vector) => [vector; 4],
            Self::Four(vectors) => vectors,
            Self::Fields {
                vectors: [a, b], ..
            } => {
                [Vector {
                    x: Vector::div2_round(a.x + b.x),
                    y: a.y + b.y,
                }; 4]
            }
        }
    }
}

/// At column x the slot still contains the previous row until the
/// entire macroblock has been decoded. Its left slot is already current.
pub(super) struct Row {
    columns: usize,
    slots: Vec<[Vector; 4]>,
}

impl Row {
    pub(super) fn new(columns: u16) -> Self {
        Self {
            columns: usize::from(columns),
            slots: Vec::new(),
        }
    }

    pub(super) fn restore(
        &mut self,
        index: usize,
        start: usize,
        forward: Option<&ForwardMotion>,
        fcode: NonZeroU8,
    ) -> VideoResult<Motion> {
        let x = index % self.columns;
        let vectors = if let Some(&forward) = forward {
            let distance = index - start;
            let left = (x != 0 && distance >= 1).then(|| self.slots[x - 1]);
            let above = (distance >= self.columns).then(|| self.slots[x]);
            let right = (x + 1 < self.columns && distance + 1 >= self.columns)
                .then(|| self.slots[x + 1][2]);
            let first = candidate(left.map(|v| v[1]), above.map(|v| v[2]), right);
            match forward {
                ForwardMotion::Frame(v) => Motion::Frame(first.decode(v, fcode)?),
                ForwardMotion::Four([a, b, c, d]) => {
                    let a = first.decode(a, fcode)?;
                    let b = candidate(Some(a), above.map(|v| v[3]), right).decode(b, fcode)?;
                    let c = candidate(left.map(|v| v[3]), Some(a), Some(b)).decode(c, fcode)?;
                    let d = candidate(Some(c), Some(b), Some(a)).decode(d, fcode)?;
                    Motion::Four([a, b, c, d])
                }
                ForwardMotion::Fields {
                    references,
                    vectors: [top, bottom],
                } => {
                    let field = Vector {
                        x: first.x,
                        y: first.y / 2,
                    };
                    Motion::Fields {
                        references: references.parities(),
                        vectors: [
                            field.decode_field(top, fcode)?,
                            field.decode_field(bottom, fcode)?,
                        ],
                    }
                }
            }
        } else {
            // Both intra and skipped macroblocks contribute available zero vectors.
            Motion::Frame(Vector::ZERO)
        };
        // The first macroblock has no available neighbours. Defer its
        // row allocation until all motion components are valid.
        if self.slots.is_empty() {
            self.slots.resize(self.columns, [Vector::ZERO; 4]);
        }
        self.slots[x] = vectors.neighbours();
        Ok(vectors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_and_zero_candidates_are_distinct() {
        let v = Vector { x: 13, y: -6 };
        let w = Vector { x: 2, y: -9 };
        assert_eq!(candidate(None, None, None), Vector::ZERO);
        assert_eq!(candidate(None, Some(v), None), v);
        assert_eq!(candidate(Some(v), None, Some(w)), Vector { x: 2, y: -6 });
        assert_eq!(candidate(Some(v), Some(Vector::ZERO), None), Vector::ZERO);
    }

    #[test]
    fn quarter_chroma_converts_signed_components_before_averaging() {
        let quarter = LumaPrecision::Quarter;
        let v = |x| Vector { x, y: -x };
        // 3/2 + 1/2 + 1/2 + 1/2 = 1 before table lookup, not 3.
        for sign in [1, -1] {
            let vectors = [v(3 * sign), v(sign), v(sign), v(sign)];
            assert_eq!(
                Motion::Four(vectors).chroma(quarter),
                Motion::Frame(Vector::ZERO)
            );
            assert_eq!(
                Motion::Frame(v(sign)).chroma(quarter),
                Motion::Frame(Vector::ZERO)
            );
        }
        let references = [Parity::Top, Parity::Bottom];
        let fields = Motion::Fields {
            references,
            vectors: [v(1), v(-1)],
        };
        assert_eq!(
            fields.chroma(quarter),
            Motion::Fields {
                references,
                vectors: [Vector { x: 0, y: -1 }, Vector::ZERO],
            }
        );
    }

    #[test]
    fn vertical_quarter_field_offsets_keep_the_field_phase_before_rounding() {
        let references = [Parity::Bottom, Parity::Top];
        // One chroma field line spans eight quarter luma field steps.
        // The reference model's frame-line rounding followed by field
        // addressing gives these half-chroma offsets within each period.
        let phase = [0, 0, 1, 1, 1, 1, 1, 1];
        for y in -1024i32..1024 {
            let offsets = [y, -1 - y];
            let fields = Motion::Fields {
                references,
                vectors: offsets.map(|y| Vector { x: 0, y }),
            };
            let expected = offsets.map(|dy| Vector {
                x: 0,
                y: 2 * dy.div_euclid(8) + phase[dy.rem_euclid(8) as usize],
            });
            assert_eq!(
                fields.chroma(LumaPrecision::Quarter),
                Motion::Fields {
                    references,
                    vectors: expected
                },
                "dy={y}"
            );
        }
    }

    #[test]
    fn chroma_rounding_treats_a_negative_remainder_as_a_fractional_position() {
        let v = |x| Vector { x, y: -x };
        for (x, y) in [(0, 0), (1, 1), (2, 1), (3, 1), (4, 2), (5, 3)] {
            assert_eq!(v(x).chroma(), v(y));
        }
        for (sum, half) in [(2, 0), (3, 1), (13, 1), (14, 2), (16, 2), (19, 3)] {
            assert_eq!(Vector::chroma_four([v(sum), v(0), v(0), v(0)]), v(half));
        }
        let m = Motion::Fields {
            references: [Parity::Top, Parity::Bottom],
            vectors: [v(-4), v(1)],
        };
        assert_eq!(m.neighbours(), [Vector { x: -1, y: 3 }; 4]);
    }
}
