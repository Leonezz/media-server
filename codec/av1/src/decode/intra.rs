//! AV1 §7.11.2 intra prediction and §7.11.5 chroma from luma.
//! Prediction uses the already reconstructed, unfiltered neighbours of
//! this transform, including those of smaller transforms in the same block.

mod directional;
mod tables;

use super::{
    Contributor, Frame, Plane, PredictionDetail, PredictionError, Read, Tap,
    frame::Area,
    inspect::Recording,
    probe::Probe,
    tiles::{Edges, Leaf, TileError, Transform},
};
use tables::{INTRA_FILTER_TAPS, MODE_TO_ANGLE};

const DC_PRED: u8 = 0;
const V_PRED: u8 = 1;
const H_PRED: u8 = 2;
const D67_PRED: u8 = 8;
const SMOOTH_PRED: u8 = 9;
const SMOOTH_V_PRED: u8 = 10;
const SMOOTH_H_PRED: u8 = 11;
const UV_CFL_PRED: u8 = 13;
const II_DC_PRED: u8 = 0;
const II_V_PRED: u8 = 1;
const II_H_PRED: u8 = 2;

wire_codec::value_table! {
    pub(super) ChromaPrediction, "av1.uv_mode", media_standards::AV1, "6.10.6",
    [
        (Exact(DC_PRED as u64), Assigned, "DC_PRED", "Predict the block from the mean of available edge samples."),
        (Exact(V_PRED as u64), Assigned, "V_PRED", "Predict vertically."),
        (Exact(H_PRED as u64), Assigned, "H_PRED", "Predict horizontally."),
        (Exact(3), Assigned, "D45_PRED", "Predict at a base angle of 45 degrees."),
        (Exact(4), Assigned, "D135_PRED", "Predict at a base angle of 135 degrees."),
        (Exact(5), Assigned, "D113_PRED", "Predict at a base angle of 113 degrees."),
        (Exact(6), Assigned, "D157_PRED", "Predict at a base angle of 157 degrees."),
        (Exact(7), Assigned, "D203_PRED", "Predict at a base angle of 203 degrees."),
        (Exact(D67_PRED as u64), Assigned, "D67_PRED", "Predict at a base angle of 67 degrees."),
        (Exact(SMOOTH_PRED as u64), Assigned, "SMOOTH_PRED", "Smooth in both directions."),
        (Exact(SMOOTH_V_PRED as u64), Assigned, "SMOOTH_V_PRED", "Smooth vertically."),
        (Exact(SMOOTH_H_PRED as u64), Assigned, "SMOOTH_H_PRED", "Smooth horizontally."),
        (Exact(12), Assigned, "PAETH_PRED", "Select the edge sample closest to the planar estimate."),
        (Exact(UV_CFL_PRED as u64), Assigned, "UV_CFL_PRED", "Predict chroma from reconstructed luma."),
    ]
}

// The luma modes share the same codes up to, but excluding, chroma from luma.
pub(super) struct LumaPrediction;

impl wire_codec::InspectValues for LumaPrediction {
    const TABLE: &'static wire_codec::ValueTable = &wire_codec::ValueTable::new(
        "av1.y_mode",
        ChromaPrediction::TABLE.refs,
        ChromaPrediction::TABLE
            .entries()
            .split_at(UV_CFL_PRED as usize)
            .0,
    );
}

wire_codec::value_table! {
    pub(super) InterIntraMode, "av1.interintra_mode", media_standards::AV1, "6.10.27",
    [
        (Exact(II_DC_PRED as u64), Assigned, "II_DC_PRED", "Blend with DC prediction."),
        (Exact(II_V_PRED as u64), Assigned, "II_V_PRED", "Blend with vertical prediction."),
        (Exact(II_H_PRED as u64), Assigned, "II_H_PRED", "Blend with horizontal prediction."),
        (Exact(3), Assigned, "II_SMOOTH_PRED", "Blend with smooth prediction."),
    ]
}

pub(super) fn round2(v: i32, bits: u32) -> i32 {
    (v + ((1 << bits) >> 1)) >> bits
}

fn round2_signed(v: i32, bits: u32) -> i32 {
    if v < 0 {
        -round2(-v, bits)
    } else {
        round2(v, bits)
    }
}

fn sm_weights(log2: u32) -> &'static [i32] {
    match log2 {
        2 => &tables::SM4,
        3 => &tables::SM8,
        4 => &tables::SM16,
        5 => &tables::SM32,
        6 => &tables::SM64,
        _ => &[],
    }
}

struct Neighbors<'a> {
    plane: &'a Plane,
    r: Area,
    max: i32,
    extent: [usize; 2],
    edges: Edges,
}

impl<'a> Neighbors<'a> {
    fn new(frame: &'a Frame, r: Area, edges: Edges) -> Self {
        // A coding edge ends at the padded mi boundary, not the visible
        // width or the implementation's wider surface allocation.
        let extent = [
            (frame.width.next_multiple_of(8) >> r.sx).saturating_sub(r.x),
            (frame.height.next_multiple_of(8) >> r.sy).saturating_sub(r.y),
        ];
        Self {
            plane: &frame.planes[r.plane],
            r,
            max: (1 << frame.bit_depth) - 1,
            extent,
            edges,
        }
    }

    // Index -1 denotes the shared corner. The requested coordinate survives
    // clamping, including a fallback to the opposite edge at a tile boundary.
    fn edge(&self, top: bool, k: i32, emit: &mut impl FnMut(Read)) -> i32 {
        let Area { x, y, w, h, .. } = self.r;
        let e = self.edges;
        let above = e.above && y > 0;
        let left = e.left && x > 0;
        let want = if top {
            (x as i32 + k, y as i32 - 1)
        } else {
            (x as i32 - 1, y as i32 + k)
        };
        let (tap, at) = if k < 0 && above && left {
            (Tap::Corner, (x - 1, y - 1))
        } else if above && (top || !left) {
            let end = (w << usize::from(e.top_right))
                .min(self.extent[0])
                .saturating_sub(1);
            (
                Tap::Top,
                (
                    x + if top { (k.max(0) as usize).min(end) } else { 0 },
                    y - 1,
                ),
            )
        } else if left {
            let end = (h << usize::from(e.bottom_left))
                .min(self.extent[1])
                .saturating_sub(1);
            (
                Tap::Left,
                (
                    x - 1,
                    y + if top { 0 } else { (k.max(0) as usize).min(end) },
                ),
            )
        } else {
            let middle = (self.max + 1) >> 1;
            let (role, value) = if k < 0 {
                (Tap::Corner, middle)
            } else if top {
                (Tap::Top, middle - 1)
            } else {
                (Tap::Left, middle + 1)
            };
            emit(Read::fallback(role, value));
            return value;
        };
        let value = self.plane.at(at.0, at.1);
        emit(Read::sample(at, want, tap, value));
        i32::from(value)
    }

    fn dc(&self, emit: &mut impl FnMut(Read)) -> i32 {
        let w = if self.edges.above { self.r.w } else { 0 };
        let h = if self.edges.left { self.r.h } else { 0 };
        let count = (w + h) as i32;
        if count == 0 {
            let middle = (self.max + 1) >> 1;
            emit(Read::fallback(Tap::Center, middle));
            return middle;
        }
        let mut sum = 0;
        for i in 0..w {
            sum += self.edge(true, i as i32, emit);
        }
        for i in 0..h {
            sum += self.edge(false, i as i32, emit);
        }
        (sum + count / 2) / count
    }

    fn spatial(&self, mode: u8, x: usize, y: usize, emit: &mut impl FnMut(Read)) -> i32 {
        let Area { w, h, .. } = self.r;
        if (SMOOTH_PRED..=SMOOTH_H_PRED).contains(&mode) {
            let mut sum = 0;
            if mode != SMOOTH_H_PRED {
                let weight = sm_weights(h.ilog2())[y];
                sum += weight * self.edge(true, x as i32, emit)
                    + (256 - weight) * self.edge(false, h as i32 - 1, emit);
            }
            if mode != SMOOTH_V_PRED {
                let weight = sm_weights(w.ilog2())[x];
                sum += weight * self.edge(false, y as i32, emit)
                    + (256 - weight) * self.edge(true, w as i32 - 1, emit);
            }
            return round2(sum, if mode == SMOOTH_PRED { 9 } else { 8 });
        }
        let left = self.edge(false, y as i32, emit);
        let top = self.edge(true, x as i32, emit);
        let corner = self.edge(true, -1, emit);
        let estimate = left + top - corner;
        [left, top, corner]
            .into_iter()
            .min_by_key(|&v| (estimate - v).abs())
            .unwrap()
    }

    fn predict(&self, mode: u8, delta: i8, out: &mut [i32]) {
        match mode {
            DC_PRED | UV_CFL_PRED => out.fill(self.dc(&mut |_| {})),
            V_PRED..=D67_PRED => directional::predict(self, angle(mode, delta), out),
            _ => {
                for (i, v) in out.iter_mut().enumerate() {
                    *v = self.spatial(mode, i % self.r.w, i / self.r.w, &mut |_| {});
                }
            }
        }
    }

    // The seven filter inputs are shared within a 4×2 patch. Interior
    // samples come from earlier predictions, before adding any residual.
    fn filter_inputs<E>(
        &self,
        x: usize,
        y: usize,
        prior: impl Fn(usize, usize) -> Result<i32, E>,
        weights: &[i32; 7],
        emit: &mut impl FnMut(Read),
    ) -> Result<[i32; 7], E> {
        let (col, row) = ((x & !3) as i32, (y & !1) as i32);
        let mut values = [0; 7];
        for (k, value) in values.iter_mut().enumerate() {
            if weights[k] == 0 {
                continue;
            }
            let (a, b) = if k < 5 {
                (col + k as i32 - 1, row - 1)
            } else {
                (col - 1, row + k as i32 - 5)
            };
            *value = if b < 0 {
                self.edge(true, a, emit)
            } else if a < 0 {
                self.edge(false, b, emit)
            } else {
                let (u, v) = (a as usize, b as usize);
                let value = prior(u, v)?;
                let at = (self.r.x + u, self.r.y + v);
                emit(Read::sample(
                    at,
                    (at.0 as i32, at.1 as i32),
                    Tap::Kernel,
                    value as u16,
                ));
                value
            };
        }
        Ok(values)
    }

    fn filtered(&self, weights: &[i32; 7], values: [i32; 7]) -> i32 {
        let sum = weights.iter().zip(values).map(|(&w, v)| w * v).sum();
        round2_signed(sum, 4).clamp(0, self.max)
    }

    fn recursive(&self, mode: u8, out: &mut [i32]) {
        for y in (0..self.r.h).step_by(2) {
            for x in (0..self.r.w).step_by(4) {
                let Ok(values) = self.filter_inputs(
                    x,
                    y,
                    |u, v| Ok::<_, std::convert::Infallible>(out[v * self.r.w + u]),
                    &[1; 7],
                    &mut |_| {},
                );
                for (k, weights) in INTRA_FILTER_TAPS[mode as usize].iter().enumerate() {
                    out[(y + k / 4) * self.r.w + x + k % 4] = self.filtered(weights, values);
                }
            }
        }
    }
}

fn angle(mode: u8, delta: i8) -> i32 {
    MODE_TO_ANGLE[mode as usize] + 3 * i32::from(delta)
}

// Return the Q3 transform mean and expose each native luma footprint as it
// is read. Reconstruction stores the sums, inspection keeps the selected
// one and its sources, without materializing another predictor surface.
fn luma(
    frame: &Frame,
    r: Area,
    edges: Edges,
    mut sample: impl FnMut(usize, i32),
    mut emit: impl FnMut(usize, Read),
) -> i32 {
    // §7.11.5. The luma footprint is 1x1, 2x1 or 2x2. Clamp its
    // origin to the most recently reconstructed luma transform.
    let mx = (edges.max_luma[0] as usize).saturating_sub(1 << r.sx);
    let my = (edges.max_luma[1] as usize).saturating_sub(1 << r.sy);
    let mut total = 0;
    for i in 0..r.w * r.h {
        let (x, y) = ((r.x + i % r.w) << r.sx, (r.y + i / r.w) << r.sy);
        let mut sum = 0;
        for dy in 0..=r.sy {
            for dx in 0..=r.sx {
                let at = (x.min(mx) + dx, y.min(my) + dy);
                let value = frame.planes[0].at(at.0, at.1);
                let want = ((x + dx) as i32, (y + dy) as i32);
                emit(i, Read::sample(at, want, Tap::Kernel, value));
                sum += i32::from(value);
            }
        }
        sum <<= 3 - r.sx - r.sy;
        sample(i, sum);
        total += sum;
    }
    round2(total, r.w.ilog2() + r.h.ilog2())
}

fn cfl_delta(alpha: i32, sample: i32, mean: i32) -> i32 {
    round2_signed(alpha * (sample - mean), 6)
}

pub(super) fn predict(
    frame: &Frame,
    b: &Leaf,
    tx: &Transform,
    out: &mut [i32],
    mut recording: Option<&mut Recording>,
) -> Result<(), TileError> {
    let r = Area::transform(tx, frame.color);
    let plane = r.plane;
    let sub = usize::from(plane > 0);
    if b.palette[sub] != 0 {
        let palette = b
            .palette_data
            .as_ref()
            .ok_or(TileError::Invalid("missing palette"))?;
        let rect = Area::block(b, plane, frame.color);
        for (i, sample) in out.iter_mut().enumerate() {
            let (x, y) = (r.x + i % r.w, r.y + i / r.w);
            let pos = (y - rect.y) * rect.w + x - rect.x;
            let index = *palette.indices[sub]
                .get(pos)
                .filter(|&&k| k < b.palette[sub])
                .ok_or(TileError::Invalid("palette color index"))?;
            let value = palette.colors[plane][index as usize];
            *sample = i32::from(value);
            if let Some(rec) = recording.as_deref_mut()
                && let Some(cell) = rec.cell_mut(plane, frame.planes[plane].stride, x, y)
            {
                cell.palette_index = index;
                cell.palette_value = value;
            }
        }
        return Ok(());
    }
    let neighbors = Neighbors::new(frame, r, tx.edges);
    if let Some(mode) = b.filter_intra.filter(|_| plane == 0) {
        neighbors.recursive(mode, out);
    } else if plane > 0 && b.modes[sub] == UV_CFL_PRED {
        let average = luma(frame, r, tx.edges, |i, sum| out[i] = sum, |_, _| {});
        let alpha = i32::from(b.cfl[plane - 1]);
        let dc = neighbors.dc(&mut |_| {});
        for v in out {
            *v = (dc + cfl_delta(alpha, *v, average)).clamp(0, neighbors.max);
        }
    } else {
        neighbors.predict(b.modes[sub], b.angles[sub], out);
    }
    Ok(())
}

fn inter_mode(b: &Leaf, plane: usize, kind: u8) -> (u8, Edges) {
    let [left, above] = b.available[usize::from(plane != 0)];
    let edges = Edges {
        left,
        above,
        ..Default::default()
    };
    let mode = match kind {
        II_DC_PRED => DC_PRED,
        II_V_PRED => V_PRED,
        II_H_PRED => H_PRED,
        _ => SMOOTH_PRED,
    };
    (mode, edges)
}

pub(super) fn inter_intra(frame: &Frame, b: &Leaf, region: Area, kind: u8, out: &mut [i32]) {
    let (mode, edges) = inter_mode(b, region.plane, kind);
    Neighbors::new(frame, region, edges).predict(mode, 0, out);
}

pub(super) fn inspect(p: &Probe<'_>, expected: i32) -> Result<Vec<Contributor>, PredictionError> {
    let (b, plane) = (p.block, p.plane);
    let sub = usize::from(plane != 0);
    let frame = &p.samples.before;
    let (r, mode, edges, delta) = if let Some(kind) = b.interintra {
        let (mode, edges) = inter_mode(b, plane, kind);
        (Area::block(b, plane, frame.color), mode, edges, 0)
    } else {
        (
            Area::transform(p.tx, frame.color),
            b.modes[sub],
            p.tx.edges,
            b.angles[sub],
        )
    };
    let n = Neighbors::new(frame, r, edges);
    let (x, y) = (p.x - r.x, p.y - r.y);
    let mut input = Contributor::new(plane);
    let mut emit = |read| {
        if !input.reads.contains(&read) {
            input.reads.push(read);
        }
    };
    let mut extra = None;
    let value = if !b.inter && b.palette[sub] != 0 {
        let index = p.cell.palette_index;
        if index >= b.palette[sub] {
            return Err(PredictionError::Mismatch);
        }
        let value = p.cell.palette_value;
        input.detail = PredictionDetail::Palette { index, value };
        i32::from(value)
    } else if plane == 0
        && let Some(idx) = b.filter_intra
    {
        let weights = &INTRA_FILTER_TAPS[idx as usize][y % 2 * 4 + x % 4];
        input.detail = PredictionDetail::FilterIntra(*weights);
        let prior = |u, v| {
            // The recursive filter only reads previous groups of this transform.
            let cell = p
                .samples
                .cell(plane, r.x + u, r.y + v)
                .ok_or(PredictionError::Unavailable)?;
            Ok(i32::from(cell.prediction))
        };
        let values = n.filter_inputs(x, y, prior, weights, &mut emit)?;
        n.filtered(weights, values)
    } else if plane > 0 && mode == UV_CFL_PRED {
        let dc = n.dc(&mut emit);
        input.detail = PredictionDetail::ChromaDc(dc);
        let mut src = Contributor::new(0);
        let footprint = 1 << (r.sx + r.sy);
        src.reads.reserve_exact(footprint * r.w * r.h);
        let selected_index = y * r.w + x;
        let mut selected = 0;
        let mean = luma(
            frame,
            r,
            edges,
            |i, sum| {
                if i == selected_index {
                    selected = sum;
                }
            },
            |i, mut read| {
                if i == selected_index {
                    read.tap = Tap::Center;
                }
                src.reads.push(read);
            },
        );
        let alpha = i32::from(b.cfl[plane - 1]);
        let delta = cfl_delta(alpha, selected, mean);
        src.reads.rotate_left(footprint * selected_index);
        src.detail = PredictionDetail::Luma {
            alpha,
            selected,
            mean,
            delta,
        };
        extra = Some(src);
        (dc + delta).clamp(0, n.max)
    } else {
        match mode {
            DC_PRED => n.dc(&mut emit),
            V_PRED..=D67_PRED => {
                let (value, detail) = directional::inspect(&n, angle(mode, delta), x, y, &mut emit);
                input.detail = detail;
                value
            }
            _ => n.spatial(mode, x, y, &mut emit),
        }
    };
    if value != expected {
        return Err(PredictionError::Mismatch);
    }
    let mut result = vec![input];
    result.extend(extra);
    Ok(result)
}
