//! Loop restoration (section 7.17): each restoration unit filtered with a separable 7-tap Wiener filter or the
//! dual self-guided filter, in stripes 64 luma rows high (offset up by 8) that read at most two rows beyond them
//! from the frame before CDEF.

use crate::decode::consts::*;
use crate::decode::frame::{FrameBuf, FrameState, LrUnit};
use crate::decode::frame_header::FrameHeader;
use crate::decode::tables::SGR_PARAMS;

/// `count_units_in_frame`.
pub fn count_units(unit_size: usize, frame_size: usize) -> usize {
    ((frame_size + (unit_size >> 1)) / unit_size).max(1)
}

/// Where samples are read from for one stripe: inside it from the CDEF output, above and below from the
/// deblocked frame, at most two rows out.
struct Source<'a> {
    cdef: &'a [u16],
    deblocked: &'a [u16],
    stride: usize,
    end_x: i32,
    end_y: i32,
    stripe_start: i32,
    stripe_end: i32,
}

impl Source<'_> {
    #[inline]
    fn get(&self, x: i32, y: i32) -> i32 {
        let x = x.clamp(0, self.end_x) as usize;
        let y = y.clamp(0, self.end_y);
        if y < self.stripe_start {
            let y = (self.stripe_start - 2).max(y) as usize;
            i32::from(self.deblocked[y * self.stride + x])
        } else if y > self.stripe_end {
            let y = (self.stripe_end + 2).min(y) as usize;
            i32::from(self.deblocked[y * self.stride + x])
        } else {
            i32::from(self.cdef[y as usize * self.stride + x])
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn wiener(
    src: &Source,
    unit: &LrUnit,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    bd: u32,
    out: &mut [u16],
    stride: usize,
) {
    let r0 = if bd == 12 { 5 } else { 3 };
    let r1 = if bd == 12 { 9 } else { 11 };
    let coefficients = |c: &[i32; 3]| -> [i32; 7] {
        let mut f = [0i32; 7];
        f[3] = 128;
        for i in 0..3 {
            f[i] = c[i];
            f[6 - i] = c[i];
            f[3] -= 2 * c[i];
        }
        f
    };
    let vfilter = coefficients(&unit.wiener[0]);
    let hfilter = coefficients(&unit.wiener[1]);
    let offset = 1i32 << (bd + 7 - r0 - 1);
    let limit = (1i32 << (bd + 1 + 7 - r0)) - 1;
    let mut inter = vec![0i32; (h + 6) * w];
    for r in 0..h + 6 {
        for c in 0..w {
            let mut s = 0;
            for t in 0..7 {
                s += hfilter[t] * src.get((x + c + t) as i32 - 3, (y + r) as i32 - 3);
            }
            inter[r * w + c] = round2(s, r0).clamp(-offset, limit - offset);
        }
    }
    let pmax = (1i32 << bd) - 1;
    for r in 0..h {
        for c in 0..w {
            let mut s = 0;
            for t in 0..7 {
                s += vfilter[t] * inter[(r + t) * w + c];
            }
            out[(y + r) * stride + x + c] = round2(s, r1).clamp(0, pmax) as u16;
        }
    }
}

/// The box filter process for one pass of the self-guided filter: gives F (w by h).
#[allow(clippy::too_many_arguments)]
fn box_filter(
    src: &Source,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    set: usize,
    pass: usize,
    bd: u32,
) -> Vec<i32> {
    let r = SGR_PARAMS[set][pass * 2];
    let mut f = vec![0i32; w * h];
    if r == 0 {
        return f;
    }
    let eps = i64::from(SGR_PARAMS[set][pass * 2 + 1]);
    let n = i64::from((2 * r + 1) * (2 * r + 1));
    let n2e = n * n * eps;
    let s = ((1i64 << 20) + n2e / 2) / n2e;
    let one_over_n = ((1i64 << 12) + n / 2) / n;
    let (aw, ah) = (w + 2, h + 2);
    let mut a_arr = vec![0i32; aw * ah];
    let mut b_arr = vec![0i32; aw * ah];
    for i in -1..h as i32 + 1 {
        // Pass 0 only reads odd rows of A and B
        if pass == 0 && (i & 1) == 0 {
            continue;
        }
        for j in -1..w as i32 + 1 {
            let mut a: i64 = 0;
            let mut b: i64 = 0;
            for dy in -r..=r {
                for dx in -r..=r {
                    let c = i64::from(src.get(x as i32 + j + dx, y as i32 + i + dy));
                    a += c * c;
                    b += c;
                }
            }
            a = round2_64(a, 2 * (bd - 8));
            let d = round2_64(b, bd - 8);
            let p = (a * n - d * d).max(0);
            let z = round2_64(p * s, 20);
            let a2 = if z >= 255 {
                256
            } else if z == 0 {
                1
            } else {
                ((z << 8) + z / 2) / (z + 1)
            };
            let b2 = ((1 << 8) - a2) * b * one_over_n;
            let idx = (i + 1) as usize * aw + (j + 1) as usize;
            a_arr[idx] = a2 as i32;
            b_arr[idx] = round2_64(b2, 12) as i32;
        }
    }
    for i in 0..h {
        let shift = if pass == 0 && (i & 1) == 1 { 4 } else { 5 };
        for j in 0..w {
            let mut a = 0i64;
            let mut b = 0i64;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let weight = if pass == 0 {
                        if ((i as i32 + dy) & 1) != 0 {
                            if dx == 0 { 6 } else { 5 }
                        } else {
                            0
                        }
                    } else if dx == 0 || dy == 0 {
                        4
                    } else {
                        3
                    };
                    if weight == 0 {
                        continue;
                    }
                    let idx = (i as i32 + 1 + dy) as usize * aw + (j as i32 + 1 + dx) as usize;
                    a += weight * i64::from(a_arr[idx]);
                    b += weight * i64::from(b_arr[idx]);
                }
            }
            let v = a * i64::from(src.get((x + j) as i32, (y + i) as i32)) + b;
            f[i * w + j] = round2_64(v, 8 + shift - 4) as i32;
        }
    }
    f
}

#[allow(clippy::too_many_arguments)]
fn self_guided(
    src: &Source,
    unit: &LrUnit,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    bd: u32,
    out: &mut [u16],
    stride: usize,
) {
    let set = unit.sgr_set & 15;
    let flt0 = box_filter(src, x, y, w, h, set, 0, bd);
    let flt1 = box_filter(src, x, y, w, h, set, 1, bd);
    let w0 = i64::from(unit.sgr_xqd[0]);
    let w1 = i64::from(unit.sgr_xqd[1]);
    let w2 = (1 << 7) - w0 - w1;
    let r0 = SGR_PARAMS[set][0];
    let r1 = SGR_PARAMS[set][2];
    let pmax = (1i64 << bd) - 1;
    for i in 0..h {
        for j in 0..w {
            let u = i64::from(src.get((x + j) as i32, (y + i) as i32)) << 4;
            let mut v = w1 * u;
            v += if r0 != 0 {
                w0 * i64::from(flt0[i * w + j])
            } else {
                w0 * u
            };
            v += if r1 != 0 {
                w2 * i64::from(flt1[i * w + j])
            } else {
                w2 * u
            };
            out[(y + i) * stride + x + j] = round2_64(v, 4 + 7).clamp(0, pmax) as u16;
        }
    }
}

/// The loop restoration process: filters `lr` (a copy of the upscaled CDEF output) in place, reading the
/// upscaled CDEF output and the upscaled deblocked frame.
pub fn restore_frame(
    st: &FrameState,
    h: &FrameHeader,
    cdef: &FrameBuf,
    deblocked: &FrameBuf,
    lr: &mut FrameBuf,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(), crate::decode::Av1Error> {
    if !h.uses_lr {
        return Ok(());
    }
    let bd = u32::from(cdef.bit_depth);
    for plane in 0..cdef.planes.len() {
        let kind = h.frame_restoration_type[plane];
        if kind == RESTORE_NONE {
            continue;
        }
        let (sx, sy) = if plane > 0 {
            (cdef.sub_x as u32, cdef.sub_y as u32)
        } else {
            (0, 0)
        };
        let unit_size = h.loop_restoration_size[plane];
        let unit_rows = st.lr_rows[plane];
        let unit_cols = st.lr_cols[plane];
        let plane_end_x = round2(h.upscaled_width as i32, sx) - 1;
        let plane_end_y = round2(h.frame_height as i32, sy) - 1;
        let cp = &cdef.planes[plane];
        let dp = &deblocked.planes[plane];
        let stride = cp.stride;
        let out_stride = lr.planes[plane].stride;
        let out = &mut lr.planes[plane].data;
        // Stripes, by luma row of 4x4 blocks
        let luma_rows = (h.frame_height as usize).div_ceil(4);
        let mut row = 0;
        while row < luma_rows {
            crate::decode::inspect::check(cancelled)?;
            let stripe = (row * 4 + 8) / 64;
            let stripe_start = (-8 + 64 * stripe as i32) >> sy;
            let stripe_end = stripe_start + (64 >> sy) - 1;
            // The 4x4 rows in this stripe
            let mut next = row;
            while next < luma_rows && (next * 4 + 8) / 64 == stripe {
                next += 1;
            }
            let y0 = ((row * 4) >> sy) as i32;
            let y1 = (((next * 4) >> sy) as i32).min(plane_end_y + 1);
            let unit_row = (unit_rows - 1).min(((row * 4 + 8) >> sy) / unit_size);
            let src = Source {
                cdef: &cp.data,
                deblocked: &dp.data,
                stride,
                end_x: plane_end_x,
                end_y: plane_end_y,
                stripe_start,
                stripe_end,
            };
            if y1 > y0 {
                for unit_col in 0..unit_cols {
                    let x0 = (unit_col * unit_size) as i32;
                    let x1 = if unit_col + 1 == unit_cols {
                        plane_end_x + 1
                    } else {
                        ((unit_col + 1) * unit_size) as i32
                    }
                    .min(plane_end_x + 1);
                    if x1 <= x0 {
                        continue;
                    }
                    let Some(unit) = st.lr[plane].get(unit_row * unit_cols + unit_col) else {
                        continue;
                    };
                    let (x, y, w, hh) = (
                        x0 as usize,
                        y0 as usize,
                        (x1 - x0) as usize,
                        (y1 - y0) as usize,
                    );
                    match unit.kind {
                        RESTORE_WIENER => wiener(&src, unit, x, y, w, hh, bd, out, out_stride),
                        RESTORE_SGRPROJ => {
                            self_guided(&src, unit, x, y, w, hh, bd, out, out_stride)
                        }
                        _ => {}
                    }
                }
            }
            row = next;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_counts_round_to_the_nearest() {
        assert_eq!(count_units(64, 100), 2);
        assert_eq!(count_units(64, 95), 1);
        assert_eq!(count_units(256, 10), 1);
        assert_eq!(count_units(64, 160), 3);
    }

    fn flat_source(v: u16) -> (Vec<u16>, Vec<u16>) {
        (vec![v; 32 * 32], vec![v; 32 * 32])
    }

    #[test]
    fn filters_keep_a_flat_area_flat() {
        let (c, d) = flat_source(90);
        let src = Source {
            cdef: &c,
            deblocked: &d,
            stride: 32,
            end_x: 31,
            end_y: 31,
            stripe_start: -8,
            stripe_end: 55,
        };
        let mut out = vec![0u16; 32 * 32];
        let unit = LrUnit {
            kind: RESTORE_WIENER,
            wiener: [[3, -7, 15], [-2, 5, 10]],
            ..Default::default()
        };
        wiener(&src, &unit, 4, 4, 8, 8, 8, &mut out, 32);
        assert!((4..12).all(|y| (4..12).all(|x| out[y * 32 + x] == 90)));
        for set in 0..16 {
            let unit = LrUnit {
                kind: RESTORE_SGRPROJ,
                sgr_set: set,
                sgr_xqd: [-32, 31],
                ..Default::default()
            };
            self_guided(&src, &unit, 4, 4, 8, 8, 8, &mut out, 32);
            assert!(
                (4..12).all(|y| (4..12).all(|x| out[y * 32 + x].abs_diff(90) <= 1)),
                "set {set}"
            );
        }
    }

    #[test]
    fn outside_the_stripe_the_deblocked_rows_are_read() {
        let c = vec![1u16; 32 * 32];
        let mut d = vec![2u16; 32 * 32];
        d[5 * 32] = 7;
        let src = Source {
            cdef: &c,
            deblocked: &d,
            stride: 32,
            end_x: 31,
            end_y: 31,
            stripe_start: 8,
            stripe_end: 23,
        };
        assert_eq!(src.get(0, 10), 1);
        assert_eq!(src.get(0, 7), 2);
        // Three rows above reads the second row above
        assert_eq!(src.get(0, 5), 2);
        assert_eq!(src.get(0, 6), 2);
        assert_eq!(src.get(0, 30), 2);
        assert_eq!(src.get(-5, 100), 2);
    }
}
