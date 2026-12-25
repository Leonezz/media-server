//! In-loop filtering of frame and field macroblocks (H.264 §8.7). Edges are
//! visited in increasing CurrMbAddr order, vertical before horizontal. Each
//! invocation snapshots its inputs before writing either side of the edge.

use super::{
    Filter, Input, Macroblock, Pixels, Plane, PlaneSample, Precision, Read, Result, Role, Rows,
    SliceInfo, Source, check_cancelled, probe::Probe,
};
use crate::picture::Picture;

// Tables 8-16, 8-17. Omit the all-zero prefix at indexA/B < 16.
const ALPHA: [i32; 36] = [
    4, 4, 5, 6, 7, 8, 9, 10, 12, 13, 15, 17, 20, 22, 25, 28, 32, 36, 40, 45, 50, 56, 63, 71, 80,
    90, 101, 113, 127, 144, 162, 182, 203, 226, 255, 255,
];
const BETA: [i32; 36] = [
    2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14,
    15, 15, 16, 16, 17, 17, 18, 18,
];
#[rustfmt::skip]
const CLIP: [[i32;36];3] = [
    [0,0,0,0,0,0,0,1,1,1, 1,1,1,1,1,1,1,2,2,2,2,3,3,3,4,4,4,5,6,6,7,8,9,10,11,13],
    [0,0,0,0,0,1,1,1,1,1, 1,1,1,1,1,2,2,2,2,3,3,3,4,4,5,5,6,7,8,8,10,11,12,13,15,17],
    [0,1,1,1,1,1,1,1,1,1, 1,2,2,2,2,3,3,3,4,4,4,5,6,6,7,8,9,10,11,13,14,16,18,20,23,25],
];

fn nonzero(mb: &Macroblock, index: usize) -> bool {
    if mb.transform_8x8 != Some(true) {
        return mb.nonzero[0][index] != 0;
    }
    let start = index & 10;
    [0, 1, 4, 5]
        .into_iter()
        .any(|offset| mb.nonzero[0][start + offset] != 0)
}

fn strength(
    picture: &Picture,
    p: &Macroblock,
    q: &Macroblock,
    pi: usize,
    qi: usize,
    strong: bool,
) -> u8 {
    if p.mode.intra() || q.mode.intra() {
        return if strong { 4 } else { 3 };
    }
    if nonzero(p, pi) || nonzero(q, qi) {
        return 2;
    }
    if p.field_coded != q.field_coded {
        return 1;
    }
    // Slots in different slices need not identify the same picture. A B
    // edge is seamless if either pairing matches all pictures and vectors.
    let close = |a: usize, b: usize| match (p.cells[pi].motion[a], q.cells[qi].motion[b]) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            let left = &picture.slices[p.slice_index as usize];
            let right = &picture.slices[q.slice_index as usize];
            left.lists[a][usize::from(left.slot(p.rows(), x.index))]
                == right.lists[b][usize::from(right.slot(q.rows(), y.index))]
                && left.target_rows(p.rows(), a, x.index) == right.target_rows(q.rows(), b, y.index)
                && x.vector[0].abs_diff(y.vector[0]) < 4
                && x.vector[1].abs_diff(y.vector[1]) < if p.field_coded { 2 } else { 4 }
        }
        _ => false,
    };
    u8::from(!((close(0, 0) && close(1, 1)) || (close(0, 1) && close(1, 0))))
}

struct Threshold {
    precision: Precision,
    alpha: i32,
    beta: i32,
    index: usize,
    chroma: bool,
}

impl Threshold {
    fn new(
        filter: Filter,
        component: usize,
        p: &Macroblock,
        q: &Macroblock,
        precision: Precision,
        chroma: bool,
    ) -> Option<Self> {
        let average = (p.qp[component] + q.qp[component] + 1) >> 1;
        let index = |offset: i8| {
            (average + offset)
                .min(51)
                .checked_sub(16)
                .and_then(|i| usize::try_from(i).ok())
        };
        let a = index(filter.alpha_c0)?;
        let b = index(filter.beta)?;
        Some(Self {
            precision,
            alpha: ALPHA[a] << precision.extra_bits,
            beta: BETA[b] << precision.extra_bits,
            index: a,
            chroma,
        })
    }

    fn apply(&self, samples: &mut [i32; 8], bs: u8) -> bool {
        let [p3, p2, p1, p0, q0, q1, q2, q3] = *samples;
        if (p0 - q0).abs() >= self.alpha
            || (p1 - p0).abs() >= self.beta
            || (q1 - q0).abs() >= self.beta
        {
            return false;
        }
        let flat_p = !self.chroma && (p2 - p0).abs() < self.beta;
        let flat_q = !self.chroma && (q2 - q0).abs() < self.beta;
        if bs == 4 {
            let smooth = (p0 - q0).abs() < (self.alpha >> 2) + 2;
            if flat_p && smooth {
                samples[3] = (p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3;
                samples[2] = (p2 + p1 + p0 + q0 + 2) >> 2;
                samples[1] = (2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3;
            } else {
                samples[3] = (2 * p1 + p0 + q1 + 2) >> 2;
            }
            if flat_q && smooth {
                samples[4] = (q2 + 2 * q1 + 2 * q0 + 2 * p0 + p1 + 4) >> 3;
                samples[5] = (q2 + q1 + q0 + p0 + 2) >> 2;
                samples[6] = (2 * q3 + 3 * q2 + q1 + q0 + p0 + 4) >> 3;
            } else {
                samples[4] = (2 * q1 + q0 + p1 + 2) >> 2;
            }
        } else {
            let base = CLIP[usize::from(bs - 1)][self.index] << self.precision.extra_bits;
            let bound = base + i32::from(self.chroma) + i32::from(flat_p) + i32::from(flat_q);
            let delta = ((4 * (q0 - p0) + p1 - q1 + 4) >> 3).clamp(-bound, bound);
            samples[3] = (p0 + delta).clamp(0, self.precision.max());
            samples[4] = (q0 - delta).clamp(0, self.precision.max());
            let center = (p0 + q0 + 1) >> 1;
            if flat_p {
                samples[2] = p1 + ((p2 + center - 2 * p1) >> 1).clamp(-base, base);
            }
            if flat_q {
                samples[5] = q1 + ((q2 + center - 2 * q1) >> 1).clamp(-base, base);
            }
        }
        true
    }
}

struct Lane {
    x: usize,
    y: usize,
    order: u64,
    vertical: bool,
    strength: u8,
    field_step: bool,
}

impl Lane {
    fn filter(&self, plane: &mut Plane, t: &Threshold, probe: Option<(Rows, &mut PlaneSample)>) {
        let step = if self.vertical {
            1
        } else {
            plane.width << u8::from(self.field_step)
        };
        let center = self.y * plane.width + self.x;
        let radius = if t.chroma { 2 } else { 4 };
        let indices = 4 - radius..4 + radius;
        let index = |i: usize| center + i * step - 4 * step;
        let mut before = [0; 8];
        for i in indices.clone() {
            before[i] = i32::from(plane.samples[index(i)]);
        }
        let mut after = before;
        if !t.apply(&mut after, self.strength) {
            return;
        }
        let reach = if t.chroma {
            1
        } else if self.strength == 4 {
            3
        } else {
            2
        };
        for i in 4 - reach..4 + reach {
            plane.samples[index(i)] = after[i] as u16;
        }
        let Some((rows, probe)) = probe else {
            return;
        };
        let (x, y) = probe.point;
        let at = rows.physical(y as usize) * plane.width + x as usize;
        let Some(chosen) = (4 - reach..4 + reach).find(|&i| index(i) == at) else {
            return;
        };
        let reads = indices
            .map(|i| {
                let pos = index(i);
                Read {
                    at: ((pos % plane.width) as u32, (pos / plane.width) as u32),
                    value: before[i] as u16,
                    extended_from: None,
                    role: if self.strength != 4 && matches!(i, 0 | 7) {
                        Role::LoadedOnly
                    } else {
                        Role::Kernel
                    },
                }
            })
            .collect();
        probe.inputs.push(Input {
            source: Source::Deblock {
                vertical: self.vertical,
                edge: (self.x as u32, self.y as u32),
                order: self.order,
                strength: self.strength,
                before: before[chosen] as u16,
                after: after[chosen] as u16,
            },
            reads,
        });
    }
}

// A boundary may touch two different macroblocks on its p side.
// Keep each side's QP, slice availability and strength together.
#[derive(Clone, Copy)]
enum Portion {
    Whole,
    // A frame macroblock meets a field pair on its left.
    Alternate(usize),
    // A field macroblock meets a frame pair on its left.
    Half(usize),
    // A frame pair below a field pair is filtered twice, one field at a time.
    Horizontal(usize),
}

#[derive(Clone, Copy)]
struct Edge<'a> {
    p: &'a Macroblock,
    q: &'a Macroblock,
    vertical: bool,
    edge: usize,
    portion: Portion,
}

impl<'a> Edge<'a> {
    // §8.7. Return one invocation for an ordinary boundary or two
    // ordered invocations when the adjoining macroblock pair is split.
    fn parts(
        blocks: &'a [Macroblock],
        index: usize,
        stride: usize,
        vertical: bool,
        edge: usize,
    ) -> [Option<Self>; 2] {
        let q = &blocks[index];
        let row = index / stride;
        let make = |slot: usize, portion| {
            Some(Self {
                p: &blocks[slot],
                q,
                vertical,
                edge,
                portion,
            })
        };
        if edge != 0 {
            return [make(index, Portion::Whole), None];
        }
        let top = index - (row % 2) * stride;
        if vertical {
            if index.is_multiple_of(stride) {
                return [None; 2];
            }
            if blocks[index - 1].field_coded == q.field_coded {
                return [make(index - 1, Portion::Whole), None];
            }
            return [0, 1].map(|n| {
                make(
                    top - 1 + n * stride,
                    if q.field_coded {
                        Portion::Half(n)
                    } else {
                        Portion::Alternate(n)
                    },
                )
            });
        }
        if q.field_coded {
            if top < 2 * stride {
                return [None; 2];
            }
            let above = if blocks[top - stride].field_coded {
                index - 2 * stride
            } else {
                top - stride
            };
            [make(above, Portion::Whole), None]
        } else if row == 0 {
            [None; 2]
        } else if blocks[index - stride].field_coded {
            [0, 1].map(|n| make(index - (2 - n) * stride, Portion::Horizontal(n)))
        } else {
            [make(index - stride, Portion::Whole), None]
        }
    }

    fn strengths(self, picture: &Picture) -> [u8; 16] {
        let Self {
            p,
            q,
            edge,
            vertical,
            portion,
        } = self;
        let mut result = [0; 16];
        let width = if matches!(portion, Portion::Half(_)) {
            2
        } else {
            4
        };
        for (i, chunk) in result.chunks_exact_mut(width).enumerate() {
            let lane = i * width;
            let (pi, qi) = if vertical {
                let qi = 4 * (lane / 4) + edge;
                let pi = match portion {
                    Portion::Half(_) => 4 * ((lane / 2) % 4) + 3,
                    Portion::Alternate(_) => {
                        4 * ((lane / 2 + 8 * (q.address as usize % 2)) / 4) + 3
                    }
                    _ if edge == 0 => qi + 3,
                    _ => qi - 1,
                };
                (pi, qi)
            } else {
                let qi = 4 * edge + lane / 4;
                (if edge == 0 { qi + 12 } else { qi - 4 }, qi)
            };
            let strong = edge == 0 && (vertical || !(p.field_coded || q.field_coded));
            chunk.fill(strength(picture, p, q, pi, qi, strong));
        }
        result
    }

    fn owns(self, lane: usize, count: usize) -> bool {
        match self.portion {
            Portion::Alternate(n) => lane % 2 == n,
            Portion::Half(n) => lane / (count / 2) == n,
            _ => true,
        }
    }

    fn filter(
        self,
        pixels: &mut Pixels,
        settings: Filter,
        picture: &Picture,
        [x, origin_y]: [usize; 2],
        mut probe: Option<&mut Probe>,
    ) {
        let Self {
            p,
            q,
            edge,
            vertical,
            portion,
        } = self;
        let geometry = pixels.geometry;
        let rows = q.rows();
        let address = q.address as usize;
        if settings.disable_idc == 2 && p.slice_index != q.slice_index {
            return;
        }
        let strengths = self.strengths(picture);
        if strengths == [0; 16] {
            return;
        }
        let pass = if let Portion::Horizontal(n) = portion {
            n
        } else {
            0
        };
        let field_step = q.field_coded || matches!(portion, Portion::Horizontal(_));
        for (component, plane) in pixels.planes.iter_mut().enumerate() {
            let grid = geometry.grid(component);
            let (across, along) = if vertical {
                (grid.x, grid.y)
            } else {
                (grid.y, grid.x)
            };
            // Retain every horizontal 4:2:2 chroma edge even if
            // the corresponding luma block has an 8×8 transform.
            let alternate = if grid.subsampled() {
                across != 0
            } else {
                q.transform_8x8 == Some(true)
            };
            if alternate && edge % 2 == 1 {
                continue;
            }
            let Some(t) = Threshold::new(
                settings,
                component,
                p,
                q,
                geometry.precision(),
                grid.subsampled(),
            ) else {
                continue;
            };
            let count = 16 >> along;
            for lane in 0..count {
                if !self.owns(lane, count) {
                    continue;
                }
                // Chroma uses the co-sited luma strength from
                // the same field (§8.7.2).
                let bs = strengths[lane << along];
                if bs == 0 {
                    continue;
                }
                let rel = edge * (4 >> across);
                let (dx, dy) = if vertical { (rel, lane) } else { (lane, rel) };
                let invocation = Lane {
                    x: (x >> grid.x) + dx,
                    y: rows.physical((origin_y >> grid.y) + dy) + pass,
                    vertical,
                    field_step,
                    strength: bs,
                    order: (address * 256
                        + usize::from(!vertical) * 128
                        + edge * 32
                        + pass * 16
                        + lane) as u64,
                };
                invocation.filter(
                    plane,
                    &t,
                    probe.as_mut().map(|p| (p.rows, &mut p.planes[component])),
                );
            }
        }
    }
}

pub(super) fn picture(
    pixels: &mut Pixels,
    blocks: &[Macroblock],
    picture: &Picture,
    slices: &[SliceInfo],
    field: Option<crate::picture::Parity>,
    mut probe: Option<&mut Probe>,
    cancel: &mut dyn FnMut() -> bool,
) -> Result<()> {
    let geometry = pixels.geometry;
    let count = blocks.len() >> usize::from(field.is_some());
    if (0..count).any(|addr| blocks[geometry.raster(addr, field)].slice_index == u32::MAX) {
        return Err(super::DecodeError::Invalid("missing macroblocks"));
    }
    check_cancelled(cancel)?;
    if let Some(p) = probe.as_mut() {
        if field.is_some_and(|parity| p.display.1 as usize % 2 != parity as usize) {
            probe = None
        } else {
            p.before_filter(pixels)
        }
    }
    for address in 0..count {
        let addr = geometry.raster(address, field);
        let q = &blocks[addr];
        if address.is_multiple_of(geometry.stride()) {
            check_cancelled(cancel)?;
        }
        let settings = slices[q.slice_index as usize].filter;
        if settings.disable_idc == 1 {
            continue;
        }
        let origin = geometry.origin(addr, q.field_coded);
        for vertical in [true, false] {
            for edge in 0..4 {
                for boundary in Edge::parts(blocks, addr, geometry.stride(), vertical, edge)
                    .into_iter()
                    .flatten()
                {
                    boundary.filter(pixels, settings, picture, origin, probe.as_deref_mut());
                }
            }
        }
    }
    Ok(())
}
