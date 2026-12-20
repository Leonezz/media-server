//! The loop filter (specification section 8.8): after a frame is decoded, the edges of its blocks and transform
//! blocks are smoothed, superblock by superblock, plane by plane, vertical edges then horizontal ones, with filters
//! 4, 8 or 16 samples wide chosen by how flat the samples either side are.

use crate::decode::block::{BLOCK_16X16, INTRA_FRAME, MiInfo, NEARESTMV, NEARMV, NEWMV};
use crate::decode::header::{LoopFilter, SEG_LVL_ALT_L, Segmentation};
use crate::decode::picture::Frame;
use crate::decode::tables;

/// The filter level of each segment, reference and mode type (`LvlLookup`, section 8.8.1, as libvpx works it).
pub fn levels(lf: &LoopFilter, seg: &Segmentation) -> [[[u8; 2]; 4]; 8] {
    let mut out = [[[0u8; 2]; 4]; 8];
    let shift = lf.level >> 5;
    for (s, lvl) in out.iter_mut().enumerate() {
        let mut lvl_seg = i32::from(lf.level);
        if seg.active(s as u8, SEG_LVL_ALT_L) {
            let data = i32::from(seg.data(s as u8, SEG_LVL_ALT_L));
            lvl_seg = (if seg.abs_delta { data } else { lvl_seg + data }).clamp(0, 63);
        }
        if !lf.delta_enabled {
            *lvl = [[lvl_seg as u8; 2]; 4];
        } else {
            let intra = lvl_seg + (i32::from(lf.ref_deltas[0]) << shift);
            lvl[0] = [intra.clamp(0, 63) as u8; 2];
            for r in 1..4 {
                for m in 0..2 {
                    let v = lvl_seg
                        + (i32::from(lf.ref_deltas[r]) << shift)
                        + (i32::from(lf.mode_deltas[m]) << shift);
                    lvl[r][m] = v.clamp(0, 63) as u8;
                }
            }
        }
    }
    out
}

/// What the filters of one edge segment need.
struct Strength {
    limit: i32,
    blimit: i32,
    thresh: i32,
}

/// Filters a decoded frame in place.
pub fn filter_frame(
    frame: &mut Frame,
    mi: &[MiInfo],
    mi_rows: usize,
    mi_cols: usize,
    lf: &LoopFilter,
    seg: &Segmentation,
    cancel: &mut dyn FnMut() -> bool,
) -> Result<(), crate::decode::Vp9Error> {
    let lvl = levels(lf, seg);
    let color = frame.color;
    let bd = color.bit_depth;
    for row in (0..mi_rows).step_by(8) {
        if cancel() {
            return Err(crate::decode::Vp9Error::Cancelled);
        }
        for col in (0..mi_cols).step_by(8) {
            for (plane, p) in frame.planes.iter_mut().enumerate() {
                let (sub_x, sub_y) = if plane > 0 {
                    (usize::from(color.ss_x), usize::from(color.ss_y))
                } else {
                    (0, 0)
                };
                for pass in 0..2 {
                    let ctx = Ctx {
                        mi,
                        mi_rows,
                        mi_cols,
                        lvl: &lvl,
                        sharpness: lf.sharpness,
                        sub_x,
                        sub_y,
                        ss: (color.ss_x, color.ss_y),
                        plane,
                        bd,
                    };
                    ctx.superblock(&mut p.data, p.stride, pass, row, col);
                }
            }
        }
    }
    Ok(())
}

struct Ctx<'a> {
    mi: &'a [MiInfo],
    mi_rows: usize,
    mi_cols: usize,
    lvl: &'a [[[u8; 2]; 4]; 8],
    sharpness: u8,
    sub_x: usize,
    sub_y: usize,
    ss: (u8, u8),
    plane: usize,
    bd: u8,
}

impl Ctx<'_> {
    /// One superblock's edges in one direction (section 8.8.2), four samples along an edge at a time, as they all
    /// lie in the same 8x8 block.
    fn superblock(&self, data: &mut [u16], stride: usize, pass: usize, row: usize, col: usize) {
        let (sub_x, sub_y) = (self.sub_x, self.sub_y);
        let (sub, edge_len) = if pass == 0 {
            (sub_x, 64 >> sub_y)
        } else {
            (sub_y, 64 >> sub_x)
        };
        for edge in 0..16 >> sub {
            for i in (0..edge_len).step_by(4) {
                let (x, y) = if pass == 0 {
                    (col * 8 + edge * (4 << sub_x), row * 8 + (i << sub_y))
                } else {
                    (col * 8 + (i << sub_x), row * 8 + edge * (4 << sub_y))
                };
                // On screen: both sides decoded, and not the frame's own edge
                if x >= 8 * self.mi_cols
                    || y >= 8 * self.mi_rows
                    || (pass == 0 && x == 0)
                    || (pass == 1 && y == 0)
                {
                    continue;
                }
                let loop_col = ((x >> 3) >> sub_x) << sub_x;
                let loop_row = ((y >> 3) >> sub_y) << sub_y;
                let Some(m) = self.mi.get(loop_row * self.mi_cols + loop_col) else {
                    continue;
                };
                let tx_sz = if self.plane > 0 {
                    m.uv_tx_size(self.ss.0, self.ss.1)
                } else {
                    m.tx_size
                };
                let sb_size = if sub == 0 {
                    m.size
                } else {
                    m.size.max(BLOCK_16X16)
                };
                let is_intra = m.ref_frame[0] <= INTRA_FRAME;
                let is_block_edge = if pass == 0 {
                    x % (8 * usize::from(tables::NUM_8X8_WIDE[usize::from(sb_size)])) == 0
                } else {
                    y % (8 * usize::from(tables::NUM_8X8_HIGH[usize::from(sb_size)])) == 0
                };
                let is_tx_edge = if pass == 1
                    && sub_x == 1
                    && self.mi_cols & 1 == 1
                    && edge & 1 == 1
                    && x + 8 >= self.mi_cols * 8
                {
                    false
                } else {
                    edge % (1 << tx_sz) == 0
                };
                let is_32_edge = edge % 8 == 0;
                if !(is_block_edge || (is_tx_edge && (is_intra || !m.skip))) {
                    continue;
                }
                // Filter size (section 8.8.3)
                let base_size = if tx_sz == 0 && is_32_edge {
                    1
                } else {
                    tx_sz.min(2)
                };
                let filter_size =
                    if (pass == 0 && sub_x == 1 && base_size == 2 && x >> 3 == self.mi_cols - 1)
                        || (pass == 1 && sub_y == 1 && base_size == 2 && y >> 3 == self.mi_rows - 1)
                    {
                        1
                    } else {
                        base_size
                    };
                // Strength (section 8.8.4)
                let mode_type =
                    usize::from(m.y_mode == NEARESTMV || m.y_mode == NEARMV || m.y_mode == NEWMV);
                let lvl = i32::from(
                    self.lvl[usize::from(m.segment_id & 7)][(m.ref_frame[0].max(0) & 3) as usize]
                        [mode_type],
                );
                if lvl == 0 {
                    continue;
                }
                let shift = if self.sharpness > 4 {
                    2
                } else if self.sharpness > 0 {
                    1
                } else {
                    0
                };
                let mut limit = lvl >> shift;
                if self.sharpness > 0 {
                    limit = limit.clamp(1, 9 - i32::from(self.sharpness));
                }
                let limit = limit.max(1);
                let s = Strength {
                    limit,
                    blimit: 2 * (lvl + 2) + limit,
                    thresh: lvl >> 4,
                };
                let (px, py) = (x >> sub_x, y >> sub_y);
                let (step, along) = if pass == 0 { (1, stride) } else { (stride, 1) };
                for k in 0..4 {
                    let at = (py * stride + px) + k * along;
                    self.filter(data, at, step, filter_size, &s);
                }
            }
        }
    }

    /// Filters across the edge before sample `at` (section 8.8.5), `step` apart across the edge.
    fn filter(&self, data: &mut [u16], at: usize, step: usize, filter_size: u8, s: &Strength) {
        let reach = if filter_size == 2 { 8 } else { 4 };
        if at < reach * step || at + (reach - 1) * step >= data.len() {
            return;
        }
        let px = |data: &[u16], k: usize| i32::from(data[at - (k + 1) * step]);
        let qx = |data: &[u16], k: usize| i32::from(data[at + k * step]);
        let (p0, p1, p2, p3) = (px(data, 0), px(data, 1), px(data, 2), px(data, 3));
        let (q0, q1, q2, q3) = (qx(data, 0), qx(data, 1), qx(data, 2), qx(data, 3));
        let sh = u32::from(self.bd - 8);
        let hev = (p1 - p0).abs() > (s.thresh << sh) || (q1 - q0).abs() > (s.thresh << sh);
        let limit = s.limit << sh;
        let blimit = s.blimit << sh;
        let mask = (p3 - p2).abs() > limit
            || (p2 - p1).abs() > limit
            || (p1 - p0).abs() > limit
            || (q1 - q0).abs() > limit
            || (q2 - q1).abs() > limit
            || (q3 - q2).abs() > limit
            || (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > blimit;
        if mask {
            return;
        }
        let one = 1 << sh;
        let flat = filter_size >= 1
            && [
                (p1 - p0),
                (q1 - q0),
                (p2 - p0),
                (q2 - q0),
                (p3 - p0),
                (q3 - q0),
            ]
            .iter()
            .all(|d| d.abs() <= one);
        if filter_size == 0 || !flat {
            self.narrow(data, at, step, hev);
            return;
        }
        let flat2 = filter_size >= 2
            && (4..8).all(|k| (px(data, k) - p0).abs() <= one && (qx(data, k) - q0).abs() <= one);
        if filter_size == 1 || !flat2 {
            wide(data, at, step, 3);
        } else {
            wide(data, at, step, 4);
        }
    }

    fn narrow(&self, data: &mut [u16], at: usize, step: usize, hev: bool) {
        let bd = u32::from(self.bd);
        let lo = -(1i32 << (bd - 1));
        let hi = (1i32 << (bd - 1)) - 1;
        let clamp = |v: i32| v.clamp(lo, hi);
        let off = 0x80 << (bd - 8);
        let ps1 = i32::from(data[at - 2 * step]) - off;
        let ps0 = i32::from(data[at - step]) - off;
        let qs0 = i32::from(data[at]) - off;
        let qs1 = i32::from(data[at + step]) - off;
        let filter = if hev { clamp(ps1 - qs1) } else { 0 };
        let filter = clamp(filter + 3 * (qs0 - ps0));
        let filter1 = clamp(filter + 4) >> 3;
        let filter2 = clamp(filter + 3) >> 3;
        data[at] = (clamp(qs0 - filter1) + off) as u16;
        data[at - step] = (clamp(ps0 + filter2) + off) as u16;
        if !hev {
            let f = (filter1 + 1) >> 1;
            data[at + step] = (clamp(qs1 - f) + off) as u16;
            data[at - 2 * step] = (clamp(ps1 + f) + off) as u16;
        }
    }
}

/// The low-pass filter over `2^log2 - 1` samples either side of the edge (section 8.8.5.3).
fn wide(data: &mut [u16], at: usize, step: usize, log2: u32) {
    let n = (1isize << (log2 - 1)) - 1;
    let sample = |data: &[u16], i: isize| -> i32 {
        i32::from(data[(at as isize + i * step as isize) as usize])
    };
    let mut f = [0u16; 16];
    for i in -n..n {
        let mut t = sample(data, i);
        for j in -n..=n {
            t += sample(data, (i + j).clamp(-(n + 1), n));
        }
        f[(i + n) as usize] = ((t + (1 << (log2 - 1))) >> log2) as u16;
    }
    for i in -n..n {
        data[(at as isize + i * step as isize) as usize] = f[(i + n) as usize];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_add_the_reference_and_mode_deltas() {
        let lf = LoopFilter {
            level: 40,
            sharpness: 0,
            delta_enabled: true,
            ref_deltas: [1, 0, -1, -1],
            mode_deltas: [0, 2],
        };
        let l = levels(&lf, &Segmentation::default());
        // Level 40 doubles the deltas
        assert_eq!(l[0][0][0], 42);
        assert_eq!(l[0][1], [40, 44]);
        assert_eq!(l[3][2], [38, 42]);
        let off = LoopFilter {
            delta_enabled: false,
            ..lf
        };
        assert_eq!(levels(&off, &Segmentation::default())[5][3], [40, 40]);
        // A segment's own level, kept to 0..63
        let mut seg = Segmentation {
            enabled: true,
            abs_delta: false,
            ..Segmentation::default()
        };
        seg.feature_enabled[2][SEG_LVL_ALT_L] = true;
        seg.feature_data[2][SEG_LVL_ALT_L] = 30;
        assert_eq!(levels(&off, &seg)[2][1], [63, 63]);
    }

    #[test]
    fn the_wide_filters_smooth_a_step() {
        // A step of 1 between flat sides is flat enough for the 16-wide filter
        let mut data = vec![100u16; 8];
        data.extend(vec![101u16; 8]);
        wide(&mut data, 8, 1, 4);
        assert!(data.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!((data[0], data[15]), (100, 101));
        // The 8-wide filter: p2 = (3 p3 + 2 p2 + p1 + p0 + q0 + 4) >> 3
        let mut data = vec![10u16, 20, 30, 40, 50, 60, 70, 80];
        wide(&mut data, 4, 1, 3);
        assert_eq!(data[1], ((3 * 10 + 2 * 20 + 30 + 40 + 50 + 4) >> 3) as u16);
        assert_eq!((data[0], data[7]), (10, 80));
    }

    #[test]
    fn the_narrow_filter_moves_the_edge_samples_toward_each_other() {
        let ctx = Ctx {
            mi: &[],
            mi_rows: 0,
            mi_cols: 0,
            lvl: &[[[0; 2]; 4]; 8],
            sharpness: 0,
            sub_x: 0,
            sub_y: 0,
            ss: (1, 1),
            plane: 0,
            bd: 8,
        };
        let mut data = vec![60u16, 60, 60, 60, 70, 70, 70, 70];
        ctx.narrow(&mut data, 4, 1, false);
        assert!(data[3] > 60 && data[4] < 70, "{data:?}");
        // A strong edge isn't filtered at all
        let mut data = vec![0u16, 0, 0, 0, 200, 200, 200, 200];
        let s = Strength {
            limit: 1,
            blimit: 10,
            thresh: 0,
        };
        ctx.filter(&mut data, 4, 1, 0, &s);
        assert_eq!(data, vec![0, 0, 0, 0, 200, 200, 200, 200]);
    }
}
