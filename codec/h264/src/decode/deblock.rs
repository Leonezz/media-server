//! In-loop filtering of frame-coded macroblocks (H.264 §8.7). Edges are
//! visited in increasing CurrMbAddr order, vertical before horizontal. Each
//! invocation snapshots its inputs before writing either side of the edge.

use super::{
    Filter, Input, Macroblock, Pixels, Plane, PlaneSample, Precision, Read, Result, Role,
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
    outer: bool,
) -> u8 {
    if p.mode.intra() || q.mode.intra() {
        return if outer { 4 } else { 3 };
    }
    if nonzero(p, pi) || nonzero(q, qi) {
        return 2;
    }
    // Slots in different slices need not identify the same picture. A B
    // edge is seamless if either pairing matches all pictures and vectors.
    let close = |a: usize, b: usize| match (p.cells[pi].motion[a], q.cells[qi].motion[b]) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            let left = picture.slices[p.slice_index as usize].lists[a][usize::from(x.index)];
            let right = picture.slices[q.slice_index as usize].lists[b][usize::from(y.index)];
            left == right
                && x.vector[0].abs_diff(y.vector[0]) < 4
                && x.vector[1].abs_diff(y.vector[1]) < 4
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
}

impl Lane {
    fn filter(&self, plane: &mut Plane, t: &Threshold, probe: Option<&mut PlaneSample>) {
        let step = if self.vertical { 1 } else { plane.width };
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
        let Some(probe) = probe else {
            return;
        };
        let (x, y) = probe.point;
        let at = y as usize * plane.width + x as usize;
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

pub(super) fn picture(
    pixels: &mut Pixels,
    blocks: &[Macroblock],
    picture: &Picture,
    slices: &[SliceInfo],
    mut probe: Option<&mut Probe>,
    cancel: &mut dyn FnMut() -> bool,
) -> Result<()> {
    let geometry = pixels.geometry;
    for address in 0..blocks.len() {
        let addr = geometry.raster_index(address);
        let q = &blocks[addr];
        if address.is_multiple_of(geometry.stride()) {
            check_cancelled(cancel)?;
        }
        let settings = slices[q.slice_index as usize].filter;
        if settings.disable_idc == 1 {
            continue;
        }
        let [x, y] = geometry.origin(addr);
        for vertical in [true, false] {
            let offset = if vertical { 1 } else { geometry.stride() };
            for edge in 0..4 {
                if edge == 0 && (if vertical { x } else { y }) == 0 {
                    continue;
                }
                let p = if edge == 0 { &blocks[addr - offset] } else { q };
                if settings.disable_idc == 2 && p.slice_index != q.slice_index {
                    continue;
                }
                let strengths: [u8; 4] = std::array::from_fn(|segment| {
                    let qi = if vertical {
                        segment * 4 + edge
                    } else {
                        edge * 4 + segment
                    };
                    let pi = if vertical {
                        if edge == 0 { qi + 3 } else { qi - 1 }
                    } else if edge == 0 {
                        qi + 12
                    } else {
                        qi - 4
                    };
                    strength(picture, p, q, pi, qi, edge == 0)
                });
                if strengths == [0; 4] {
                    continue;
                }
                for (component, plane) in pixels.planes.iter_mut().enumerate() {
                    let grid = geometry.grid(component);
                    let (across, along) = if vertical {
                        (grid.x, grid.y)
                    } else {
                        (grid.y, grid.x)
                    };
                    // 4:2:2 retains all four horizontal chroma edges,
                    // including when luma uses 8×8 transforms.
                    let alternate = if !grid.subsampled() {
                        q.transform_8x8 == Some(true)
                    } else {
                        across != 0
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
                    for lane in 0..(16 >> along) {
                        let bs = strengths[lane >> (2 - along)];
                        if bs == 0 {
                            continue;
                        }
                        let rel = edge * (4 >> across);
                        let (dx, dy) = if vertical { (rel, lane) } else { (lane, rel) };
                        let invocation = Lane {
                            x: (x >> grid.x) + dx,
                            y: (y >> grid.y) + dy,
                            vertical,
                            strength: bs,
                            order: (addr * 128 + usize::from(!vertical) * 64 + edge * 16 + lane)
                                as u64,
                        };
                        invocation.filter(
                            plane,
                            &t,
                            probe.as_mut().map(|p| &mut p.planes[component]),
                        );
                    }
                }
            }
        }
    }
    Ok(())
}
