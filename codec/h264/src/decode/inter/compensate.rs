//! Fractional-sample interpolation (§8.4.2.2) and weighted prediction
//! (§8.4.2.3). The diagonal half-pel keeps signed, unrounded intermediates.

use super::{Inter, Invalid, Motion, Pixels, Result, Unit, motion::distance};
use crate::decode::{
    EffectiveWeight, Input, Plane, Read, Role, Rows, Source, Weighting, probe::Probe,
    reference::ResolvedReference,
};

type Resolved<'a> = [Option<(ResolvedReference<'a>, Motion)>; 2];

impl Inter<'_> {
    fn weights(&self, resolved: Resolved<'_>, extra_bits: u8) -> Result<Weighting> {
        if let Some(weights) = &self.header.prediction_weights {
            let mut effective = [None; 2];
            for (list, entry) in resolved.into_iter().enumerate() {
                let Some((_, m)) = entry else {
                    continue;
                };
                let flags = weights.lists[list]
                    .get(usize::from(self.refs.slot(self.at.rows, m.index)))
                    .ok_or(Invalid("prediction weight slot"))?;
                effective[list] = Some(std::array::from_fn(|component| {
                    let denominator = if component == 0 {
                        weights.luma_denom
                    } else {
                        weights.chroma_denom.unwrap_or(0)
                    };
                    let (weight, offset) = flags[component].map_or((1 << denominator, 0), |w| {
                        (i32::from(w.scale), i32::from(w.offset) << extra_bits)
                    });
                    EffectiveWeight {
                        weight,
                        offset,
                        denominator,
                    }
                }));
            }
            if let [Some(a), Some(b)] = effective {
                for (u, v) in a.into_iter().zip(b) {
                    let max = if u.denominator == 7 { 127 } else { 128 };
                    if !(-128..=max).contains(&(u.weight + v.weight)) {
                        return Err(Invalid("biprediction weight sum"));
                    }
                }
            }
            return Ok(Weighting::Explicit(effective));
        }
        if let [Some((a, x)), Some((b, y))] = resolved
            && self.weighted_bipred_idc == 2
        {
            let w1 = if a.is_long_term() || b.is_long_term() {
                32
            } else {
                distance(
                    self.poc,
                    a.picture
                        .order(self.refs.target_rows(self.at.rows, 0, x.index)),
                    b.picture
                        .order(self.refs.target_rows(self.at.rows, 1, y.index)),
                )
                .map(|s| s.factor >> 2)
                .filter(|w| (-64..=128).contains(w))
                .unwrap_or(32)
            };
            return Ok(Weighting::Implicit([64 - w1, w1]));
        }
        Ok(Weighting::Default)
    }

    pub(super) fn compensate(
        &self,
        pixels: &mut Pixels,
        unit: &mut Unit,
        mut probe: Option<&mut Probe>,
    ) -> Result<()> {
        let mut resolved = [None; 2];
        for (list, m) in unit.motion.into_iter().enumerate() {
            if let Some(m) = m {
                let entry =
                    self.store
                        .resolve(self.refs, list, self.refs.slot(self.at.rows, m.index))?;
                let reference = entry.picture;
                if reference.geometry.width != pixels.geometry.width
                    || reference.geometry.height != pixels.geometry.height
                    || reference.geometry.bit_depth != pixels.geometry.bit_depth
                    || reference.geometry.chroma != pixels.geometry.chroma
                {
                    return Err(Invalid("reference geometry"));
                }
                if !reference.available(
                    self.at.rows,
                    self.refs.target_rows(self.at.rows, list, m.index),
                ) {
                    return Err(Invalid("incomplete field reference"));
                }
                resolved[list] = Some((entry, m));
            }
        }
        if resolved.iter().all(Option::is_none) {
            return Err(Invalid("empty prediction lists"));
        }
        unit.weighting = self.weights(resolved, pixels.geometry.precision().extra_bits)?;
        for (component, out) in pixels.planes.iter_mut().enumerate() {
            let grid = pixels.geometry.grid(component);
            let chroma = grid.subsampled();
            let rect = grid.component(unit.rect);
            let x0 = rect.x as usize;
            let y0 = rect.y as usize;
            let width = rect.width as usize;
            let height = rect.height as usize;
            let mut capture = probe.as_deref_mut().map(|p| &mut p.planes[component]);
            let weights = Blend::new(unit.weighting, component, resolved);
            let precision = if chroma { 3 } else { 2 };
            let denominator = 1u8 << precision;
            let inputs: [_; 2] = std::array::from_fn(|list| {
                resolved[list].map(|(reference, motion)| {
                    let target = self.refs.target_rows(self.at.rows, list, motion.index);
                    // Represent both axes in eighths for bilinear chroma.
                    // With 4:2:2, one vertical quarter-pel spans two eighths.
                    let [x, mut y] = motion.vector.map(i32::from);
                    // Table 8-10. Top and bottom 4:2:0 fields have
                    // different chroma siting, even with zero luma motion.
                    if grid.y == 1 {
                        y += self.at.rows.chroma_adjustment(target);
                    }
                    let displacement =
                        [x << (precision - 2 - grid.x), y << (precision - 2 - grid.y)];
                    let base = displacement.map(|q| q >> precision);
                    let phase = displacement.map(|q| (q as u8) & (denominator - 1));
                    (reference.picture, motion, base, phase, target)
                })
            });
            for y in y0..y0 + height {
                for x in x0..x0 + width {
                    let mut predictors = [0; 2];
                    let selected = capture
                        .as_ref()
                        .is_some_and(|p| p.point == (x as u32, y as u32));
                    for (list, input) in inputs.iter().enumerate() {
                        let Some(&(reference, motion, base, phase, target)) = input.as_ref() else {
                            continue;
                        };
                        let mut reads = Vec::new();
                        let mut grid = Grid {
                            plane: reference.plane(component, out),
                            rows: target,
                            x: x as i32 + base[0],
                            y: y as i32 + base[1],
                            reads: selected.then_some(&mut reads),
                        };
                        let interpolated = if chroma {
                            grid.chroma(phase)
                        } else {
                            grid.luma(phase)
                        };
                        predictors[list] = interpolated;
                        if selected && let Some(p) = &mut capture {
                            p.inputs.push(Input {
                                source: Source::Inter {
                                    list,
                                    picture: reference.id,
                                    geometry: reference.geometry,
                                    motion,
                                    phase,
                                    denominator,
                                    interpolated: interpolated as u16,
                                },
                                reads,
                            });
                        }
                    }
                    out.samples[self.at.rows.physical(y) * out.width + x] =
                        weights.combine(predictors, out.precision.max());
                }
            }
        }
        Ok(())
    }
}

struct Blend {
    weights: [i32; 2],
    shift: u8,
    bias: i32,
    offset: i32,
}

impl Blend {
    fn new(mode: Weighting, component: usize, refs: Resolved<'_>) -> Self {
        let bi = refs.iter().all(Option::is_some);
        let (weights, shift, offset) = match mode {
            Weighting::Default => (refs.map(|r| i32::from(r.is_some())), u8::from(bi), 0),
            Weighting::Implicit(weights) => (weights, 6, 0),
            Weighting::Explicit(lists) => {
                let entries = lists.map(|l| l.map(|p| p[component]));
                let weights = entries.map(|x| x.map_or(0, |w| w.weight));
                let shift = entries[0].or(entries[1]).map_or(0, |w| w.denominator) + u8::from(bi);
                let sum = entries.iter().flatten().map(|w| w.offset).sum::<i32>();
                (weights, shift, if bi { (sum + 1) >> 1 } else { sum })
            }
        };
        Self {
            weights,
            shift,
            bias: (1 << shift) >> 1,
            offset,
        }
    }

    fn combine(&self, [a, b]: [i32; 2], max: i32) -> u16 {
        let total = self.weights[0] * a + self.weights[1] * b + self.bias;
        ((total >> self.shift) + self.offset).clamp(0, max) as u16
    }
}

struct Grid<'a> {
    plane: &'a Plane,
    rows: Rows,
    x: i32,
    y: i32,
    reads: Option<&'a mut Vec<Read>>,
}

const FIR: [i32; 6] = [1, -5, 20, 20, -5, 1];

impl Grid<'_> {
    fn get(&mut self, dx: i32, dy: i32, role: Role) -> i32 {
        let requested = (self.x + dx, self.y + dy);
        let px = requested.0.clamp(0, self.plane.width as i32 - 1);
        let height = self.plane.height >> u8::from(self.rows.field());
        let py = requested.1.clamp(0, height as i32 - 1);
        let line = self.rows.physical(py as usize);
        let value = self.plane.at(px as usize, line);
        if let Some(reads) = &mut self.reads {
            reads.push(Read {
                at: (px as u32, line as u32),
                value,
                role,
                extended_from: ((px, py) != requested).then(|| {
                    (
                        requested.0,
                        (requested.1 << u8::from(self.rows.field())) + self.rows.physical(0) as i32,
                    )
                }),
            });
        }
        i32::from(value)
    }

    fn chroma(&mut self, [u, v]: [u8; 2]) -> i32 {
        let (u, v) = (i32::from(u), i32::from(v));
        let mut sum = 32;
        for (y, b) in [8 - v, v].into_iter().enumerate() {
            for (x, a) in [8 - u, u].into_iter().enumerate() {
                let role = if a * b == 0 {
                    Role::LoadedOnly
                } else {
                    Role::Bilinear([a as i16, b as i16])
                };
                sum += a * b * self.get(x as i32, y as i32, role);
            }
        }
        sum >> 6
    }

    fn half(&mut self, horizontal: bool, line: i32) -> i32 {
        let mut total = 16;
        for (i, weight) in FIR.into_iter().enumerate() {
            let tap = i as i32 - 2;
            let value = if horizontal {
                self.get(tap, line, Role::Horizontal(weight as i16))
            } else {
                self.get(line, tap, Role::Vertical(weight as i16))
            };
            total += weight * value;
        }
        (total >> 5).clamp(0, self.plane.precision.max())
    }

    /// For a quarter offset on one axis, derive the companion half-pel
    /// from the same six rows or columns, with independent rounding.
    fn diagonal(&mut self, u: u8, v: u8) -> i32 {
        let mut total = 512;
        let mut companion = 16;
        for (y, b) in FIR.into_iter().enumerate() {
            let dy = y as i32 - 2;
            for (x, a) in FIR.into_iter().enumerate() {
                let dx = x as i32 - 2;
                let row = v != 2 && dy == i32::from(v == 3);
                let column = u != 2 && dx == i32::from(u == 3);
                let weights = [a as i16, b as i16];
                let role = if row || column {
                    Role::Shared(weights)
                } else {
                    Role::Diagonal(weights)
                };
                let value = self.get(dx, dy, role);
                total += a * b * value;
                if row {
                    companion += a * value;
                }
                if column {
                    companion += b * value;
                }
            }
        }
        let d = (total >> 10).clamp(0, self.plane.precision.max());
        if (u, v) == (2, 2) {
            d
        } else {
            (d + (companion >> 5).clamp(0, self.plane.precision.max()) + 1) >> 1
        }
    }

    fn luma(&mut self, [u, v]: [u8; 2]) -> i32 {
        let a = i32::from(u == 3);
        let b = i32::from(v == 3);
        match (u, v) {
            (0, 0) => self.get(0, 0, Role::Full),
            (0, 2) => self.half(false, 0),
            (2, 0) => self.half(true, 0),
            (0, _) => (self.get(0, b, Role::Full) + self.half(false, 0) + 1) >> 1,
            (_, 0) => (self.get(a, 0, Role::Full) + self.half(true, 0) + 1) >> 1,
            (2, _) | (_, 2) => self.diagonal(u, v),
            _ => (self.half(true, b) + self.half(false, a) + 1) >> 1,
        }
    }
}
