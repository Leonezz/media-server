//! Inter prediction (specification section 8.5.2): a block predicted from one reference frame, or the average of
//! two, moved by its motion vectors with eight-tap filters at sixteenth-sample positions, and scaled when the
//! reference frame's size differs from this frame's. Samples past a reference's edges are its edge samples.

use crate::decode::Vp9Error;
use crate::decode::block::{BLOCK_8X8, MiInfo, Mv};
use crate::decode::picture::FramePlane;
use crate::decode::tables;
use crate::decode::tiles::{Block, FrameCtx};

/// Buffers inter prediction reuses from block to block.
#[derive(Default)]
pub struct Scratch {
    src: Vec<u16>,
    mid: Vec<u16>,
    pred: [Vec<u16>; 2],
}

/// Where a block's prediction starts in its reference plane, and how far it steps per sample, in sixteenths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub start_x: i64,
    pub start_y: i64,
    pub step_x: i64,
    pub step_y: i64,
}

fn round_q2(v: i32) -> i32 {
    (if v < 0 { v - 1 } else { v + 1 }) / 2
}

fn round_q4(v: i32) -> i32 {
    (if v < 0 { v - 2 } else { v + 2 }) / 4
}

/// Predicts a `w` x `h` block from `refp` at `pos` with `filter` into `out`.
pub fn block_prediction(
    refp: &FramePlane,
    pos: Position,
    (w, h): (usize, usize),
    filter: &[[i32; 8]; 16],
    bit_depth: u8,
    scratch: &mut Scratch,
    out: &mut Vec<u16>,
) {
    let max = (1i32 << bit_depth) - 1;
    let last_x = refp.width.max(1) as i64 - 1;
    let last_y = refp.height.max(1) as i64 - 1;
    let x0 = (pos.start_x >> 4) - 3;
    let y0 = (pos.start_y >> 4) - 3;
    let fx = pos.start_x & 15;
    let fy = pos.start_y & 15;
    let cols = (((fx + pos.step_x * (w as i64 - 1)) >> 4) + 8) as usize;
    let rows = (((h as i64 - 1) * pos.step_y + fy) >> 4) as usize + 8;
    // The samples the filters read, edges repeated
    let src = &mut scratch.src;
    src.clear();
    src.resize(rows * cols, 0);
    for r in 0..rows {
        let ry = (y0 + r as i64).clamp(0, last_y) as usize;
        let line = &refp.data[ry * refp.stride..];
        let dst = &mut src[r * cols..(r + 1) * cols];
        if x0 >= 0 && x0 + cols as i64 - 1 <= last_x {
            dst.copy_from_slice(&line[x0 as usize..x0 as usize + cols]);
        } else {
            for (k, d) in dst.iter_mut().enumerate() {
                *d = line[(x0 + k as i64).clamp(0, last_x) as usize];
            }
        }
    }
    // Horizontal, into rows of `w`
    let mid = &mut scratch.mid;
    mid.clear();
    mid.resize(rows * w, 0);
    if fx == 0 && pos.step_x == 16 {
        for r in 0..rows {
            mid[r * w..(r + 1) * w].copy_from_slice(&src[r * cols + 3..r * cols + 3 + w]);
        }
    } else {
        for r in 0..rows {
            let line = &src[r * cols..(r + 1) * cols];
            for c in 0..w {
                let q = fx + pos.step_x * c as i64;
                let taps = &filter[(q & 15) as usize];
                let s = &line[(q >> 4) as usize..(q >> 4) as usize + 8];
                let sum: i32 = taps.iter().zip(s).map(|(&t, &v)| t * i32::from(v)).sum();
                mid[r * w + c] = ((sum + 64) >> 7).clamp(0, max) as u16;
            }
        }
    }
    // Vertical
    out.clear();
    out.resize(w * h, 0);
    if fy == 0 && pos.step_y == 16 {
        out.copy_from_slice(&mid[3 * w..(3 + h) * w]);
    } else {
        for r in 0..h {
            let q = fy + pos.step_y * r as i64;
            let taps = &filter[(q & 15) as usize];
            let first = (q >> 4) as usize;
            for c in 0..w {
                let mut sum = 0i32;
                for (t, &tap) in taps.iter().enumerate() {
                    sum += tap * i32::from(mid[(first + t) * w + c]);
                }
                out[r * w + c] = ((sum + 64) >> 7).clamp(0, max) as u16;
            }
        }
    }
}

impl FrameCtx<'_> {
    /// The motion vector a plane's block uses: the luma one, or for chroma of a block smaller than 8x8, the
    /// average of the luma blocks it covers (section 8.5.2.1).
    fn select_mv(&self, plane: usize, list: usize, block_idx: usize, mi: &MiInfo) -> Mv {
        let mvs = &mi.mv[list];
        if plane == 0 || mi.size >= BLOCK_8X8 {
            return mvs[block_idx & 3];
        }
        let i = block_idx & 3;
        match (self.ss_x, self.ss_y) {
            (0, 0) => mvs[i],
            (0, _) => {
                let o = (i + 2).min(3);
                Mv {
                    row: round_q2(mvs[i].row + mvs[o].row),
                    col: round_q2(mvs[i].col + mvs[o].col),
                }
            }
            (_, 0) => {
                let o = (i + 1).min(3);
                Mv {
                    row: round_q2(mvs[i].row + mvs[o].row),
                    col: round_q2(mvs[i].col + mvs[o].col),
                }
            }
            _ => Mv {
                row: round_q4(mvs[0].row + mvs[1].row + mvs[2].row + mvs[3].row),
                col: round_q4(mvs[0].col + mvs[1].col + mvs[2].col + mvs[3].col),
            },
        }
    }

    /// The motion vector in sixteenths of the plane's samples, kept from going too far past the frame's edges
    /// (section 8.5.2.2).
    fn clamp_mv(&self, plane: usize, b: &Block, mv: Mv) -> Mv {
        let (sx, sy) = if plane > 0 {
            (i32::from(self.ss_x), i32::from(self.ss_y))
        } else {
            (0, 0)
        };
        let bh = i32::from(tables::NUM_8X8_HIGH[usize::from(b.size)]);
        let bw = i32::from(tables::NUM_8X8_WIDE[usize::from(b.size)]);
        let (row, col) = (b.mi_row as i32, b.mi_col as i32);
        let to_top = -((row * 8) * 16) >> sy;
        let to_bottom = (((self.mi_rows as i32 - bh - row) * 8) * 16) >> sy;
        let to_left = -((col * 8) * 16) >> sx;
        let to_right = (((self.mi_cols as i32 - bw - col) * 8) * 16) >> sx;
        let spel_left = (4 + ((bw * 8) >> sx)) << 4;
        let spel_right = spel_left - 16;
        let spel_top = (4 + ((bh * 8) >> sy)) << 4;
        let spel_bottom = spel_top - 16;
        Mv {
            row: ((2 * mv.row) >> sy).clamp(to_top - spel_top, to_bottom + spel_bottom),
            col: ((2 * mv.col) >> sx).clamp(to_left - spel_left, to_right + spel_right),
        }
    }

    /// Predicts the `w` x `h` block at (`x`, `y`) in `plane` (`predict_inter`).
    pub fn predict_inter(
        &mut self,
        plane: usize,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
        block_idx: usize,
        b: &Block,
        mi: &MiInfo,
    ) -> Result<(), Vp9Error> {
        let compound = mi.ref_frame[1] > 0;
        let filter = &tables::SUBPEL_FILTERS[usize::from(mi.interp_filter & 3)];
        let (sx, sy) = if plane > 0 {
            (u32::from(self.ss_x), u32::from(self.ss_y))
        } else {
            (0, 0)
        };
        let mut preds = std::mem::take(&mut self.scratch.pred);
        for (list, out) in preds.iter_mut().enumerate().take(1 + usize::from(compound)) {
            let reference = (mi.ref_frame[list] - 1) as usize;
            let r = self
                .refs
                .get(reference)
                .and_then(|r| r.as_ref())
                .ok_or(Vp9Error::Corrupt(
                    "a block uses a reference frame that isn't there",
                ))?;
            let mv = self.clamp_mv(plane, b, self.select_mv(plane, list, block_idx, mi));
            // Scaling (section 8.5.2.3)
            let (xs, ys) = (r.x_scale, r.y_scale);
            let base_x = (x as i64 * xs) >> 14;
            let base_y = (y as i64 * ys) >> 14;
            let luma_x = (x as i64) << sx;
            let luma_y = (y as i64) << sy;
            let frac_x = ((16 * luma_x * xs) >> 14) & 15;
            let frac_y = ((16 * luma_y * ys) >> 14) & 15;
            let dx = ((i64::from(mv.col) * xs) >> 14) + frac_x;
            let dy = ((i64::from(mv.row) * ys) >> 14) + frac_y;
            let pos = Position {
                start_x: (base_x << 4) + dx,
                start_y: (base_y << 4) + dy,
                step_x: (16 * xs) >> 14,
                step_y: (16 * ys) >> 14,
            };
            self.used_slots |= 1 << self.hdr.ref_frame_idx[reference];
            if let Some(view) = &mut self.inspection {
                view.prediction(crate::decode::inspect::Prediction {
                    plane: plane as u8,
                    list: list as u8,
                    x,
                    y,
                    mv,
                    pos,
                });
            }
            block_prediction(
                &r.frame.planes[plane],
                pos,
                (w, h),
                filter,
                self.bit_depth,
                &mut self.scratch,
                out,
            );
        }
        let p = &mut self.frame.planes[plane];
        if let Some(samples) = self.inspection.as_mut().and_then(|i| i.samples.as_mut()) {
            for r in 0..h {
                for c in 0..w {
                    let i = r * w + c;
                    samples.planes[plane][(y + r) * p.stride + x + c].inter =
                        [preds[0][i], if compound { preds[1][i] } else { 0 }];
                }
            }
        }
        for r in 0..h {
            let at = (y + r) * p.stride + x;
            let Some(dst) = p.data.get_mut(at..at + w) else {
                continue;
            };
            if compound {
                for (c, d) in dst.iter_mut().enumerate() {
                    *d = ((u32::from(preds[0][r * w + c]) + u32::from(preds[1][r * w + c]) + 1)
                        >> 1) as u16;
                }
            } else {
                dst.copy_from_slice(&preds[0][r * w..(r + 1) * w]);
            }
        }
        self.scratch.pred = preds;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::header::ColorConfig;
    use crate::decode::picture::Frame;

    fn reference() -> Frame {
        let mut f = Frame::new(32, 32, ColorConfig::default());
        let p = &mut f.planes[0];
        for y in 0..32 {
            for x in 0..32 {
                p.data[y * p.stride + x] = (x * 3 + y * 2) as u16;
            }
        }
        f
    }

    #[test]
    fn whole_sample_positions_copy_and_edges_repeat() {
        let f = reference();
        let mut s = Scratch::default();
        let mut out = Vec::new();
        let filter = &tables::SUBPEL_FILTERS[0];
        let pos = Position {
            start_x: 2 * 16,
            start_y: 16,
            step_x: 16,
            step_y: 16,
        };
        block_prediction(&f.planes[0], pos, (4, 4), filter, 8, &mut s, &mut out);
        assert_eq!(out[0], 2 * 3 + 2);
        assert_eq!(out[15], 5 * 3 + 4 * 2);
        // Far up and left of the frame: every sample is the corner
        let pos = Position {
            start_x: -40 * 16,
            start_y: -40 * 16,
            step_x: 16,
            step_y: 16,
        };
        block_prediction(&f.planes[0], pos, (8, 8), filter, 8, &mut s, &mut out);
        assert!(out.iter().all(|&v| v == 0));
        // Past the bottom right: the last sample, 31 * 3 + 31 * 2
        let pos = Position {
            start_x: 50 * 16 + 5,
            start_y: 60 * 16 + 9,
            step_x: 16,
            step_y: 16,
        };
        block_prediction(&f.planes[0], pos, (4, 4), filter, 8, &mut s, &mut out);
        assert!(out.iter().all(|&v| v == 155));
    }

    #[test]
    fn half_sample_positions_filter_between_samples() {
        // The bilinear filter at half a sample: the average of two neighbours, rounded
        let f = reference();
        let mut s = Scratch::default();
        let mut out = Vec::new();
        let pos = Position {
            start_x: 4 * 16 + 8,
            start_y: 4 * 16,
            step_x: 16,
            step_y: 16,
        };
        block_prediction(
            &f.planes[0],
            pos,
            (4, 4),
            &tables::SUBPEL_FILTERS[3],
            8,
            &mut s,
            &mut out,
        );
        assert_eq!(out[0], ((4 * 3 + 8 + 5 * 3 + 8 + 1) / 2) as u16);
        // A linear ramp stays linear through the eight-tap filters, whatever the position
        for filter in 0..3 {
            let pos = Position {
                start_x: 8 * 16 + 5,
                start_y: 8 * 16 + 11,
                step_x: 16,
                step_y: 16,
            };
            block_prediction(
                &f.planes[0],
                pos,
                (8, 8),
                &tables::SUBPEL_FILTERS[filter],
                8,
                &mut s,
                &mut out,
            );
            let want = |x: f64, y: f64| x * 3.0 + y * 2.0;
            let got = f64::from(out[0]);
            assert!(
                (got - want(8.0 + 5.0 / 16.0, 8.0 + 11.0 / 16.0)).abs() <= 1.0,
                "filter {filter}: {got}"
            );
        }
    }

    #[test]
    fn scaled_steps_skip_samples() {
        // Twice the reference's size: each step is 32 sixteenths, so every other sample
        let f = reference();
        let mut s = Scratch::default();
        let mut out = Vec::new();
        let pos = Position {
            start_x: 0,
            start_y: 0,
            step_x: 32,
            step_y: 32,
        };
        block_prediction(
            &f.planes[0],
            pos,
            (8, 8),
            &tables::SUBPEL_FILTERS[0],
            8,
            &mut s,
            &mut out,
        );
        for r in 0..8 {
            for c in 0..8 {
                assert_eq!(out[r * 8 + c], (2 * c * 3 + 2 * r * 2) as u16);
            }
        }
    }

    #[test]
    fn chroma_vectors_round_away_from_zero() {
        assert_eq!((round_q2(3), round_q2(-3), round_q2(2)), (2, -2, 1));
        assert_eq!((round_q4(6), round_q4(-6), round_q4(5)), (2, -2, 1));
    }
}
