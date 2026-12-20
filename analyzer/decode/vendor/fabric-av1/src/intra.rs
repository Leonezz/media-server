//! Intra prediction (section 7.11.2): DC, smooth, Paeth, directional (with the edge filter and upsampling) and
//! recursive filter intra, and the chroma-from-luma and palette predictions.

use crate::consts::*;
use crate::modes::is_directional_mode;
use crate::tables::*;
use crate::tile::{COLOR_MAP_STRIDE, TileDecoder};

/// Where index 0 sits in the edge buffers, leaving room for indices down to -16.
const OFF: usize = 16;
const EDGE_LEN: usize = OFF + 2 * 128 + 64;

fn sm_weights(log2: u32) -> &'static [i32] {
    match log2 {
        2 => &SM_WEIGHTS_TX_4X4,
        3 => &SM_WEIGHTS_TX_8X8,
        4 => &SM_WEIGHTS_TX_16X16,
        5 => &SM_WEIGHTS_TX_32X32,
        _ => &SM_WEIGHTS_TX_64X64,
    }
}

fn edge_filter_strength(w: usize, h: usize, filter_type: bool, delta: i32) -> usize {
    let d = delta.abs();
    let blk_wh = w + h;
    let mut s = 0;
    if !filter_type {
        if blk_wh <= 8 {
            if d >= 56 {
                s = 1;
            }
        } else if blk_wh <= 16 {
            if d >= 40 {
                s = 1;
            }
        } else if blk_wh <= 24 {
            if d >= 8 {
                s = 1;
            }
            if d >= 16 {
                s = 2;
            }
            if d >= 32 {
                s = 3;
            }
        } else if blk_wh <= 32 {
            s = 1;
            if d >= 4 {
                s = 2;
            }
            if d >= 32 {
                s = 3;
            }
        } else {
            s = 3;
        }
    } else if blk_wh <= 8 {
        if d >= 40 {
            s = 1;
        }
        if d >= 64 {
            s = 2;
        }
    } else if blk_wh <= 16 {
        if d >= 20 {
            s = 1;
        }
        if d >= 48 {
            s = 2;
        }
    } else if blk_wh <= 24 {
        if d >= 4 {
            s = 3;
        }
    } else {
        s = 3;
    }
    s
}

fn use_upsample(w: usize, h: usize, filter_type: bool, delta: i32) -> bool {
    let d = delta.abs();
    let blk_wh = w + h;
    if d <= 0 || d >= 40 {
        false
    } else if !filter_type {
        blk_wh <= 16
    } else {
        blk_wh <= 8
    }
}

/// The intra edge filter process on `buf` (indices relative to OFF), `sz` samples from index -1.
fn edge_filter(buf: &mut [i32; EDGE_LEN], sz: usize, strength: usize) {
    if strength == 0 {
        return;
    }
    let mut edge = [0i32; 160];
    for i in 0..sz.min(160) {
        edge[i] = buf[OFF + i - 1];
    }
    let kernel = &INTRA_EDGE_KERNEL[strength - 1];
    for i in 1..sz.min(160) {
        let mut s = 0;
        for j in 0..5 {
            let k = (i as isize - 2 + j as isize).clamp(0, sz as isize - 1) as usize;
            s += kernel[j] * edge[k];
        }
        buf[OFF + i - 1] = (s + 8) >> 4;
    }
}

/// The intra edge upsample process.
fn edge_upsample(buf: &mut [i32; EDGE_LEN], num_px: usize, max: i32) {
    let mut dup = [0i32; 80];
    dup[0] = buf[OFF - 1];
    for i in -1..num_px as isize {
        dup[(i + 2) as usize] = buf[(OFF as isize + i) as usize];
    }
    dup[num_px + 2] = buf[OFF + num_px - 1];
    buf[OFF - 2] = dup[0];
    for i in 0..num_px {
        let s = -dup[i] + 9 * dup[i + 1] + 9 * dup[i + 2] - dup[i + 3];
        let s = ((s + 8) >> 4).clamp(0, max);
        buf[OFF + 2 * i - 1] = s;
        buf[OFF + 2 * i] = dup[i + 2];
    }
}

impl TileDecoder<'_> {
    fn is_smooth(&self, row: usize, col: usize, plane: usize) -> bool {
        let m = self.f.mi(row, col);
        let mode = if plane == 0 {
            m.y_mode
        } else {
            if m.ref_frame[0] > INTRA_FRAME {
                return false;
            }
            m.uv_mode
        };
        matches!(mode, SMOOTH_PRED | SMOOTH_V_PRED | SMOOTH_H_PRED)
    }

    fn filter_type(&self, plane: usize) -> bool {
        let b = &self.b;
        let mut above_smooth = false;
        let mut left_smooth = false;
        if if plane == 0 {
            b.avail_u
        } else {
            b.avail_u_chroma
        } {
            let mut r = b.mi_row as isize - 1;
            let mut c = b.mi_col as isize;
            if plane > 0 {
                if self.sub_x == 1 && b.mi_col & 1 == 0 {
                    c += 1;
                }
                if self.sub_y == 1 && b.mi_row & 1 == 1 {
                    r -= 1;
                }
            }
            above_smooth = self.is_smooth(r.max(0) as usize, c.max(0) as usize, plane);
        }
        if if plane == 0 {
            b.avail_l
        } else {
            b.avail_l_chroma
        } {
            let mut r = b.mi_row as isize;
            let mut c = b.mi_col as isize - 1;
            if plane > 0 {
                if self.sub_x == 1 && b.mi_col & 1 == 1 {
                    c -= 1;
                }
                if self.sub_y == 1 && b.mi_row & 1 == 0 {
                    r += 1;
                }
            }
            left_smooth = self.is_smooth(r.max(0) as usize, c.max(0) as usize, plane);
        }
        above_smooth || left_smooth
    }

    /// `predict_intra`.
    #[allow(clippy::too_many_arguments)]
    pub fn predict_intra(
        &mut self,
        plane: usize,
        x: usize,
        y: usize,
        have_left: bool,
        have_above: bool,
        have_above_right: bool,
        have_below_left: bool,
        mode: u8,
        log2w: u32,
        log2h: u32,
    ) {
        let w = 1usize << log2w;
        let h = 1usize << log2h;
        let (sx, sy) = if plane > 0 {
            (self.sub_x, self.sub_y)
        } else {
            (0, 0)
        };
        let max_x = ((self.f.mi_cols * 4) >> sx) as isize - 1;
        let max_y = ((self.f.mi_rows * 4) >> sy) as isize - 1;
        let bd = self.bit_depth;
        let pmax = (1i32 << bd) - 1;
        let mut above = [0i32; EDGE_LEN];
        let mut left = [0i32; EDGE_LEN];
        {
            let p = &self.f.cur.planes[plane];
            let px = |xx: usize, yy: usize| i32::from(p.at(xx, yy));
            let n = w + h;
            if !have_above && have_left {
                let v = px(x - 1, y);
                above[OFF..OFF + n].fill(v);
            } else if !have_above && !have_left {
                above[OFF..OFF + n].fill((1 << (bd - 1)) - 1);
            } else {
                let limit = max_x
                    .min(x as isize + if have_above_right { 2 * w } else { w } as isize - 1)
                    as usize;
                for i in 0..n {
                    above[OFF + i] = px(limit.min(x + i), y - 1);
                }
            }
            if !have_left && have_above {
                let v = px(x, y - 1);
                left[OFF..OFF + n].fill(v);
            } else if !have_left && !have_above {
                left[OFF..OFF + n].fill((1 << (bd - 1)) + 1);
            } else {
                let limit = max_y
                    .min(y as isize + if have_below_left { 2 * h } else { h } as isize - 1)
                    as usize;
                for i in 0..n {
                    left[OFF + i] = px(x - 1, limit.min(y + i));
                }
            }
            let corner = if have_above && have_left {
                px(x - 1, y - 1)
            } else if have_above {
                px(x, y - 1)
            } else if have_left {
                px(x - 1, y)
            } else {
                1 << (bd - 1)
            };
            above[OFF - 1] = corner;
            left[OFF - 1] = corner;
            // Past what the specification defines, the edges go on as their last sample
            let (la, ll) = (above[OFF + n - 1], left[OFF + n - 1]);
            above[OFF + n..].fill(la);
            left[OFF + n..].fill(ll);
        }
        let mut pred = std::mem::take(&mut self.scratch.pred);
        let ps = 64;
        if plane == 0 && self.b.use_filter_intra {
            let mode = usize::from(self.b.filter_intra_mode.min(4));
            let w4 = w >> 2;
            let h2 = h >> 1;
            for i2 in 0..h2 {
                for j4 in 0..w4 {
                    let mut p = [0i32; 7];
                    for (i, pv) in p.iter_mut().enumerate() {
                        *pv = if i < 5 {
                            if i2 == 0 {
                                above[OFF + (j4 << 2) + i - 1]
                            } else if j4 == 0 && i == 0 {
                                left[OFF + (i2 << 1) - 1]
                            } else {
                                pred[((i2 << 1) - 1) * ps + (j4 << 2) + i - 1]
                            }
                        } else if j4 == 0 {
                            left[OFF + (i2 << 1) + i - 5]
                        } else {
                            pred[((i2 << 1) + i - 5) * ps + (j4 << 2) - 1]
                        };
                    }
                    for i1 in 0..2 {
                        for j1 in 0..4 {
                            let taps = &INTRA_FILTER_TAPS[mode][(i1 << 2) + j1];
                            let pr: i32 = (0..7).map(|i| taps[i] * p[i]).sum();
                            pred[((i2 << 1) + i1) * ps + (j4 << 2) + j1] =
                                round2_signed(pr, 4).clamp(0, pmax);
                        }
                    }
                }
            }
        } else if is_directional_mode(mode) {
            let angle_delta = if plane == 0 {
                self.b.angle_delta_y
            } else {
                self.b.angle_delta_uv
            };
            let p_angle = MODE_TO_ANGLE[usize::from(mode)] + angle_delta * 3;
            let mut up_above = 0u32;
            let mut up_left = 0u32;
            if self.seq.enable_intra_edge_filter {
                if p_angle != 90 && p_angle != 180 {
                    if p_angle > 90 && p_angle < 180 && (w + h) >= 24 {
                        let s = left[OFF] * 5 + above[OFF - 1] * 6 + above[OFF] * 5;
                        let v = round2(s, 4);
                        left[OFF - 1] = v;
                        above[OFF - 1] = v;
                    }
                    let filter_type = self.filter_type(plane);
                    if have_above {
                        let strength = edge_filter_strength(w, h, filter_type, p_angle - 90);
                        let num_px = w.min((max_x - x as isize + 1).max(0) as usize)
                            + if p_angle < 90 { h } else { 0 }
                            + 1;
                        edge_filter(&mut above, num_px, strength);
                    }
                    if have_left {
                        let strength = edge_filter_strength(w, h, filter_type, p_angle - 180);
                        let num_px = h.min((max_y - y as isize + 1).max(0) as usize)
                            + if p_angle > 180 { w } else { 0 }
                            + 1;
                        edge_filter(&mut left, num_px, strength);
                    }
                }
                let filter_type = self.filter_type(plane);
                if use_upsample(w, h, filter_type, p_angle - 90) {
                    up_above = 1;
                    let num_px = w + if p_angle < 90 { h } else { 0 };
                    edge_upsample(&mut above, num_px, pmax);
                }
                if use_upsample(w, h, filter_type, p_angle - 180) {
                    up_left = 1;
                    let num_px = h + if p_angle > 180 { w } else { 0 };
                    edge_upsample(&mut left, num_px, pmax);
                }
            }
            let at = |buf: &[i32; EDGE_LEN], i: i32| {
                buf[(OFF as i32 + i).clamp(0, EDGE_LEN as i32 - 1) as usize]
            };
            let dx = if p_angle < 90 {
                DR_INTRA_DERIVATIVE[p_angle.clamp(0, 89) as usize]
            } else if p_angle > 90 && p_angle < 180 {
                DR_INTRA_DERIVATIVE[(180 - p_angle).clamp(0, 89) as usize]
            } else {
                0
            };
            let dy = if p_angle > 90 && p_angle < 180 {
                DR_INTRA_DERIVATIVE[(p_angle - 90).clamp(0, 89) as usize]
            } else if p_angle > 180 {
                DR_INTRA_DERIVATIVE[(270 - p_angle).clamp(0, 89) as usize]
            } else {
                0
            };
            for i in 0..h as i32 {
                for j in 0..w as i32 {
                    let v = if p_angle < 90 {
                        let idx = (i + 1) * dx;
                        let base = (idx >> (6 - up_above)) + (j << up_above);
                        let shift = ((idx << up_above) >> 1) & 0x1f;
                        let max_base_x = ((w + h - 1) << up_above) as i32;
                        if base < max_base_x {
                            round2(
                                at(&above, base) * (32 - shift) + at(&above, base + 1) * shift,
                                5,
                            )
                        } else {
                            at(&above, max_base_x)
                        }
                    } else if p_angle > 90 && p_angle < 180 {
                        let idx = (j << 6) - (i + 1) * dx;
                        let base = idx >> (6 - up_above);
                        if base >= -(1 << up_above) {
                            let shift = ((idx << up_above) >> 1) & 0x1f;
                            round2(
                                at(&above, base) * (32 - shift) + at(&above, base + 1) * shift,
                                5,
                            )
                        } else {
                            let idx = (i << 6) - (j + 1) * dy;
                            let base = idx >> (6 - up_left);
                            let shift = ((idx << up_left) >> 1) & 0x1f;
                            round2(
                                at(&left, base) * (32 - shift) + at(&left, base + 1) * shift,
                                5,
                            )
                        }
                    } else if p_angle > 180 {
                        let idx = (j + 1) * dy;
                        let base = (idx >> (6 - up_left)) + (i << up_left);
                        let shift = ((idx << up_left) >> 1) & 0x1f;
                        round2(
                            at(&left, base) * (32 - shift) + at(&left, base + 1) * shift,
                            5,
                        )
                    } else if p_angle == 90 {
                        above[OFF + j as usize]
                    } else {
                        left[OFF + i as usize]
                    };
                    pred[i as usize * ps + j as usize] = v;
                }
            }
        } else if mode == SMOOTH_PRED {
            let wx = sm_weights(log2w);
            let wy = sm_weights(log2h);
            for i in 0..h {
                for j in 0..w {
                    let s = wy[i] * above[OFF + j]
                        + (256 - wy[i]) * left[OFF + h - 1]
                        + wx[j] * left[OFF + i]
                        + (256 - wx[j]) * above[OFF + w - 1];
                    pred[i * ps + j] = round2(s, 9);
                }
            }
        } else if mode == SMOOTH_V_PRED {
            let wy = sm_weights(log2h);
            for i in 0..h {
                for j in 0..w {
                    pred[i * ps + j] = round2(
                        wy[i] * above[OFF + j] + (256 - wy[i]) * left[OFF + h - 1],
                        8,
                    );
                }
            }
        } else if mode == SMOOTH_H_PRED {
            let wx = sm_weights(log2w);
            for i in 0..h {
                for j in 0..w {
                    pred[i * ps + j] = round2(
                        wx[j] * left[OFF + i] + (256 - wx[j]) * above[OFF + w - 1],
                        8,
                    );
                }
            }
        } else if mode == DC_PRED {
            let v = if have_left && have_above {
                let sum: i32 = left[OFF..OFF + h].iter().sum::<i32>()
                    + above[OFF..OFF + w].iter().sum::<i32>();
                (sum + ((w + h) >> 1) as i32) / (w + h) as i32
            } else if have_left {
                let sum: i32 = left[OFF..OFF + h].iter().sum();
                ((sum + (h >> 1) as i32) >> log2h).clamp(0, pmax)
            } else if have_above {
                let sum: i32 = above[OFF..OFF + w].iter().sum();
                ((sum + (w >> 1) as i32) >> log2w).clamp(0, pmax)
            } else {
                1 << (bd - 1)
            };
            for i in 0..h {
                pred[i * ps..i * ps + w].fill(v);
            }
        } else {
            // Paeth
            let corner = above[OFF - 1];
            for i in 0..h {
                for j in 0..w {
                    let a = above[OFF + j];
                    let l = left[OFF + i];
                    let base = a + l - corner;
                    let p_left = (base - l).abs();
                    let p_top = (base - a).abs();
                    let p_top_left = (base - corner).abs();
                    pred[i * ps + j] = if p_left <= p_top && p_left <= p_top_left {
                        l
                    } else if p_top <= p_top_left {
                        a
                    } else {
                        corner
                    };
                }
            }
        }
        let p = &mut self.f.cur.planes[plane];
        let (pw, ph, stride) = (p.width, p.height, p.stride);
        for i in 0..h.min(ph.saturating_sub(y)) {
            let row = &mut p.data[(y + i) * stride + x..];
            for j in 0..w.min(pw.saturating_sub(x)) {
                row[j] = pred[i * ps + j] as u16;
            }
        }
        self.scratch.pred = pred;
    }

    /// `predict_chroma_from_luma`.
    pub fn predict_chroma_from_luma(
        &mut self,
        plane: usize,
        start_x: usize,
        start_y: usize,
        tx_sz: u8,
    ) {
        let w = tx_width(tx_sz);
        let h = tx_height(tx_sz);
        let (sx, sy) = (self.sub_x, self.sub_y);
        let alpha = if plane == 1 {
            self.b.cfl_alpha_u
        } else {
            self.b.cfl_alpha_v
        };
        let mut l = std::mem::take(&mut self.scratch.pred);
        let mut avg: i64 = 0;
        {
            let luma = &self.f.cur.planes[0];
            for i in 0..h {
                let ly = ((start_y + i) << sy).min(self.b.max_luma_h.saturating_sub(1 << sy));
                for j in 0..w {
                    let lx = ((start_x + j) << sx).min(self.b.max_luma_w.saturating_sub(1 << sx));
                    let mut t = 0i32;
                    for dy in 0..=sy {
                        for dx in 0..=sx {
                            t += i32::from(luma.at(
                                (lx + dx).min(luma.width - 1),
                                (ly + dy).min(luma.height - 1),
                            ));
                        }
                    }
                    let v = t << (3 - sx - sy);
                    l[i * 64 + j] = v;
                    avg += i64::from(v);
                }
            }
        }
        let shift = u32::from(TX_WIDTH_LOG2[usize::from(tx_sz)])
            + u32::from(TX_HEIGHT_LOG2[usize::from(tx_sz)]);
        let avg = round2_64(avg, shift) as i32;
        let pmax = (1i32 << self.bit_depth) - 1;
        let p = &mut self.f.cur.planes[plane];
        for i in 0..h {
            if start_y + i >= p.height {
                break;
            }
            for j in 0..w {
                if start_x + j >= p.width {
                    break;
                }
                let dc = i32::from(p.at(start_x + j, start_y + i));
                let scaled = round2_signed(alpha * (l[i * 64 + j] - avg), 6);
                p.set(
                    start_x + j,
                    start_y + i,
                    (dc + scaled).clamp(0, pmax) as u16,
                );
            }
        }
        self.scratch.pred = l;
    }

    /// `predict_palette`.
    pub fn predict_palette(
        &mut self,
        plane: usize,
        start_x: usize,
        start_y: usize,
        x: usize,
        y: usize,
        tx_sz: u8,
    ) {
        let w = tx_width(tx_sz);
        let h = tx_height(tx_sz);
        let palette = match plane {
            0 => self.b.palette_colors_y,
            1 => self.b.palette_colors_u,
            _ => self.b.palette_colors_v,
        };
        let map = if plane == 0 {
            &self.color_map_y
        } else {
            &self.color_map_uv
        };
        let p = &mut self.f.cur.planes[plane];
        for i in 0..h {
            let my = y * 4 + i;
            if start_y + i >= p.height || my >= COLOR_MAP_STRIDE {
                break;
            }
            for j in 0..w {
                let mx = x * 4 + j;
                if start_x + j >= p.width || mx >= COLOR_MAP_STRIDE {
                    break;
                }
                let idx = usize::from(map[my * COLOR_MAP_STRIDE + mx]) & 7;
                p.set(start_x + j, start_y + i, palette[idx]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_filter_strengths_follow_the_tables() {
        assert_eq!(edge_filter_strength(4, 4, false, 56), 1);
        assert_eq!(edge_filter_strength(4, 4, false, 55), 0);
        assert_eq!(edge_filter_strength(16, 16, false, 3), 1);
        assert_eq!(edge_filter_strength(16, 16, false, 4), 2);
        assert_eq!(edge_filter_strength(32, 32, false, 0), 3);
        assert_eq!(edge_filter_strength(8, 8, true, 48), 2);
        assert_eq!(edge_filter_strength(16, 8, true, 4), 3);
        assert!(use_upsample(8, 8, false, 20));
        assert!(!use_upsample(8, 8, true, 20));
        assert!(!use_upsample(4, 4, false, 0));
        assert!(!use_upsample(4, 4, false, 45));
    }

    #[test]
    fn the_edge_filter_smooths_and_upsampling_doubles() {
        let mut buf = [0i32; EDGE_LEN];
        for i in 0..8 {
            buf[OFF - 1 + i] = if i < 4 { 0 } else { 160 };
        }
        edge_filter(&mut buf, 8, 3);
        // The step is spread out by the kernel 2, 4, 4, 4, 2 (over 16)
        assert_eq!(&buf[OFF - 1..OFF + 7], &[0, 0, 20, 60, 100, 140, 160, 160]);
        let mut buf = [0i32; EDGE_LEN];
        for i in 0..5 {
            buf[OFF - 1 + i] = 16 * i as i32;
        }
        edge_upsample(&mut buf, 4, 255);
        // A straight line stays one, at twice the samples
        assert_eq!(&buf[OFF - 1..OFF + 7], &[7, 16, 24, 32, 40, 48, 57, 64]);
    }
}
