//! AV1 §7.11.2 intra prediction and §7.11.5 chroma from luma.
//! Prediction uses the already reconstructed, unfiltered neighbours of
//! this transform, including those of smaller transforms in the same block.

mod directional;
mod tables;

use super::{
    Frame,
    frame::Area,
    inspect::Recording,
    tiles::{Edges, Leaf, TileError, Transform},
};
use crate::headers::FrameHeader;

pub use directional::{Direction, edge_filter_strength, use_upsample};
pub use tables::{INTRA_EDGE_KERNEL, INTRA_FILTER_TAPS, MODE_TO_ANGLE};

pub const DC_PRED: u8 = 0;
pub const V_PRED: u8 = 1;
pub const H_PRED: u8 = 2;
pub const D67_PRED: u8 = 8;
pub const SMOOTH_PRED: u8 = 9;
pub const SMOOTH_V_PRED: u8 = 10;
pub const SMOOTH_H_PRED: u8 = 11;
pub const UV_CFL_PRED: u8 = 13;
pub const II_DC_PRED: u8 = 0;
pub const II_V_PRED: u8 = 1;
pub const II_H_PRED: u8 = 2;

pub fn round2(v: i32, bits: u32) -> i32 {
    (v + ((1 << bits) >> 1)) >> bits
}

pub fn round2_signed(v: i32, bits: u32) -> i32 {
    if v < 0 {
        -round2(-v, bits)
    } else {
        round2(v, bits)
    }
}

pub fn sm_weights(log2: u32) -> &'static [i32] {
    match log2 {
        2 => &tables::SM4,
        3 => &tables::SM8,
        4 => &tables::SM16,
        5 => &tables::SM32,
        6 => &tables::SM64,
        _ => &[],
    }
}

struct Neighbors {
    w: usize,
    h: usize,
    max: i32,
    extent: [usize; 2],
    edges: Edges,
    above: [i32; 128],
    left: [i32; 128],
    corner: i32,
}

impl Neighbors {
    fn new(frame: &Frame, header: &FrameHeader, r: Area, edges: Edges) -> Self {
        let Area { plane, x, y, w, h } = r;
        let p = &frame.planes[plane];
        let sub = usize::from(plane > 0);
        let extent = [
            ((header.mi_cols * 4) >> sub).saturating_sub(x),
            ((header.mi_rows * 4) >> sub).saturating_sub(y),
        ];
        let middle = 1 << (frame.bit_depth - 1);
        let mut above = [middle - 1; 128];
        let mut left = [middle + 1; 128];
        let have_above = edges.above && y > 0;
        let have_left = edges.left && x > 0;
        if have_above {
            let end = (w << usize::from(edges.top_right))
                .min(extent[0])
                .saturating_sub(1);
            for (i, val) in above[..w + h].iter_mut().enumerate() {
                *val = i32::from(p.at(x + i.min(end), y - 1));
            }
        }
        if have_left {
            let end = (h << usize::from(edges.bottom_left))
                .min(extent[1])
                .saturating_sub(1);
            for (i, val) in left[..w + h].iter_mut().enumerate() {
                *val = i32::from(p.at(x - 1, y + i.min(end)));
            }
        }
        let corner = match (have_left, have_above) {
            (true, true) => i32::from(p.at(x - 1, y - 1)),
            (true, false) => {
                above.fill(left[0]);
                left[0]
            }
            (false, true) => {
                left.fill(above[0]);
                above[0]
            }
            (false, false) => middle,
        };
        Self {
            w,
            h,
            max: 2 * middle - 1,
            extent,
            edges,
            above,
            left,
            corner,
        }
    }

    fn dc(&self) -> i32 {
        let w = if self.edges.above { self.w } else { 0 };
        let h = if self.edges.left { self.h } else { 0 };
        let count = (w + h) as i32;
        if count == 0 {
            return (self.max + 1) >> 1;
        }
        let sum: i32 = self.above[..w].iter().chain(&self.left[..h]).sum();
        (sum + count / 2) / count
    }

    fn predict(&self, mode: u8, delta: i8, out: &mut [i32]) {
        match mode {
            DC_PRED | UV_CFL_PRED => out.fill(self.dc()),
            V_PRED..=D67_PRED => {
                let angle = MODE_TO_ANGLE[mode as usize] + 3 * i32::from(delta);
                directional::predict(self, angle, out);
            }
            SMOOTH_PRED..=SMOOTH_H_PRED => {
                let vertical = sm_weights(self.h.ilog2());
                let horizontal = sm_weights(self.w.ilog2());
                for (i, v) in out.iter_mut().enumerate() {
                    let (x, y) = (i % self.w, i / self.w);
                    let a =
                        vertical[y] * self.above[x] + (256 - vertical[y]) * self.left[self.h - 1];
                    let b = horizontal[x] * self.left[y]
                        + (256 - horizontal[x]) * self.above[self.w - 1];
                    *v = match mode {
                        SMOOTH_V_PRED => round2(a, 8),
                        SMOOTH_H_PRED => round2(b, 8),
                        _ => round2(a + b, 9),
                    };
                }
            }
            _ => {
                for (i, v) in out.iter_mut().enumerate() {
                    let l = self.left[i / self.w];
                    let t = self.above[i % self.w];
                    let estimate = l + t - self.corner;
                    *v = [l, t, self.corner]
                        .into_iter()
                        .min_by_key(|&s| (estimate - s).abs())
                        .unwrap();
                }
            }
        }
    }

    fn recursive(&self, mode: u8, out: &mut [i32]) {
        for y in (0..self.h).step_by(2) {
            for x in (0..self.w).step_by(4) {
                // Five values on the row above and two to the left of
                // this 4×2 patch. Interior taps use earlier predictions.
                let mut values = [0; 7];
                values[0] = match (x, y) {
                    (0, 0) => self.corner,
                    (_, 0) => self.above[x - 1],
                    (0, _) => self.left[y - 1],
                    _ => out[(y - 1) * self.w + x - 1],
                };
                for j in 0..4 {
                    values[1 + j] = if y == 0 {
                        self.above[x + j]
                    } else {
                        out[(y - 1) * self.w + x + j]
                    };
                }
                for i in 0..2 {
                    values[5 + i] = if x == 0 {
                        self.left[y + i]
                    } else {
                        out[(y + i) * self.w + x - 1]
                    };
                }
                for (k, weights) in INTRA_FILTER_TAPS[mode as usize].iter().enumerate() {
                    let sum = weights.iter().zip(values).map(|(&w, v)| w * v).sum();
                    out[(y + k / 4) * self.w + x + k % 4] =
                        round2_signed(sum, 4).clamp(0, self.max);
                }
            }
        }
    }
}

pub(super) fn predict(
    frame: &Frame,
    header: &FrameHeader,
    b: &Leaf,
    tx: &Transform,
    out: &mut [i32],
    mut recording: Option<&mut Recording>,
) -> Result<(), TileError> {
    let r = Area::transform(tx);
    let plane = r.plane;
    let sub = usize::from(plane > 0);
    if b.palette[sub] != 0 {
        let palette = b
            .palette_data
            .as_ref()
            .ok_or(TileError::Invalid("missing palette"))?;
        let rect = Area::block(b, plane);
        for (i, sample) in out.iter_mut().enumerate() {
            let (x, y) = (r.x + i % r.w, r.y + i / r.w);
            let pos = (y - rect.y) * rect.w + x - rect.x;
            let index = *palette.indices[sub]
                .get(pos)
                .filter(|&&k| k < b.palette[sub])
                .ok_or(TileError::Invalid("palette color index"))?;
            let value = palette.colors[plane][index as usize];
            *sample = i32::from(value);
            if let Some(rec) = recording.as_deref_mut() {
                let cell = &mut rec.cells[plane][y * frame.planes[plane].stride + x];
                cell.palette_index = index;
                cell.palette_value = value;
            }
        }
        return Ok(());
    }
    let neighbors = Neighbors::new(frame, header, r, tx.edges);
    if let Some(mode) = b.filter_intra.filter(|_| plane == 0) {
        neighbors.recursive(mode, out);
    } else if plane > 0 && b.modes[sub] == UV_CFL_PRED {
        let luma = &frame.planes[0];
        let [mx, my] = tx.edges.max_luma.map(|v| v.saturating_sub(2) as usize);
        let mut total = 0;
        for (i, v) in out.iter_mut().enumerate() {
            let x = (2 * (r.x + i % r.w)).min(mx);
            let y = (2 * (r.y + i / r.w)).min(my);
            *v = 2
                * (i32::from(luma.at(x, y))
                    + i32::from(luma.at(x + 1, y))
                    + i32::from(luma.at(x, y + 1))
                    + i32::from(luma.at(x + 1, y + 1)));
            total += *v;
        }
        let average = round2(total, r.w.ilog2() + r.h.ilog2());
        let alpha = i32::from(b.cfl[plane - 1]);
        let dc = neighbors.dc();
        for v in out {
            *v = (dc + round2_signed(alpha * (*v - average), 6)).clamp(0, neighbors.max);
        }
    } else {
        neighbors.predict(b.modes[sub], b.angles[sub], out);
    }
    Ok(())
}

pub(super) fn inter_intra(
    frame: &Frame,
    header: &FrameHeader,
    b: &Leaf,
    region: Area,
    kind: u8,
    out: &mut [i32],
) {
    let [left, above] = b.available[usize::from(region.plane != 0)];
    let neighbors = Neighbors::new(
        frame,
        header,
        region,
        Edges {
            left,
            above,
            ..Default::default()
        },
    );
    let mode = match kind {
        II_DC_PRED => DC_PRED,
        II_V_PRED => V_PRED,
        II_H_PRED => H_PRED,
        _ => SMOOTH_PRED,
    };
    neighbors.predict(mode, 0, out);
}
