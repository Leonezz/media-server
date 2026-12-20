//! The constrained directional enhancement filter (section 7.15): each 8x8 block's main direction is found from
//! its luma, and every sample filtered along it (primary taps) and across it (secondary taps), with the changes
//! limited so edges stay sharp.

use crate::decode::consts::*;
use crate::decode::frame::{FrameBuf, FrameState};
use crate::decode::frame_header::FrameHeader;
use crate::decode::sequence::SequenceHeader;
use crate::decode::tables::{
    CDEF_DIRECTIONS, CDEF_PRI_TAPS, CDEF_SEC_TAPS, CDEF_UV_DIR, DIV_TABLE,
};

/// The CDEF direction process: the block's direction (0 to 7) and how strongly it has one.
fn direction(buf: &FrameBuf, r: usize, c: usize, bd: u32) -> (usize, i32) {
    let mut cost = [0i32; 8];
    let mut partial = [[0i32; 15]; 8];
    let x0 = c << 2;
    let y0 = r << 2;
    let p = &buf.planes[0];
    for i in 0..8 {
        for j in 0..8 {
            let x = (i32::from(p.at(x0 + j, y0 + i)) >> (bd - 8)) - 128;
            partial[0][i + j] += x;
            partial[1][i + j / 2] += x;
            partial[2][i] += x;
            partial[3][3 + i - j / 2] += x;
            partial[4][7 + i - j] += x;
            partial[5][3 - i / 2 + j] += x;
            partial[6][j] += x;
            partial[7][i / 2 + j] += x;
        }
    }
    for i in 0..8 {
        cost[2] += partial[2][i] * partial[2][i];
        cost[6] += partial[6][i] * partial[6][i];
    }
    cost[2] *= DIV_TABLE[8];
    cost[6] *= DIV_TABLE[8];
    for i in 0..7 {
        cost[0] += (partial[0][i] * partial[0][i] + partial[0][14 - i] * partial[0][14 - i])
            * DIV_TABLE[i + 1];
        cost[4] += (partial[4][i] * partial[4][i] + partial[4][14 - i] * partial[4][14 - i])
            * DIV_TABLE[i + 1];
    }
    cost[0] += partial[0][7] * partial[0][7] * DIV_TABLE[8];
    cost[4] += partial[4][7] * partial[4][7] * DIV_TABLE[8];
    let mut i = 1;
    while i < 8 {
        for j in 0..5 {
            cost[i] += partial[i][3 + j] * partial[i][3 + j];
        }
        cost[i] *= DIV_TABLE[8];
        for j in 0..3 {
            cost[i] += (partial[i][j] * partial[i][j] + partial[i][10 - j] * partial[i][10 - j])
                * DIV_TABLE[2 * j + 2];
        }
        i += 2;
    }
    let mut best_cost = 0;
    let mut dir = 0;
    for (d, &c) in cost.iter().enumerate() {
        if c > best_cost {
            best_cost = c;
            dir = d;
        }
    }
    (dir, (best_cost - cost[(dir + 4) & 7]) >> 10)
}

fn constrain(diff: i32, threshold: i32, damping: i32) -> i32 {
    if threshold == 0 {
        return 0;
    }
    let adj = (damping - floor_log2(threshold as u32) as i32).max(0);
    let mag = (threshold - (diff.abs() >> adj)).clamp(0, diff.abs());
    if diff < 0 { -mag } else { mag }
}

/// The CDEF filter process for one plane of one 8x8 block.
#[allow(clippy::too_many_arguments)]
fn filter_block(
    src: &FrameBuf,
    dst: &mut FrameBuf,
    plane: usize,
    r: usize,
    c: usize,
    pri: i32,
    sec: i32,
    damping: i32,
    dir: usize,
    mi_rows: usize,
    mi_cols: usize,
    bd: u32,
) {
    let coeff_shift = bd - 8;
    let (sx, sy) = if plane > 0 {
        (src.sub_x, src.sub_y)
    } else {
        (0, 0)
    };
    let x0 = (c * 4) >> sx;
    let y0 = (r * 4) >> sy;
    let w = 8 >> sx;
    let h = 8 >> sy;
    let sp = &src.planes[plane];
    let pri_taps = &CDEF_PRI_TAPS[((pri >> coeff_shift) & 1) as usize];
    let sec_taps = &CDEF_SEC_TAPS[((pri >> coeff_shift) & 1) as usize];
    let get = |i: usize, j: usize, d: usize, k: usize, sign: i32| -> Option<i32> {
        let y = y0 as i32 + i as i32 + sign * CDEF_DIRECTIONS[d][k][0];
        let x = x0 as i32 + j as i32 + sign * CDEF_DIRECTIONS[d][k][1];
        if y < 0 || x < 0 {
            return None;
        }
        let cand_r = ((y as usize) << sy) >> 2;
        let cand_c = ((x as usize) << sx) >> 2;
        if cand_r < mi_rows && cand_c < mi_cols {
            Some(i32::from(sp.at(x as usize, y as usize)))
        } else {
            None
        }
    };
    // Away from the frame's edges every tap is available, and read straight from the plane
    let (fw, fh) = ((mi_cols * 4) >> sx, (mi_rows * 4) >> sy);
    if x0 >= 2 && y0 >= 2 && x0 + w + 2 <= fw && y0 + h + 2 <= fh {
        let stride = sp.stride as isize;
        let off = |d: usize, k: usize| {
            CDEF_DIRECTIONS[d][k][0] as isize * stride + CDEF_DIRECTIONS[d][k][1] as isize
        };
        let pri_off = [off(dir, 0), off(dir, 1)];
        let sec_off = [
            [off((dir + 6) & 7, 0), off((dir + 2) & 7, 0)],
            [off((dir + 6) & 7, 1), off((dir + 2) & 7, 1)],
        ];
        let data = &sp.data;
        for i in 0..h {
            for j in 0..w {
                let at = ((y0 + i) * sp.stride + x0 + j) as isize;
                let x = i32::from(data[at as usize]);
                let mut sum = 0i32;
                let mut max = x;
                let mut min = x;
                for k in 0..2 {
                    for sign in [-1isize, 1] {
                        let p = i32::from(data[(at + sign * pri_off[k]) as usize]);
                        sum += pri_taps[k] * constrain(p - x, pri, damping);
                        max = max.max(p);
                        min = min.min(p);
                        for o in sec_off[k] {
                            let q = i32::from(data[(at + sign * o) as usize]);
                            sum += sec_taps[k] * constrain(q - x, sec, damping);
                            max = max.max(q);
                            min = min.min(q);
                        }
                    }
                }
                let v = (x + ((8 + sum - i32::from(sum < 0)) >> 4)).clamp(min, max);
                dst.planes[plane].set(x0 + j, y0 + i, v as u16);
            }
        }
        return;
    }
    for i in 0..h {
        for j in 0..w {
            let x = i32::from(sp.at(x0 + j, y0 + i));
            let mut sum = 0i32;
            let mut max = x;
            let mut min = x;
            for k in 0..2 {
                for sign in [-1, 1] {
                    if let Some(p) = get(i, j, dir, k, sign) {
                        sum += pri_taps[k] * constrain(p - x, pri, damping);
                        max = max.max(p);
                        min = min.min(p);
                    }
                    for off in [-2i32, 2] {
                        let d = ((dir as i32 + off) & 7) as usize;
                        if let Some(s) = get(i, j, d, k, sign) {
                            sum += sec_taps[k] * constrain(s - x, sec, damping);
                            max = max.max(s);
                            min = min.min(s);
                        }
                    }
                }
            }
            let v = (x + ((8 + sum - i32::from(sum < 0)) >> 4)).clamp(min, max);
            dst.planes[plane].set(x0 + j, y0 + i, v as u16);
        }
    }
}

/// The CDEF process: gives the filtered frame (`CdefFrame`), or `None` when nothing in the frame is filtered.
pub fn cdef_frame(
    st: &FrameState,
    h: &FrameHeader,
    seq: &SequenceHeader,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Option<FrameBuf>, crate::decode::Av1Error> {
    if !seq.tools.enable_cdef || h.coded_lossless || h.allow_intrabc {
        return Ok(None);
    }
    let n = 1usize << h.cdef_bits;
    let any = (0..n).any(|i| {
        h.cdef_y_pri_strength[i] != 0
            || h.cdef_y_sec_strength[i] != 0
            || h.cdef_uv_pri_strength[i] != 0
            || h.cdef_uv_sec_strength[i] != 0
    });
    if !any {
        return Ok(None);
    }
    let src = &st.cur;
    let mut dst = src.clone();
    let bd = u32::from(seq.color_config.bit_depth.as_u8());
    let coeff_shift = bd - 8;
    let num_planes = seq.color_config.num_planes();
    let mut r = 0;
    while r < st.mi_rows {
        crate::decode::inspect::check(cancelled)?;
        let mut c = 0;
        while c < st.mi_cols {
            let idx = st.cdef_idx_at(r, c);
            if idx >= 0 {
                let idx = idx as usize & 7;
                let skip = st.mi(r, c).skip
                    && st.mi(r + 1, c).skip
                    && st.mi(r, c + 1).skip
                    && st.mi(r + 1, c + 1).skip;
                if !skip {
                    let (y_dir, var) = direction(src, r, c, bd);
                    let pri = h.cdef_y_pri_strength[idx] << coeff_shift;
                    let sec = h.cdef_y_sec_strength[idx] << coeff_shift;
                    let dir = if pri == 0 { 0 } else { y_dir };
                    let var_str = if (var >> 6) != 0 {
                        floor_log2((var >> 6) as u32).min(12) as i32
                    } else {
                        0
                    };
                    let pri = if var != 0 {
                        (pri * (4 + var_str) + 8) >> 4
                    } else {
                        0
                    };
                    let damping = h.cdef_damping + coeff_shift as i32;
                    filter_block(
                        src, &mut dst, 0, r, c, pri, sec, damping, dir, st.mi_rows, st.mi_cols, bd,
                    );
                    if num_planes > 1 {
                        let pri = h.cdef_uv_pri_strength[idx] << coeff_shift;
                        let sec = h.cdef_uv_sec_strength[idx] << coeff_shift;
                        let dir = if pri == 0 {
                            0
                        } else {
                            usize::from(CDEF_UV_DIR[src.sub_x][src.sub_y][y_dir])
                        };
                        let damping = h.cdef_damping + coeff_shift as i32 - 1;
                        filter_block(
                            src, &mut dst, 1, r, c, pri, sec, damping, dir, st.mi_rows, st.mi_cols,
                            bd,
                        );
                        filter_block(
                            src, &mut dst, 2, r, c, pri, sec, damping, dir, st.mi_rows, st.mi_cols,
                            bd,
                        );
                    }
                }
            }
            c += 2;
        }
        r += 2;
    }
    Ok(Some(dst))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constrain_limits_large_differences() {
        assert_eq!(constrain(5, 0, 6), 0);
        // Small differences pass through, large ones are damped to nothing
        assert_eq!(constrain(2, 4, 6), 2);
        assert_eq!(constrain(-3, 4, 6), -3);
        assert_eq!(constrain(200, 4, 3), 0);
        assert_eq!(constrain(-6, 8, 4), -5);
    }

    #[test]
    fn stripes_have_their_direction() {
        // Vertical stripes: every column the same down the block, so direction 6 (along columns)... and
        // horizontal stripes give direction 2
        let mut buf = FrameBuf::new(64, 64, 64, 1, 1, 1, 8);
        for y in 0..8 {
            for x in 0..8 {
                buf.planes[0].set(x, y, if x % 2 == 0 { 40 } else { 200 });
            }
        }
        let (dir, var) = direction(&buf, 0, 0, 8);
        assert_eq!(dir, 6);
        assert!(var > 0);
        for y in 0..8 {
            for x in 0..8 {
                buf.planes[0].set(x, y, if y % 2 == 0 { 40 } else { 200 });
            }
        }
        assert_eq!(direction(&buf, 0, 0, 8).0, 2);
    }
}
