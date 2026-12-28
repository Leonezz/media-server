//! Luma motion derivation (§8.4.1). Neighbours are sampled before writing
//! the current partition. Intra neighbours are available but have no motion.

use super::{Inter, Invalid, Macroblock, Method, Motion, Part, Result, Unit};
use crate::decode::{
    Collocated, Neighbour, Predictor, Rule, Scale,
    neighbours::RASTER,
    reference::{CoLocated, Reference},
};

type Candidates = [Option<Neighbour>; 3];

fn predictor(input: Candidates, index: u8, part: Part) -> Predictor {
    let make = |rule, vector| Predictor {
        neighbours: input,
        rule,
        vector,
    };
    let motion = input.map(|x| x.and_then(|n| n.motion));
    let matches = motion.map(|m| m.is_some_and(|v| v.index == index));
    let [a, b, c] = motion.map(|m| m.map_or([0; 2], |v| v.vector));
    let direction = match (part.width, part.height, part.index) {
        (4, 2, 0) => Some(1),
        (4, 2, 1) | (2, 4, 0) => Some(0),
        (2, 4, 1) => Some(2),
        _ => None,
    };
    if let Some(i) = direction
        && matches[i]
    {
        return make(Rule::Directional(i), [a, b, c][i]);
    }
    if input[1].is_none() && input[2].is_none() {
        return make(
            if input[0].is_some() {
                Rule::Left
            } else {
                Rule::NoNeighbours
            },
            a,
        );
    }
    if matches.iter().filter(|&&m| m).count() == 1
        && let Some(i) = matches.iter().position(|&m| m)
    {
        return make(Rule::UniqueMatch(i), [a, b, c][i]);
    }
    let median =
        std::array::from_fn(|axis| c[axis].clamp(a[axis].min(b[axis]), a[axis].max(b[axis])));
    make(Rule::Median, median)
}

fn inferred(index: u8, vector: [i16; 2]) -> Motion {
    Motion {
        index,
        field_target: None,
        index_coded: false,
        vector,
        difference: None,
    }
}

pub(super) fn distance(poc: i64, a: i64, b: i64) -> Option<Scale> {
    let td = b.saturating_sub(a).clamp(-128, 127) as i32;
    if td == 0 {
        return None;
    }
    let tb = poc.saturating_sub(a).clamp(-128, 127) as i32;
    let tx = (16384 + (td / 2).abs()) / td;
    Some(Scale {
        td,
        tb,
        factor: ((tb * tx + 32) >> 6).clamp(-1024, 1023),
    })
}

impl Inter<'_> {
    fn neighbour(
        &self,
        mb: &Macroblock,
        ready: u16,
        list: usize,
        x: isize,
        y: isize,
    ) -> Option<Neighbour> {
        let (cell, rows) = self.cell(mb, ready, x, y)?;
        // Report the actual neighbour's 4×4 origin, even when the
        // predictor has converted its vector to the current row grid.
        let line = self.at.rows.physical(self.at.y.checked_add_signed(y)?);
        let top = (line >> u8::from(rows.field())) & !3;
        Some(Neighbour {
            position: (
                self.at.x.checked_add_signed(x)? as u32 & !3,
                rows.physical(top) as u32,
            ),
            motion: cell.motion[list],
        })
    }

    fn candidates(&self, mb: &Macroblock, ready: u16, p: Part, list: usize) -> Candidates {
        let x = 4 * p.x as isize;
        let y = 4 * p.y as isize;
        let get = |a, b| self.neighbour(mb, ready, list, a, b);
        [
            get(x - 1, y),
            get(x, y - 1),
            get(x + 4 * p.width as isize, y - 1).or_else(|| get(x - 1, y - 1)),
        ]
    }

    pub(super) fn explicit(
        &self,
        mb: &Macroblock,
        ready: u16,
        part: Part,
        unit: &mut Unit,
    ) -> Result<()> {
        for list in 0..2 {
            if !part.uses(list) {
                continue;
            }
            let mut motion = mb.cells[4 * part.y + part.x].motion[list]
                .ok_or(Invalid("missing inter motion"))?;
            let delta = motion.difference.ok_or(Invalid("missing mvd"))?;
            let neighbours = self.candidates(mb, ready, part, list);
            let pred = predictor(neighbours, motion.index, part);
            motion.vector = std::array::from_fn(|i| pred.vector[i].wrapping_add(delta[i]));
            unit.predictors[list] = Some(pred);
            unit.motion[list] = Some(motion);
        }
        Ok(())
    }

    pub(super) fn skip(&self, mb: &Macroblock, unit: &mut Unit) {
        let p = Part::whole(1);
        let get = |x, y| self.neighbour(mb, 0, 0, x, y);
        let mut neighbours = [get(-1, 0), get(0, -1), None];
        let forced_zero = neighbours[..2].iter().any(|n| {
            n.is_none_or(|v| v.motion.is_some_and(|m| m.index == 0 && m.vector == [0; 2]))
        });
        let pred = if forced_zero {
            Predictor {
                neighbours,
                rule: Rule::SkipZero,
                vector: [0; 2],
            }
        } else {
            // The forced-zero branch does not consult C or its fallback D.
            neighbours[2] = get(16, -1).or_else(|| get(-1, -1));
            predictor(neighbours, 0, p)
        };
        unit.method = Method::Skip { forced_zero };
        unit.motion[0] = Some(inferred(0, pred.vector));
        unit.predictors[0] = Some(pred);
    }

    fn collocated(&self, part: Part, pic: &Reference) -> (Option<CoLocated>, Collocated) {
        // 8×8 inference takes the outer corner of the relevant quadrant.
        let cell = if self.direct_8x8 {
            RASTER[part.index * 5]
        } else {
            part.y * 4 + part.x
        };
        let (position, rows, col) = pic.collocated(
            self.address,
            cell,
            self.at.rows,
            self.poc,
            self.refs.target_field(1, 0),
        );
        let observed = Collocated {
            rows,
            position,
            motion: col.as_ref().map(|c| (c.list, c.motion)),
            reference_poc: col.as_ref().map(|c| c.poc),
            scale: None,
        };
        (col, observed)
    }

    pub(super) fn direct(&self, mb: &Macroblock, part: Part, unit: &mut Unit) -> Result<()> {
        if self.header.direct_spatial_mv_pred_flag == Some(true) {
            let full = Part::whole(0);
            let inputs = [
                self.candidates(mb, 0, full, 0),
                self.candidates(mb, 0, full, 1),
            ];
            let mut indices = inputs.map(|n| {
                n.into_iter()
                    .flatten()
                    .filter_map(|x| x.motion.map(|m| m.index))
                    .min()
            });
            let zero_fallback = indices == [None, None];
            let mut col_zero = false;
            if zero_fallback {
                indices = [Some(0); 2];
            } else if indices.contains(&Some(0)) {
                let pic = self.store.resolve(self.refs, 1, 0)?;
                if !pic.is_long_term() {
                    let (col, observed) = self.collocated(part, pic.picture);
                    col_zero = col.is_some_and(|entry| {
                        entry.motion.index == 0
                            && entry
                                .motion
                                .vector
                                .into_iter()
                                .all(|v| v.unsigned_abs() <= 1)
                    });
                    unit.collocated = Some(observed);
                }
            }
            for (list, index) in indices.into_iter().enumerate() {
                let Some(index) = index else {
                    continue;
                };
                let pred = if zero_fallback {
                    Predictor {
                        neighbours: inputs[list],
                        rule: Rule::DirectZero,
                        vector: [0; 2],
                    }
                } else {
                    predictor(inputs[list], index, full)
                };
                unit.predictors[list] = Some(pred);
                // Keep the spatial predictor and the independent colZeroFlag
                // decision distinct, even when both produce a zero vector.
                let vector = if index == 0 && col_zero {
                    [0; 2]
                } else {
                    pred.vector
                };
                unit.motion[list] = Some(inferred(index, vector));
            }
            unit.method = Method::SpatialDirect {
                zero_fallback,
                col_zero,
            };
        } else {
            let next = self.store.resolve(self.refs, 1, 0)?;
            let (col, mut observed) = self.collocated(part, next.picture);
            let (index, vector) = if let Some(col) = col {
                let index = self.refs.lists[0]
                    .iter()
                    .enumerate()
                    .position(|(i, id)| {
                        id.is_some_and(|r| r.id == col.picture)
                            && (self.refs.field().is_none()
                                || !col.field
                                || self.refs.target_rows(self.at.rows, 0, i as u8) == col.target)
                    })
                    .ok_or(Invalid("co-located reference absent from L0"))?;
                // MapColToList0 searches the frame list first. A field
                // reference keeps its parity when both blocks are fields.
                let mut vector = col.motion.vector;
                let mut slot = index as u8;
                if self.at.rows.field() {
                    if self.refs.field().is_none() {
                        slot *= 2;
                        if col.field {
                            slot += u8::from(col.target != self.at.rows);
                        }
                    }
                    if !col.field {
                        vector[1] /= 2;
                    }
                } else if col.field {
                    vector[1] = vector[1].wrapping_mul(2);
                }
                (slot, vector)
            } else {
                (0, [0; 2])
            };
            let previous = self
                .store
                .resolve(self.refs, 0, self.refs.slot(self.at.rows, index))?;
            let mut l0 = vector;
            let mut l1 = [0; 2];
            if !previous.is_long_term()
                && let Some(scale) = distance(
                    self.poc,
                    previous
                        .picture
                        .order(self.refs.target_rows(self.at.rows, 0, index)),
                    next.picture
                        .order(self.refs.target_rows(self.at.rows, 1, 0)),
                )
            {
                observed.scale = Some(scale);
                for axis in 0..2 {
                    let mv = (scale.factor * i32::from(vector[axis]) + 128) >> 8;
                    l0[axis] = i16::try_from(mv).map_err(|_| Invalid("temporal direct L0"))?;
                    l1[axis] = i16::try_from(mv - i32::from(vector[axis]))
                        .map_err(|_| Invalid("temporal direct L1"))?;
                }
            }
            unit.collocated = Some(observed);
            unit.motion = [Some(inferred(index, l0)), Some(inferred(0, l1))];
            unit.method = Method::TemporalDirect;
        }
        Ok(())
    }
}
