use crate::gdf_tables::{GDF_ALPHA, GDF_BIAS, GDF_INTER_ERROR, GDF_INTRA_ERROR, GDF_WEIGHT};
use crate::intops::{apply_sign, iclip, imax, imin};
use crate::pixel::Pixel;
use crate::tables::PC_WIENER_LUT_TO_CLASS;

pub const LR_HAVE_LEFT: u8 = 1 << 0;
pub const LR_HAVE_RIGHT: u8 = 1 << 1;
pub const LR_HAVE_TOP: u8 = 1 << 2;
pub const LR_HAVE_BOTTOM: u8 = 1 << 3;
pub const LR_HAVE_TOP_INTEGRATED: u8 = 1 << 4;
pub const LR_HAVE_BOTTOM_INTEGRATED: u8 = 1 << 5;
// At an isolated interior tile row, vertical luma taps are clipped
// individually to that tile after deriving their frame coordinates.
const LR_TILE_TOP: u8 = 1 << 6;
const LR_TILE_BOTTOM: u8 = 1 << 7;

pub const PC_WIENER_NORMALIZER: [u16; 4] = [3739, 3273, 3074, 7];

static MODE_WEIGHTS: [[i16; 3]; 4] = [
    [-527, 15325, 321],
    [26436, -17705, 17905],
    [366, -147, -194],
    [202, -267, -179],
];

static MODE_OFFSETS: [i16; 4] = [-547, -21565, -573, -680];

/// Reinterpret a pixel slice as bytes. Only valid when `P == u8`
/// (`P::BITDEPTH == 8`); used to route the 8bpc arm into the u8 SIMD kernels.
#[inline]
fn as_u8_slice<P: Pixel>(s: &[P]) -> &[u8] {
    debug_assert_eq!(P::BITDEPTH, 8);
    // SAFETY: caller guarantees P::BITDEPTH == 8 => P == u8.
    unsafe { std::slice::from_raw_parts(s.as_ptr() as *const u8, s.len()) }
}

#[inline]
fn as_u8_slice_mut<P: Pixel>(s: &mut [P]) -> &mut [u8] {
    debug_assert_eq!(P::BITDEPTH, 8);
    // SAFETY: caller guarantees P::BITDEPTH == 8 => P == u8.
    unsafe { std::slice::from_raw_parts_mut(s.as_mut_ptr() as *mut u8, s.len()) }
}

pub fn get_qval_given_tskip(mut qstep: i32, tskip: i32, i: usize, bitdepth_min_8: i32) -> i32 {
    qstep = (qstep + ((1 << bitdepth_min_8) >> 1)) >> bitdepth_min_8;
    let prod = (tskip * qstep + 128) >> 8;
    let qval = MODE_WEIGHTS[i][0] as i32 * (tskip << 5)
        + MODE_WEIGHTS[i][1] as i32 * qstep
        + MODE_WEIGHTS[i][2] as i32 * prod;
    let abs_qval = qval.abs();
    let qval = apply_sign((abs_qval + (1 << 12)) >> 13, qval);
    255 * (MODE_OFFSETS[i] as i32 + qval)
}

/// Backup a row with edge extension. `dst` and `src` are indexed with `o` as the
/// origin (position 0 in C). Left edge fills dst[o-edge_len..o], right fills
/// dst[o+w..o+w+edge_len].
pub fn backup_row<P: Pixel>(
    dst: &mut [P],
    o: usize,
    src: &[P],
    src_o: usize,
    left: &[P],
    left_off: usize,
    w: usize,
    edge_len: usize,
    edges: u8,
) {
    if edges & LR_HAVE_LEFT != 0 {
        for x in 0..edge_len {
            dst[o - edge_len + x] = left[left_off - edge_len + x];
        }
    } else {
        dst[o - edge_len..o].fill(src[src_o]);
    }

    dst[o..o + w].copy_from_slice(&src[src_o..src_o + w]);

    if edges & LR_HAVE_RIGHT != 0 {
        dst[o + w..o + w + edge_len].copy_from_slice(&src[src_o + w..src_o + w + edge_len]);
    } else {
        dst[o + w..o + w + edge_len].fill(src[src_o + w - 1]);
    }
}

/// Backup N pixels per row for U rows, right-aligned in a [u8; 6] buffer.
/// Copies src[off-n..off] into dst[row][6-n..6] per row, advancing by stride.
/// Backup a row from LPF buffer with edge extension.
pub fn backup_row_lpf<P: Pixel>(
    dst: &mut [P],
    o: usize,
    src: &[P],
    src_o: usize,
    w: usize,
    edge_len: usize,
    edges: u8,
) {
    if edges & LR_HAVE_LEFT != 0 {
        for x in 0..edge_len {
            dst[o - edge_len + x] = src[src_o - edge_len + x];
        }
    } else {
        dst[o - edge_len..o].fill(src[src_o]);
    }

    dst[o..o + w].copy_from_slice(&src[src_o..src_o + w]);

    if edges & LR_HAVE_RIGHT != 0 {
        dst[o + w..o + w + edge_len].copy_from_slice(&src[src_o + w..src_o + w + edge_len]);
    } else {
        dst[o + w..o + w + edge_len].fill(src[src_o + w - 1]);
    }
}

/// Compute 2x2 gradient features for 4 directions.
/// `rows[row_off]` is the first center row. `col_off` is the column origin
/// in each row (matching the C convention where row pointers are pre-offset).
pub fn compute_gradient_row<P: Pixel>(
    dst: &mut [[u16; 4]],
    rows: &[&[P]],
    row_off: usize,
    col_off: usize,
    w: usize,
    shift: u32,
) {
    let offs: [[i32; 2]; 4] = [[1, 0], [0, 1], [1, 1], [-1, 1]];
    let ncells = (w + 2 + 1) >> 1; // number of output cells (x1 = 0,2,..,<w+2)

    // SIMD (8bpc only): process full groups of 4 output cells (= 8 input
    // columns) per direction; the 8-wide load reads columns
    // [col_off+cell*2-1 .. +8], which stays in-bounds only for full groups, so
    // a partial trailing group falls back to scalar below. The HBD arm runs the
    // scalar loop for all cells.
    let full_groups = if P::BITDEPTH == 8 { ncells / 4 } else { 0 };
    if P::BITDEPTH == 8 {
        for g in 0..full_groups {
            let base_cell = g * 4;
            let col0 = col_off + base_cell * 2;
            for d in 0..4 {
                let dy = offs[d][0];
                let dx = offs[d][1];
                // SAFETY: P::BITDEPTH == 8 => P == u8.
                let as_u8 = |s: &[P]| unsafe {
                    std::slice::from_raw_parts(s.as_ptr() as *const u8, s.len())
                };
                let center_rows = [as_u8(rows[row_off - 1]), as_u8(rows[row_off])];
                let a_rows = [
                    as_u8(rows[(row_off as i32 - 1 - dy) as usize]),
                    as_u8(rows[(row_off as i32 - dy) as usize]),
                ];
                let c_rows = [
                    as_u8(rows[(row_off as i32 - 1 + dy) as usize]),
                    as_u8(rows[(row_off as i32 + dy) as usize]),
                ];
                crate::simd::gdf_gradient_group(
                    dst,
                    d,
                    base_cell,
                    4,
                    center_rows,
                    a_rows,
                    c_rows,
                    col0,
                    dx,
                    shift,
                );
            }
        }
    }

    // Scalar tail (8bpc: remaining < 4 cells; HBD: everything).
    let mut x1 = (full_groups * 4) * 2;
    while x1 < w + 2 {
        for d in 0..4 {
            let mut grad = 0i32;
            for x2 in 0..2usize {
                let x = col_off + x1 + x2;
                for y in 0..2 {
                    let dy = offs[d][0];
                    let dx = offs[d][1];
                    let ry = row_off + y;
                    let a = Into::<i32>::into(
                        rows[(ry as i32 - 1 - dy) as usize][(x as i32 - 1 - dx) as usize],
                    ) >> shift;
                    let b = Into::<i32>::into(rows[ry - 1][x - 1]) >> shift;
                    let c = Into::<i32>::into(
                        rows[(ry as i32 - 1 + dy) as usize][(x as i32 - 1 + dx) as usize],
                    ) >> shift;
                    grad += (b * 2 - a - c).abs();
                }
            }
            dst[x1 >> 1][d] = grad as u16;
        }
        x1 += 2;
    }
}

/// Compute PC-Wiener class LUT index from gradient features and skip mask.
pub fn get_class_lut_idx<P: Pixel>(
    rows: &[&[P]],
    row_center: usize,
    col_off: usize,
    noskip_mask: &[u16],
    base_q: i32,
    bx: usize,
    by: usize,
    bh: usize,
    bitdepth_min_8: i32,
) -> i32 {
    let mut f = [0i32; 3];
    let mut s = 0i32;

    for dy in -1i32..=4 {
        for dx in -1i32..=4 {
            let x = (col_off as i32 + bx as i32 * 4 + dx) as usize;
            let y = (row_center as i32 + dy) as usize;
            let m = Into::<i32>::into(rows[y][x]);
            let up = Into::<i32>::into(rows[y - 1][x]);
            let down = Into::<i32>::into(rows[y + 1][x]);
            let vert = up - 2 * m + down;

            let up_right = Into::<i32>::into(rows[y - 1][x + 1]);
            let down_left = Into::<i32>::into(rows[y + 1][x.wrapping_sub(1)]);
            let anti_diag = up_right - 2 * m + down_left;

            let down_right = Into::<i32>::into(rows[y + 1][x + 1]);
            let up_left = Into::<i32>::into(rows[y - 1][x.wrapping_sub(1)]);
            let diag = up_left - 2 * m + down_right;

            f[0] += vert.abs();
            f[1] += anti_diag.abs();
            f[2] += diag.abs();
        }
    }

    let num_pixels: [u8; 3] = [16, 4, 1];
    for dy in -1i32..=1 {
        for dx in -1i32..=1 {
            let edge = (dy != 0) as usize + (dx != 0) as usize;
            let fx = iclip((bx & 15) as i32 + dx, 0, 15) as usize;
            let fy = iclip(by as i32 + dy, 0, bh as i32 - 1) as usize;
            s += num_pixels[edge] as i32 * (((noskip_mask[fy] >> fx) & 1) == 0) as i32;
        }
    }

    // The gradient features are computed on raw (bitdepth-wide) samples and
    // normalized back to the 8-bit domain (looprestoration_tmpl.c:503-506).
    let rnd = (1 << bitdepth_min_8) >> 1;
    for i in 0..3 {
        // C computes this as `int * int` (looprestoration_tmpl.c:505). Valid
        // samples keep `f[i] * normalizer` inside i32 (max ~1.1e9 at 12-bit),
        // but a malformed stream can leave out-of-range values in the HBD sample
        // buffer, overflowing the multiply. Wrap to match C's signed-overflow
        // behaviour (a defined, if garbage, class index) instead of panicking.
        f[i] = f[i]
            .wrapping_mul(PC_WIENER_NORMALIZER[i] as i32)
            .wrapping_add(rnd)
            >> bitdepth_min_8;
    }
    s *= PC_WIENER_NORMALIZER[3] as i32;

    let mut qval = (imax(0, get_qval_given_tskip(base_q, s, 0, bitdepth_min_8)) + (1 << 13)) >> 14;
    qval = imin(qval, 255) >> 5;
    let mut lut_idx = qval << 9;
    for i in 0..3 {
        qval = (imax(
            0,
            f[i] + get_qval_given_tskip(base_q, s, i + 1, bitdepth_min_8),
        ) + (1 << 13))
            >> 14;
        qval = imin(qval, 255) >> 5;
        lut_idx |= qval << (3 * (2 - i));
    }
    lut_idx
}

pub fn gdf_add<P: Pixel>(
    p: &mut [P],
    stride: usize,
    err: &[i8],
    err_stride: usize,
    w: usize,
    h: usize,
    scale: i32,
    ll_mask: &[[u16; 4]],
    bitdepth: u32,
) {
    // GDF error is trained in a 12-bit domain; scale down to the coded depth
    // (looprestoration_tmpl.c gdf_add_c: shift = 12 - bitdepth).
    let shift = 12 - bitdepth as i32;
    let rnd = (1 << shift) >> 1;
    let bdmax = (1i32 << bitdepth) - 1;
    let bw = w >> 2;
    for by in 0..h >> 2 {
        let skip_mask = ll_mask[by][0];
        let mut bx = 0usize;
        while bx < bw {
            if skip_mask & (1 << bx) != 0 {
                bx += 1;
                continue;
            }
            // Batch consecutive non-skipped 4x4 blocks into one run per row.
            let bx_start = bx;
            bx += 1;
            while bx < bw && skip_mask & (1 << bx) == 0 {
                bx += 1;
            }
            let x0 = bx_start << 2;
            let n = (bx - bx_start) << 2;
            for y in by * 4..by * 4 + 4 {
                if P::BITDEPTH == 8 {
                    // SAFETY: P::BITDEPTH == 8 => P == u8.
                    let row = unsafe {
                        std::slice::from_raw_parts_mut(
                            p[y * stride + x0..].as_mut_ptr() as *mut u8,
                            p.len() - (y * stride + x0),
                        )
                    };
                    crate::simd::gdf_add_run(row, &err[y * err_stride + x0..], scale, n);
                } else {
                    let po = y * stride + x0;
                    let eo = y * err_stride + x0;
                    for i in 0..n {
                        let diff = err[eo + i] as i32 * scale;
                        let v = Into::<i32>::into(p[po + i])
                            + apply_sign((diff.abs() + rnd) >> shift, diff);
                        p[po + i] = P::from_i32(iclip(v, 0, bdmax));
                    }
                }
            }
        }
    }
}

pub const REST_UNIT_STRIDE: usize = 76;
const ROW_ORIGIN: usize = 6;

pub static GDF_COORDS: [[i8; 2]; 18] = [
    [6, 0],
    [5, 0],
    [4, 0],
    [3, 0],
    [2, 1],
    [2, 0],
    [2, -1],
    [1, 2],
    [1, 1],
    [1, 0],
    [1, -1],
    [1, -2],
    [0, 6],
    [0, 5],
    [0, 4],
    [0, 3],
    [0, 2],
    [0, 1],
];

const GRADIENT_BUF_STRIDE: usize = 33;

pub static WIENER_NS_CONFIG_UV: [[i8; 2]; 6] = [[1, 0], [0, 1], [1, 1], [-1, 1], [2, 0], [0, 2]];

pub static WIENER_NS_CONFIG_UV_FROM_Y: [[i8; 2]; 12] = [
    [1, 0],
    [-1, 0],
    [0, 1],
    [0, -1],
    [1, 1],
    [-1, -1],
    [-1, 1],
    [1, -1],
    [2, 0],
    [-2, 0],
    [0, 2],
    [0, -2],
];

pub static PC_WIENER_CONFIG: [[i8; 2]; 12] = [
    [1, 0],
    [0, 1],
    [2, 0],
    [0, 2],
    [1, 1],
    [-1, 1],
    [2, 1],
    [2, -1],
    [1, 2],
    [1, -2],
    [3, 0],
    [0, 3],
];

pub static WIENER_NS_CONFIG_Y: [[i8; 2]; 16] = [
    [1, 0],
    [0, 1],
    [2, 0],
    [0, 2],
    [1, 1],
    [-1, 1],
    [2, 1],
    [2, -1],
    [1, 2],
    [1, -2],
    [3, 0],
    [0, 3],
    [4, 0],
    [0, 4],
    [3, 3],
    [3, -3],
];

pub fn backup_row_luma<P: Pixel>(
    dst: &mut [P],
    o: usize,
    src: &[P],
    src_o: usize,
    src_stride: usize,
    w: usize,
    edges: u8,
    ss_hor: usize,
    ss_ver: usize,
    cfl_ds_flt: i32,
) {
    // §7.20.3 get_luma_sample. Clip before downsampling. In 4:2:2
    // the last chroma column reads the first of the final two Y samples.
    let step = 1usize << ss_hor;
    let start = if edges & LR_HAVE_LEFT != 0 { 4 } else { 0 };
    let end = if edges & LR_HAVE_RIGHT != 0 { w + 4 } else { w };
    for x in (0..start + end).step_by(step) {
        let i = src_o - start + x;
        let v = Into::<i32>::into(src[i]);
        let sample = match (ss_ver, cfl_ds_flt) {
            (1, 0 | 3) => {
                (v + Into::<i32>::into(src[i + 1])
                    + Into::<i32>::into(src[i + src_stride])
                    + Into::<i32>::into(src[i + src_stride + 1]))
                    >> 2
            }
            (1, 1) => (v + Into::<i32>::into(src[i + src_stride])) >> 1,
            _ => v,
        };
        dst[o - start + x] = P::from_i32(sample);
    }
    if start == 0 {
        let first = dst[o];
        dst[o - 4..o].fill(first);
    }
    if end == w {
        let last = dst[o + w - step];
        dst[o + w..o + w + 4].fill(last);
    }
}

pub fn ns_wiener_single_y<P: Pixel>(
    p: &mut [P],
    p_off: usize,
    stride: usize,
    left: &[[P; 6]],
    lpf: &[P],
    lpf_off: usize,
    lpf_bottom: &[P],
    lpf_bottom_off: usize,
    w: usize,
    h: usize,
    filter: &[i8; 16],
    edges: u8,
    ll_mask: &[[u16; 4]],
    bitdepth: u32,
) {
    let mut row_buffers = [[P::default(); REST_UNIT_STRIDE]; 9];
    let mut ptrs: [usize; 9] = [0; 9];
    let o = ROW_ORIGIN;

    backup_row(&mut row_buffers[4], o, &*p, p_off, &left[0], 6, w, 4, edges);
    ptrs[4] = 4;

    if edges & LR_HAVE_TOP_INTEGRATED != 0 {
        let mut loff = lpf_off;
        for i in 0..4 {
            backup_row_lpf(&mut row_buffers[i], o, lpf, loff, w, 4, edges);
            loff += stride;
            ptrs[i] = i;
        }
    } else if edges & LR_HAVE_TOP != 0 {
        backup_row_lpf(&mut row_buffers[2], o, lpf, lpf_off, w, 4, edges);
        ptrs[2] = 2;
        backup_row_lpf(&mut row_buffers[3], o, lpf, lpf_off + stride, w, 4, edges);
        ptrs[3] = 3;
        ptrs[0] = 2;
        ptrs[1] = 2;
    } else {
        ptrs[0] = 4;
        ptrs[1] = 4;
        ptrs[2] = 4;
        ptrs[3] = 4;
    }

    backup_row(
        &mut row_buffers[5],
        o,
        &*p,
        p_off + stride,
        &left[1],
        6,
        w,
        4,
        edges,
    );
    ptrs[5] = 5;
    backup_row(
        &mut row_buffers[6],
        o,
        &*p,
        p_off + 2 * stride,
        &left[2],
        6,
        w,
        4,
        edges,
    );
    ptrs[6] = 6;
    backup_row(
        &mut row_buffers[7],
        o,
        &*p,
        p_off + 3 * stride,
        &left[3],
        6,
        w,
        4,
        edges,
    );
    ptrs[7] = 7;

    let mut bak_idx: usize = 8;

    for y in 0..h {
        if y + 4 < h {
            backup_row(
                &mut row_buffers[bak_idx],
                o,
                &*p,
                p_off + (y + 4) * stride,
                &left[y + 4],
                6,
                w,
                4,
                edges,
            );
            ptrs[8] = bak_idx;
        } else if edges & LR_HAVE_BOTTOM_INTEGRATED != 0 {
            backup_row_lpf(
                &mut row_buffers[bak_idx],
                o,
                &*p,
                p_off + (y + 4) * stride,
                w,
                4,
                edges,
            );
            ptrs[8] = bak_idx;
        } else if y + 2 < h && edges & LR_HAVE_BOTTOM != 0 {
            let offset_y = y + 4 - h;
            backup_row_lpf(
                &mut row_buffers[bak_idx],
                o,
                lpf_bottom,
                lpf_bottom_off + offset_y * stride,
                w,
                4,
                edges,
            );
            ptrs[8] = bak_idx;
        } else {
            ptrs[8] = ptrs[7];
        }

        bak_idx += 1;
        if bak_idx == 9 {
            bak_idx = 0;
        }

        let refs: [&[P]; 9] = core::array::from_fn(|i| &row_buffers[ptrs[i]] as &[P]);
        let skip_mask = ll_mask[y >> 2][0];
        let dst_row = &mut p[p_off + y * stride..];
        let bw = w >> 2;
        let mut bx = 0usize;
        while bx < bw {
            if skip_mask & (1 << bx) != 0 {
                bx += 1;
                continue;
            }
            let bx_start = bx;
            bx += 1;
            while bx < bw && skip_mask & (1 << bx) == 0 {
                bx += 1;
            }
            let x0 = bx_start << 2;
            let n = (bx - bx_start) << 2;
            if P::BITDEPTH == 8 {
                let taps: [crate::simd::WienerTap; 16] = core::array::from_fn(|i| {
                    let dy = WIENER_NS_CONFIG_Y[i][0] as i32;
                    let dx = WIENER_NS_CONFIG_Y[i][1] as i32;
                    crate::simd::WienerTap {
                        row_p: as_u8_slice(refs[(4 + dy) as usize]),
                        row_m: as_u8_slice(refs[(4 - dy) as usize]),
                        dx,
                        coef: filter[i] as i32,
                    }
                });
                crate::simd::ns_wiener_fir_run(
                    as_u8_slice_mut(&mut dst_row[x0..x0 + n]),
                    as_u8_slice(refs[4]),
                    o + x0,
                    &taps,
                    n,
                );
            } else {
                // Scalar HBD arm (looprestoration_tmpl.c ns_wiener_single_y_c).
                let bdmax = (1i32 << bitdepth) - 1;
                for j in 0..n {
                    let c = o + x0 + j;
                    let m = Into::<i32>::into(refs[4][c]);
                    let mut s = m << 7;
                    for (i, cfg) in WIENER_NS_CONFIG_Y.iter().enumerate() {
                        let dy = cfg[0] as i32;
                        let dx = cfg[1] as i32;
                        let a =
                            Into::<i32>::into(refs[(4 + dy) as usize][(c as i32 + dx) as usize]);
                        let b =
                            Into::<i32>::into(refs[(4 - dy) as usize][(c as i32 - dx) as usize]);
                        s += (a + b - 2 * m) * filter[i] as i32;
                    }
                    dst_row[x0 + j] = P::from_i32(iclip((s + 64) >> 7, 0, bdmax));
                }
            }
        }

        for r in 0..8 {
            ptrs[r] = ptrs[r + 1];
        }
    }
}

fn wiener_multi<P: Pixel>(
    p: &mut [P],
    p_off: usize,
    stride: usize,
    left: &[[P; 6]],
    lpf: &[P],
    lpf_off: usize,
    lpf_bottom: &[P],
    lpf_bottom_off: usize,
    w: usize,
    h: usize,
    filters_user: Option<&[[i8; 18]]>,
    filters_pretrained: Option<&[[i16; 13]]>,
    subclass_lut: &[u8],
    noskip_mask: &[u16],
    base_q: i32,
    edges: u8,
    ll_mask: &[[u16; 4]],
    bitdepth: u32,
) {
    let mut classes = [0u8; 16];
    let mut row_buffers = [[P::default(); REST_UNIT_STRIDE]; 10];
    let mut ptrs: [usize; 10] = [0; 10];
    let o = ROW_ORIGIN;

    backup_row(&mut row_buffers[4], o, &*p, p_off, &left[0], 6, w, 4, edges);
    ptrs[4] = 4;

    if edges & LR_HAVE_TOP_INTEGRATED != 0 {
        let mut loff = lpf_off;
        for i in 0..4 {
            backup_row_lpf(&mut row_buffers[i], o, lpf, loff, w, 4, edges);
            loff += stride;
            ptrs[i] = i;
        }
    } else if edges & LR_HAVE_TOP != 0 {
        backup_row_lpf(&mut row_buffers[2], o, lpf, lpf_off, w, 4, edges);
        ptrs[2] = 2;
        backup_row_lpf(&mut row_buffers[3], o, lpf, lpf_off + stride, w, 4, edges);
        ptrs[3] = 3;
        ptrs[0] = 2;
        ptrs[1] = 2;
    } else {
        ptrs[0] = 4;
        ptrs[1] = 4;
        ptrs[2] = 4;
        ptrs[3] = 4;
    }

    backup_row(
        &mut row_buffers[5],
        o,
        &*p,
        p_off + stride,
        &left[1],
        6,
        w,
        4,
        edges,
    );
    ptrs[5] = 5;
    backup_row(
        &mut row_buffers[6],
        o,
        &*p,
        p_off + 2 * stride,
        &left[2],
        6,
        w,
        4,
        edges,
    );
    ptrs[6] = 6;
    backup_row(
        &mut row_buffers[7],
        o,
        &*p,
        p_off + 3 * stride,
        &left[3],
        6,
        w,
        4,
        edges,
    );
    ptrs[7] = 7;

    let mut bak_idx: usize = 8;
    let bh = h >> 2;
    let bw = w >> 2;

    for by in 0..bh {
        let by4 = by << 2;

        if by + 1 < bh {
            backup_row(
                &mut row_buffers[bak_idx],
                o,
                &*p,
                p_off + (by4 + 4) * stride,
                &left[by4 + 4],
                6,
                w,
                4,
                edges,
            );
            ptrs[8] = bak_idx;
            backup_row(
                &mut row_buffers[9],
                o,
                &*p,
                p_off + (by4 + 5) * stride,
                &left[by4 + 5],
                6,
                w,
                4,
                edges,
            );
            ptrs[9] = 9;
        } else if edges & LR_HAVE_BOTTOM_INTEGRATED != 0 {
            backup_row_lpf(
                &mut row_buffers[bak_idx],
                o,
                &*p,
                p_off + (by4 + 4) * stride,
                w,
                4,
                edges,
            );
            ptrs[8] = bak_idx;
            backup_row_lpf(
                &mut row_buffers[9],
                o,
                &*p,
                p_off + (by4 + 5) * stride,
                w,
                4,
                edges,
            );
            ptrs[9] = 9;
        } else if edges & LR_HAVE_BOTTOM != 0 {
            backup_row_lpf(
                &mut row_buffers[bak_idx],
                o,
                lpf_bottom,
                lpf_bottom_off,
                w,
                4,
                edges,
            );
            ptrs[8] = bak_idx;
            backup_row_lpf(
                &mut row_buffers[9],
                o,
                lpf_bottom,
                lpf_bottom_off + stride,
                w,
                4,
                edges,
            );
            ptrs[9] = 9;
        } else {
            ptrs[8] = ptrs[7];
            ptrs[9] = ptrs[7];
        }

        {
            let refs: [&[P]; 10] = core::array::from_fn(|i| &row_buffers[ptrs[i]] as &[P]);
            for bx in 0..bw {
                let lut_idx = get_class_lut_idx(
                    &refs,
                    4,
                    o,
                    noskip_mask,
                    base_q,
                    bx,
                    by,
                    bh,
                    bitdepth as i32 - 8,
                );
                let cls = PC_WIENER_LUT_TO_CLASS[lut_idx as usize];
                classes[bx] = subclass_lut[cls as usize];
            }
        }

        for y in by4..by4 + 4 {
            if y + 4 < h {
                backup_row(
                    &mut row_buffers[bak_idx],
                    o,
                    &*p,
                    p_off + (y + 4) * stride,
                    &left[y + 4],
                    6,
                    w,
                    4,
                    edges,
                );
                ptrs[8] = bak_idx;
            } else if edges & LR_HAVE_BOTTOM_INTEGRATED != 0 {
                backup_row_lpf(
                    &mut row_buffers[bak_idx],
                    o,
                    &*p,
                    p_off + (y + 4) * stride,
                    w,
                    4,
                    edges,
                );
                ptrs[8] = bak_idx;
            } else if y + 2 < h && edges & LR_HAVE_BOTTOM != 0 {
                let offset_y = y + 4 - h;
                backup_row_lpf(
                    &mut row_buffers[bak_idx],
                    o,
                    lpf_bottom,
                    lpf_bottom_off + offset_y * stride,
                    w,
                    4,
                    edges,
                );
                ptrs[8] = bak_idx;
            } else {
                ptrs[8] = ptrs[7];
            }

            bak_idx += 1;
            if bak_idx == 9 {
                bak_idx = 0;
            }

            // Row references for the FIR taps; immutable borrow of row_buffers
            // (disjoint from the mutable `p` we write).
            let refs: [&[P]; 10] = core::array::from_fn(|i| &row_buffers[ptrs[i]] as &[P]);
            let skip_mask = ll_mask[y >> 2][0];
            let dst_row = &mut p[p_off + y * stride..];

            // Batch consecutive non-skipped bx that share the same class into a
            // single SIMD FIR run (every pixel in the run uses one filter; the
            // run breaks at any skip or class change, so it stays bit-exact).
            let mut bx = 0usize;
            while bx < bw {
                if skip_mask & (1 << bx) != 0 {
                    bx += 1;
                    continue;
                }
                let cls = classes[bx];
                let bx_start = bx;
                bx += 1;
                while bx < bw && skip_mask & (1 << bx) == 0 && classes[bx] == cls {
                    bx += 1;
                }
                let x0 = bx_start << 2;
                let n = (bx - bx_start) << 2;
                let col0 = o + x0;

                if let Some(fu) = filters_user {
                    let filter = &fu[cls as usize];
                    if P::BITDEPTH == 8 {
                        let taps: [crate::simd::WienerTap; 16] = core::array::from_fn(|i| {
                            let dy = WIENER_NS_CONFIG_Y[i][0] as i32;
                            let dx = WIENER_NS_CONFIG_Y[i][1] as i32;
                            crate::simd::WienerTap {
                                row_p: as_u8_slice(refs[(4 + dy) as usize]),
                                row_m: as_u8_slice(refs[(4 - dy) as usize]),
                                dx,
                                coef: filter[i] as i32,
                            }
                        });
                        crate::simd::ns_wiener_fir_run(
                            as_u8_slice_mut(&mut dst_row[x0..x0 + n]),
                            as_u8_slice(refs[4]),
                            col0,
                            &taps,
                            n,
                        );
                    } else {
                        let bdmax = (1i32 << bitdepth) - 1;
                        for j in 0..n {
                            let c = col0 + j;
                            let m = Into::<i32>::into(refs[4][c]);
                            let mut s = m << 7;
                            for (i, cfg) in WIENER_NS_CONFIG_Y.iter().enumerate() {
                                let dy = cfg[0] as i32;
                                let dx = cfg[1] as i32;
                                let a = Into::<i32>::into(
                                    refs[(4 + dy) as usize][(c as i32 + dx) as usize],
                                );
                                let b = Into::<i32>::into(
                                    refs[(4 - dy) as usize][(c as i32 - dx) as usize],
                                );
                                s += (a + b - 2 * m) * filter[i] as i32;
                            }
                            dst_row[x0 + j] = P::from_i32(iclip((s + 64) >> 7, 0, bdmax));
                        }
                    }
                } else if let Some(fp) = filters_pretrained {
                    let filter = &fp[cls as usize];
                    if P::BITDEPTH == 8 {
                        let taps: [crate::simd::WienerTap; 12] = core::array::from_fn(|i| {
                            let dy = PC_WIENER_CONFIG[i][0] as i32;
                            let dx = PC_WIENER_CONFIG[i][1] as i32;
                            crate::simd::WienerTap {
                                row_p: as_u8_slice(refs[(4 + dy) as usize]),
                                row_m: as_u8_slice(refs[(4 - dy) as usize]),
                                dx,
                                coef: filter[i] as i32,
                            }
                        });
                        crate::simd::pc_wiener_fir_run(
                            as_u8_slice_mut(&mut dst_row[x0..x0 + n]),
                            as_u8_slice(refs[4]),
                            filter[12] as i32,
                            col0,
                            &taps,
                            n,
                        );
                    } else {
                        let bdmax = (1i32 << bitdepth) - 1;
                        for j in 0..n {
                            let c = col0 + j;
                            let m = Into::<i32>::into(refs[4][c]);
                            let mut s = m * filter[12] as i32;
                            for (i, cfg) in PC_WIENER_CONFIG.iter().enumerate() {
                                let dy = cfg[0] as i32;
                                let dx = cfg[1] as i32;
                                let a = Into::<i32>::into(
                                    refs[(4 + dy) as usize][(c as i32 + dx) as usize],
                                );
                                let b = Into::<i32>::into(
                                    refs[(4 - dy) as usize][(c as i32 - dx) as usize],
                                );
                                s += (a + b) * filter[i] as i32;
                            }
                            dst_row[x0 + j] = P::from_i32(iclip((s + 64) >> 7, 0, bdmax));
                        }
                    }
                }
            }

            for r in 0..8 {
                ptrs[r] = ptrs[r + 1];
            }
        }
    }
}

pub fn ns_wiener_multi<P: Pixel>(
    p: &mut [P],
    p_off: usize,
    stride: usize,
    left: &[[P; 6]],
    lpf: &[P],
    lpf_off: usize,
    lpf_bottom: &[P],
    lpf_bottom_off: usize,
    w: usize,
    h: usize,
    filters_user: &[[i8; 18]],
    subclass_lut: &[u8],
    noskip_mask: &[u16],
    base_q: i32,
    edges: u8,
    ll_mask: &[[u16; 4]],
    bitdepth: u32,
) {
    wiener_multi(
        p,
        p_off,
        stride,
        left,
        lpf,
        lpf_off,
        lpf_bottom,
        lpf_bottom_off,
        w,
        h,
        Some(filters_user),
        None,
        subclass_lut,
        noskip_mask,
        base_q,
        edges,
        ll_mask,
        bitdepth,
    );
}

pub fn pc_wiener<P: Pixel>(
    p: &mut [P],
    p_off: usize,
    stride: usize,
    left: &[[P; 6]],
    lpf: &[P],
    lpf_off: usize,
    lpf_bottom: &[P],
    lpf_bottom_off: usize,
    w: usize,
    h: usize,
    filters_pretrained: &[[i16; 13]],
    subclass_lut: &[u8],
    noskip_mask: &[u16],
    base_q: i32,
    edges: u8,
    ll_mask: &[[u16; 4]],
    bitdepth: u32,
) {
    wiener_multi(
        p,
        p_off,
        stride,
        left,
        lpf,
        lpf_off,
        lpf_bottom,
        lpf_bottom_off,
        w,
        h,
        None,
        Some(filters_pretrained),
        subclass_lut,
        noskip_mask,
        base_q,
        edges,
        ll_mask,
        bitdepth,
    );
}

const LUMA_BUF_STRIDE: usize = REST_UNIT_STRIDE + 64;

pub fn ns_wiener_single_uv<P: Pixel>(
    p: &mut [P],
    p_off: usize,
    stride: usize,
    left: &[[P; 6]],
    lpf: &[P],
    lpf_off: usize,
    lpf_bottom: &[P],
    lpf_bottom_off: usize,
    w: usize,
    h: usize,
    filter: &[i8; 18],
    luma: &[P],
    luma_off: usize,
    lstride: usize,
    luma_top: &[P],
    luma_top_off: usize,
    luma_bottom: &[P],
    luma_bottom_off: usize,
    ss_hor: usize,
    ss_ver: usize,
    ds_flt: i32,
    edges: u8,
    ll_mask: &[[u16; 4]],
    bitdepth: u32,
) {
    let bdmax = (1i32 << bitdepth) - 1;
    let mut c_buffers = [[P::default(); REST_UNIT_STRIDE]; 5];
    let mut l_buffers = [[P::default(); LUMA_BUF_STRIDE]; 5];
    let mut c_ptrs: [usize; 5] = [0; 5];
    let mut l_ptrs: [usize; 5] = [0; 5];
    let o = ROW_ORIGIN;
    let luma_w = w << ss_hor;

    backup_row(&mut c_buffers[2], o, &*p, p_off, &left[0], 6, w, 2, edges);
    c_ptrs[2] = 2;

    if edges & (LR_HAVE_TOP_INTEGRATED | LR_HAVE_TOP) != 0 {
        let mut loff = lpf_off;
        for i in 0..2 {
            backup_row_lpf(&mut c_buffers[i], o, lpf, loff, w, 2, edges);
            c_ptrs[i] = i;
            loff += stride;
        }
    } else {
        c_ptrs[0] = 2;
        c_ptrs[1] = 2;
    }

    backup_row(
        &mut c_buffers[3],
        o,
        &*p,
        p_off + stride,
        &left[1],
        6,
        w,
        2,
        edges,
    );
    c_ptrs[3] = 3;
    let mut bak_idx: usize = 4;

    backup_row_luma(
        &mut l_buffers[2],
        o,
        luma,
        luma_off,
        lstride,
        luma_w,
        edges,
        ss_hor,
        ss_ver,
        ds_flt,
    );
    l_ptrs[2] = 2;

    if edges & LR_HAVE_TOP_INTEGRATED != 0 {
        backup_row_luma(
            &mut l_buffers[0],
            o,
            luma,
            luma_off - (2 << ss_ver) * lstride,
            lstride,
            luma_w,
            edges,
            ss_hor,
            ss_ver,
            ds_flt,
        );
        l_ptrs[0] = 0;
        backup_row_luma(
            &mut l_buffers[1],
            o,
            luma,
            luma_off - (1 << ss_ver) * lstride,
            lstride,
            luma_w,
            edges,
            ss_hor,
            ss_ver,
            ds_flt,
        );
        l_ptrs[1] = 1;
    } else if edges & LR_HAVE_TOP != 0 {
        backup_row_luma(
            &mut l_buffers[0],
            o,
            luma_top,
            luma_top_off,
            0,
            luma_w,
            edges,
            ss_hor,
            ss_ver,
            ds_flt,
        );
        l_ptrs[0] = 0;
        backup_row_luma(
            &mut l_buffers[1],
            o,
            luma_top,
            luma_top_off + (1 - ss_ver) * lstride,
            lstride,
            luma_w,
            edges,
            ss_hor,
            ss_ver,
            ds_flt,
        );
        l_ptrs[1] = 1;
    } else if edges & LR_TILE_TOP != 0 {
        for i in 0..2 {
            backup_row_luma(
                &mut l_buffers[i],
                o,
                luma,
                luma_off,
                0,
                luma_w,
                edges,
                ss_hor,
                ss_ver,
                ds_flt,
            );
            l_ptrs[i] = i;
        }
    } else {
        l_ptrs[0] = 2;
        l_ptrs[1] = 2;
    }

    backup_row_luma(
        &mut l_buffers[3],
        o,
        luma,
        luma_off + (1 << ss_ver) * lstride,
        lstride,
        luma_w,
        edges,
        ss_hor,
        ss_ver,
        ds_flt,
    );
    l_ptrs[3] = 3;
    let mut lbak_idx: usize = 4;
    let mut luma_pos = luma_off;

    for y in 0..h {
        if y + 2 < h {
            backup_row(
                &mut c_buffers[bak_idx],
                o,
                &*p,
                p_off + (y + 2) * stride,
                &left[y + 2],
                6,
                w,
                2,
                edges,
            );
            c_ptrs[4] = bak_idx;
        } else if edges & LR_HAVE_BOTTOM_INTEGRATED != 0 {
            backup_row_lpf(
                &mut c_buffers[bak_idx],
                o,
                &*p,
                p_off + (y + 2) * stride,
                w,
                2,
                edges,
            );
            c_ptrs[4] = bak_idx;
        } else if edges & LR_HAVE_BOTTOM != 0 {
            let offset_y = y + 2 - h;
            backup_row_lpf(
                &mut c_buffers[bak_idx],
                o,
                lpf_bottom,
                lpf_bottom_off + offset_y * stride,
                w,
                2,
                edges,
            );
            c_ptrs[4] = bak_idx;
        } else {
            c_ptrs[4] = c_ptrs[3];
        }
        bak_idx += 1;
        if bak_idx == 5 {
            bak_idx = 0;
        }

        if edges & LR_TILE_BOTTOM != 0 && y + 2 >= h {
            backup_row_luma(
                &mut l_buffers[lbak_idx],
                o,
                luma,
                luma_off + ((h << ss_ver) - 1) * lstride,
                0,
                luma_w,
                edges,
                ss_hor,
                ss_ver,
                ds_flt,
            );
            l_ptrs[4] = lbak_idx;
        } else if c_ptrs[4] == c_ptrs[3] {
            l_ptrs[4] = l_ptrs[3];
        } else if y + 2 == h && edges & LR_HAVE_BOTTOM_INTEGRATED == 0 {
            backup_row_luma(
                &mut l_buffers[lbak_idx],
                o,
                luma_bottom,
                luma_bottom_off,
                lstride,
                luma_w,
                edges,
                ss_hor,
                ss_ver,
                ds_flt,
            );
            l_ptrs[4] = lbak_idx;
        } else if y + 1 == h && edges & LR_HAVE_BOTTOM_INTEGRATED == 0 {
            backup_row_luma(
                &mut l_buffers[lbak_idx],
                o,
                luma_bottom,
                luma_bottom_off + lstride,
                0,
                luma_w,
                edges,
                ss_hor,
                ss_ver,
                ds_flt,
            );
            l_ptrs[4] = lbak_idx;
        } else {
            backup_row_luma(
                &mut l_buffers[lbak_idx],
                o,
                luma,
                luma_pos + (2 << ss_ver) * lstride,
                lstride,
                luma_w,
                edges,
                ss_hor,
                ss_ver,
                ds_flt,
            );
            l_ptrs[4] = lbak_idx;
        }
        lbak_idx += 1;
        if lbak_idx == 5 {
            lbak_idx = 0;
        }

        for bx in 0..(w >> 2) {
            if ll_mask[y >> 2][0] & (1 << bx) != 0 {
                continue;
            }
            for x in bx * 4..bx * 4 + 4 {
                let m = Into::<i32>::into(c_buffers[c_ptrs[2]][o + x]);
                let mut s = m << 7;
                for i in 0..6 {
                    let dy = WIENER_NS_CONFIG_UV[i][0] as i32;
                    let dx = WIENER_NS_CONFIG_UV[i][1] as i32;
                    let a = Into::<i32>::into(
                        c_buffers[c_ptrs[(2 + dy) as usize]][(o as i32 + x as i32 + dx) as usize],
                    );
                    let b = Into::<i32>::into(
                        c_buffers[c_ptrs[(2 - dy) as usize]][(o as i32 + x as i32 - dx) as usize],
                    );
                    s += (a + b - 2 * m) * filter[i] as i32;
                }
                let l = Into::<i32>::into(l_buffers[l_ptrs[2]][o + (x << ss_hor)]);
                for i in 0..12 {
                    let dy = WIENER_NS_CONFIG_UV_FROM_Y[i][0] as i32;
                    let dx = WIENER_NS_CONFIG_UV_FROM_Y[i][1] as i32;
                    let lx = (o as i32 + (x as i32 + dx) * (1i32 << ss_hor)) as usize;
                    let lval = Into::<i32>::into(l_buffers[l_ptrs[(2 + dy) as usize]][lx]);
                    s += (lval - l) * filter[6 + i] as i32;
                }
                p[p_off + y * stride + x] = P::from_i32(iclip((s + 64) >> 7, 0, bdmax));
            }
        }

        for r in 0..4 {
            c_ptrs[r] = c_ptrs[r + 1];
        }
        for r in 0..4 {
            l_ptrs[r] = l_ptrs[r + 1];
        }
        luma_pos += lstride << ss_ver;
    }
}

pub fn gdf_prep<P: Pixel>(
    dst: &mut [i8],
    dst_stride: usize,
    p: &[P],
    p_off: usize,
    stride: usize,
    left: &[[P; 6]],
    lpf: &[P],
    lpf_off: usize,
    lpf_bottom: &[P],
    lpf_bottom_off: usize,
    w: usize,
    h: usize,
    ref_dst_idx: usize,
    qp_idx: usize,
    edges: u8,
    bitdepth: u32,
) {
    // GDF runs in a 10-bit internal domain: 8bpc samples are up-shifted by 2,
    // 12-bit samples down-shifted by 2 (looprestoration_tmpl.c gdf_prep_c).
    let down_shift: u32 = if bitdepth == 12 { 2 } else { 0 };
    let up_shift: u32 = if bitdepth == 8 { 2 } else { 0 };
    let mut row_buffers = [[P::default(); REST_UNIT_STRIDE]; 13];
    let mut ptrs: [usize; 13] = [0; 13];
    let o = ROW_ORIGIN;

    backup_row(&mut row_buffers[6], o, p, p_off, &left[0], 6, w, 6, edges);
    ptrs[6] = 6;

    if edges & LR_HAVE_TOP_INTEGRATED != 0 {
        for n in 0..6 {
            backup_row_lpf(
                &mut row_buffers[n],
                o,
                lpf,
                lpf_off + n * stride,
                w,
                6,
                edges,
            );
            ptrs[n] = n;
        }
    } else if edges & LR_HAVE_TOP != 0 {
        backup_row_lpf(&mut row_buffers[4], o, lpf, lpf_off, w, 6, edges);
        ptrs[4] = 4;
        backup_row_lpf(&mut row_buffers[5], o, lpf, lpf_off + stride, w, 6, edges);
        ptrs[5] = 5;
        ptrs[0] = 4;
        ptrs[1] = 4;
        ptrs[2] = 4;
        ptrs[3] = 4;
    } else {
        for n in 0..6 {
            ptrs[n] = 6;
        }
    }

    let mut bak_idx = 7usize;
    for y in 1..6 {
        backup_row(
            &mut row_buffers[bak_idx],
            o,
            p,
            p_off + y * stride,
            &left[y],
            6,
            w,
            6,
            edges,
        );
        ptrs[bak_idx] = bak_idx;
        bak_idx += 1;
    }

    let alpha_base = ref_dst_idx * 528 + qp_idx * 88;
    let weight_base = ref_dst_idx * 1584 + qp_idx * 264;
    let bias_idx = ref_dst_idx * 6 + qp_idx;

    let (error_lut_base, scale) = if ref_dst_idx == 0 {
        (qp_idx * 4096, 8i32)
    } else {
        ((ref_dst_idx - 1) * 6000 + qp_idx * 1000, 5i32)
    };

    let mut grad = [[[0u16; 4]; GRADIENT_BUF_STRIDE]; 2];
    {
        let refs: [&[P]; 13] = core::array::from_fn(|i| &row_buffers[ptrs[i]] as &[P]);
        compute_gradient_row(&mut grad[0], &refs, 6, o, w, down_shift);
    }
    let mut grad_bit: usize = 1;

    for y in 0..h {
        if y + 6 < h {
            backup_row(
                &mut row_buffers[bak_idx],
                o,
                p,
                p_off + (y + 6) * stride,
                &left[y + 6],
                6,
                w,
                6,
                edges,
            );
            ptrs[12] = bak_idx;
        } else if edges & LR_HAVE_BOTTOM_INTEGRATED != 0 {
            backup_row_lpf(
                &mut row_buffers[bak_idx],
                o,
                p,
                p_off + (y + 6) * stride,
                w,
                6,
                edges,
            );
            ptrs[12] = bak_idx;
        } else if y + 4 < h && edges & LR_HAVE_BOTTOM != 0 {
            let offset_y = y + 6 - h;
            backup_row_lpf(
                &mut row_buffers[bak_idx],
                o,
                lpf_bottom,
                lpf_bottom_off + offset_y * stride,
                w,
                6,
                edges,
            );
            ptrs[12] = bak_idx;
        } else {
            ptrs[12] = ptrs[11];
        }
        bak_idx += 1;
        if bak_idx == 13 {
            bak_idx = 0;
        }

        if y & 1 == 0 {
            let refs: [&[P]; 13] = core::array::from_fn(|i| &row_buffers[ptrs[i]] as &[P]);
            compute_gradient_row(&mut grad[grad_bit], &refs, 8, o, w, down_shift);
            grad_bit ^= 1;
        }

        let mut x1 = 0usize;
        while x1 < w {
            let mut grad_sums = [0i32; 4];
            let hx = x1 >> 1;
            for d in 0..4 {
                grad_sums[d] = grad[0][hx][d] as i32
                    + grad[0][hx + 1][d] as i32
                    + grad[1][hx][d] as i32
                    + grad[1][hx + 1][d] as i32;
            }
            let cls = ((grad_sums[0] <= grad_sums[1]) as usize)
                | (((grad_sums[2] <= grad_sums[3]) as usize) << 1);

            let mut shared_vals = [0i32; 3];
            for idx in 0..3 {
                shared_vals[idx] = GDF_BIAS[bias_idx][idx] as i32;
            }
            for d in 0..4 {
                let k = d + 18;
                let alpha = GDF_ALPHA[alpha_base + k * 4 + cls] as i32;
                let v = imin(grad_sums[d] >> (4 - up_shift), alpha);
                for idx in 0..3 {
                    shared_vals[idx] += v * GDF_WEIGHT[weight_base + idx * 88 + k * 4 + cls] as i32;
                }
            }

            for x2 in 0..2 {
                let x = x1 + x2;
                let mut idx_vals = shared_vals;
                let m = Into::<i32>::into(row_buffers[ptrs[6]][o + x]) >> down_shift;
                for k in 0..18 {
                    let alpha = GDF_ALPHA[alpha_base + k * 4 + cls] as i32;
                    let dy = GDF_COORDS[k][0] as i32;
                    let dx = GDF_COORDS[k][1] as i32;
                    let a = Into::<i32>::into(
                        row_buffers[ptrs[(6 - dy) as usize]][(o as i32 + x as i32 - dx) as usize],
                    ) >> down_shift;
                    let b = Into::<i32>::into(
                        row_buffers[ptrs[(6 + dy) as usize]][(o as i32 + x as i32 + dx) as usize],
                    ) >> down_shift;
                    let above = iclip((a - m) << up_shift, -alpha, alpha);
                    let below = iclip((b - m) << up_shift, -alpha, alpha);
                    let v = iclip(above + below, -512, 511);
                    for idx in 0..3 {
                        idx_vals[idx] +=
                            v * GDF_WEIGHT[weight_base + idx * 88 + k * 4 + cls] as i32;
                    }
                }

                let mut full_idx = 0usize;
                for idx in 0..3 {
                    let sv = idx_vals[idx] * scale;
                    let v = apply_sign((sv.abs() + (1 << 14)) >> 15, sv);
                    let sub_idx = (iclip(v, -scale, scale - 1) + scale) as usize;
                    full_idx = full_idx * (scale as usize * 2) + sub_idx;
                }
                if ref_dst_idx == 0 {
                    dst[y * dst_stride + x] = GDF_INTRA_ERROR[error_lut_base + full_idx];
                } else {
                    dst[y * dst_stride + x] = GDF_INTER_ERROR[error_lut_base + full_idx];
                }
            }
            x1 += 2;
        }

        for r in 0..12 {
            ptrs[r] = ptrs[r + 1];
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LrEdgeFlags(pub u8);

impl LrEdgeFlags {
    pub const HAVE_TOP: Self = Self(1 << 0);
    pub const HAVE_BOTTOM: Self = Self(1 << 1);
    pub const HAVE_LEFT: Self = Self(1 << 2);
    pub const HAVE_RIGHT: Self = Self(1 << 3);
    pub const HAVE_TOP_INTEGRATED: Self = Self(1 << 4);
    pub const HAVE_BOTTOM_INTEGRATED: Self = Self(1 << 5);

    pub fn has(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    pub fn with(self, flag: Self) -> Self {
        Self(self.0 | flag.0)
    }

    pub fn without(self, flag: Self) -> Self {
        Self(self.0 & !flag.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RestorationType {
    None = 0,
    PcWiener = 1,
    NsWiener = 2,
    Switchable = 3,
}

#[derive(Debug, Clone)]
pub struct RestorationUnit {
    pub restoration_type: RestorationType,
    pub ns_filter: [[i8; 32]; 16],
}

impl Default for RestorationUnit {
    fn default() -> Self {
        Self {
            restoration_type: RestorationType::None,
            ns_filter: [[0; 32]; 16],
        }
    }
}

pub const LR_RESTORE_Y: i32 = 1 << 0;
pub const LR_RESTORE_U: i32 = 1 << 1;
pub const LR_RESTORE_V: i32 = 1 << 2;

pub const INLOOPFILTER_DEBLOCK: u32 = 1 << 0;
pub const INLOOPFILTER_CDEF: u32 = 1 << 1;
pub const INLOOPFILTER_CCSO: u32 = 1 << 2;
pub const INLOOPFILTER_WIENER: u32 = 1 << 3;
pub const INLOOPFILTER_GDF: u32 = 1 << 4;
pub const INLOOPFILTER_ALL: u32 = INLOOPFILTER_DEBLOCK
    | INLOOPFILTER_CDEF
    | INLOOPFILTER_CCSO
    | INLOOPFILTER_WIENER
    | INLOOPFILTER_GDF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FirstSbInTileRow {
    None = 0,
    Top = 1,
    Bottom = 2,
}

#[repr(C)]
pub struct WienerParamsSingle {
    pub filter: *const i8,
    pub luma: *const u8,
    pub luma_top: *const u8,
    pub luma_bottom: *const u8,
    pub stride: isize,
    pub ss_ver: i32,
    pub ss_hor: i32,
    pub ds_flt: i32,
}

#[repr(C)]
pub struct WienerParamsMulti {
    pub filters: *const u8,
    pub subclass_lut: *const u8,
    pub noskip_mask: *const u16,
    pub base_q: i32,
}

#[repr(C)]
pub union WienerParamsC {
    pub single: std::mem::ManuallyDrop<WienerParamsSingle>,
    pub multi: std::mem::ManuallyDrop<WienerParamsMulti>,
}

type WienerFilterFn = unsafe extern "C" fn(
    dst: *mut u8,
    dst_stride: isize,
    left: *const [u8; 6],
    top: *const u8,
    bottom: *const u8,
    w: i32,
    h: i32,
    params: *const WienerParamsC,
    edges: u8,
    ll_mask: *const [u16; 4],
);

type GdfPrepFn = unsafe extern "C" fn(
    dst: *mut i8,
    dst_stride: isize,
    p: *const u8,
    stride: isize,
    left: *const [u8; 6],
    top: *const u8,
    bottom: *const u8,
    w: i32,
    h: i32,
    ref_dst_idx: i32,
    qp_idx: i32,
    edges: u8,
);

type GdfAddFn = unsafe extern "C" fn(
    p: *mut u8,
    dst_stride: isize,
    err: *const i8,
    err_stride: isize,
    w: i32,
    h: i32,
    scale: i32,
    ll_mask: *const [u16; 4],
);

use crate::headers::{FhRestorationPlane, PixelLayout};
use crate::lf_mask::{Av2Filter, Av2Restoration};

pub struct LrContext<'a, P: Pixel> {
    pub restoration_p: &'a [FhRestorationPlane; 3],
    pub gdf_qp_idx: i32,
    pub gdf_scale: i32,
    pub sb128: bool,
    pub cfl_ds_filter_index: i32,
    pub layout: PixelLayout,
    pub bw: i32,
    pub bh: i32,
    pub sb256w: i32,
    pub sbh: i32,
    pub mask: &'a [Av2Filter],
    pub lr_mask: &'a [Av2Restoration],
    pub lr_db_line: &'a [Vec<P>; 3],
    pub lr_cdef_line: &'a [Vec<P>; 3],
    pub tiles: crate::lf_mask::FilterTiles<'a>,
    pub base_q: i32,
    pub gdf_ref_dst_idx: i32,
    pub ns_subclass_lut: &'a [u8],
    pub pc_subclass_lut: &'a [u8],
    pub pc_filters: &'a [[i16; 13]],
    pub inloop_filters: u32,
    pub cur_stride: [isize; 2],
    pub unit_size: [u8; 2],
    pub restore_planes: i32,
    /// Coded bit depth (8/10/12) for pixel clips and GDF domain shifts.
    pub bitdepth: u32,
}

fn backup_nxu<P: Pixel>(
    dst: &mut [[P; 6]],
    src: &[P],
    src_off: usize,
    src_stride: isize,
    mut u: i32,
    n: usize,
) {
    let abs_stride = src_stride.unsigned_abs();
    let mut di = 0usize;
    let mut si = src_off;
    while u > 0 {
        if di < dst.len() && si >= n && si + n <= src.len() {
            dst[di][6 - n..6].copy_from_slice(&src[si - n..si]);
        }
        di += 1;
        si += abs_stride;
        u -= 1;
    }
}

/// Shared by the entropy reader and §7.20.1. Every slot describes a
/// 256x256 luma area with one mask entry per 64x64 origin.
pub(super) fn unit_address(x: i32, y: i32, sb256w: i32) -> (usize, usize) {
    let slot = (y >> 8) * sb256w + (x >> 8);
    let index = ((y >> 6) & 3) * 4 + ((x >> 6) & 3);
    (slot as usize, index as usize)
}

fn lr_stripe<P: Pixel>(
    ctx: &LrContext<P>,
    p: &mut [P],
    p_off: usize,
    left: &[[P; 6]],
    x: i32,
    y: i32,
    plane: i32,
    w: i32,
    stripe_h: i32,
    db_row: usize,
    lr: &crate::lf_mask::Av2RestorationUnit,
    mut edges: u8,
    first_sby_in_tile_row: FirstSbInTileRow,
    luma: &[P],
) {
    let chroma = (plane != 0) as i32;
    let ss_ver = chroma & (ctx.layout == PixelLayout::I420) as i32;
    let ss_hor = chroma & (ctx.layout != PixelLayout::I444) as i32;
    let stride = ctx.cur_stride[chroma as usize];
    let stride_u = stride.unsigned_abs();
    let lstride_u = ctx.cur_stride[0].unsigned_abs();
    let luma_x = x << ss_hor;
    let sb64x_idx = ((luma_x >> 6) & 3) as usize;

    let ref_dst_idx = ctx.gdf_ref_dst_idx;
    let qp_idx = ctx.gdf_qp_idx;
    let gdf_scale = ctx.gdf_scale;

    let wiener_type: u8 = if ctx.inloop_filters & INLOOPFILTER_WIENER != 0 {
        lr.restoration_type
    } else {
        0 // RestorationType::None
    };

    // Rust-native LR kernel selection (replaces the dav2d fn-pointer dispatch:
    // the asm/dsp_lr pointers are all None, so we call the slice kernels directly,
    // mirroring lr_apply_tmpl.c:79-101).
    #[derive(PartialEq)]
    enum WKind {
        None,
        NsSingle,
        NsMulti,
        PcWiener,
    }
    let mut multi_wiener = false;
    let mut noskip_mask = [0u16; 16];

    let pd = &ctx.restoration_p[plane as usize].ns;

    let wkind = if wiener_type == RestorationType::NsWiener as u8 {
        if pd.frame_filters_on != 0 {
            if pd.num_classes == 1 {
                WKind::NsSingle
            } else {
                multi_wiener = true;
                WKind::NsMulti
            }
        } else {
            WKind::NsSingle
        }
    } else if wiener_type == RestorationType::PcWiener as u8 {
        multi_wiener = true;
        WKind::PcWiener
    } else {
        WKind::None
    };

    let mut ll_mask_buf = [[0u16; 4]; 16];
    // A stripe can straddle a 256-row mask boundary. The first eight
    // rows there still use the masks from the preceding superblock.
    for row in 0..(stripe_h >> 2) as usize {
        let luma_y = (y + 4 * row as i32) << ss_ver;
        let (slot, _) = unit_address(luma_x, luma_y, ctx.sb256w);
        let mask = &ctx.mask[slot];
        let by = ((luma_y & 255) >> 2) as usize;
        if multi_wiener {
            let mut bits = mask.lr_noskip_mask[by][sb64x_idx];
            if edges & LR_HAVE_RIGHT == 0 && w < 64 {
                let edge = (w >> 2) - 1;
                bits |= ((bits >> edge) & 1) << (edge + 1);
            }
            noskip_mask[row] = bits;
        }
        let lossless = if plane == 0 {
            &mask.lossless_mask_y[by]
        } else {
            &mask.lossless_mask_uv[by >> ss_ver]
        };
        ll_mask_buf[row][0] = if ss_hor == 0 {
            lossless[sb64x_idx]
        } else {
            let lo = lossless[sb64x_idx];
            let hi = lossless.get(sb64x_idx + 1).copied().unwrap_or_default();
            (lo & 0xff) | ((hi & 0xff) << 8)
        };
    }
    let mut gdf_err = [0i8; 64 * 64];
    // Four deblocked rows are saved around each stripe boundary.
    let lpf_off = x as usize + db_row * stride_u;
    let llpf_off = luma_x as usize + db_row * lstride_u;
    let end = (y + stripe_h) << ss_ver;
    if end < ctx.bh * 4 {
        edges |= if ctx.tiles.isolated && ctx.tiles.horizontal(end >> 2) {
            LR_TILE_BOTTOM
        } else {
            LR_HAVE_BOTTOM
        };
    }
    // §7.20.1. The final eight rows keep the GDF flag of their tile.
    let stripe_y = if first_sby_in_tile_row == FirstSbInTileRow::Top {
        y
    } else {
        (y + 8).min(ctx.bh * 4 - 1)
    };
    let gdf_enabled = plane == 0 && ctx.inloop_filters & INLOOPFILTER_GDF != 0 && {
        let (slot, index) = unit_address(x, stripe_y, ctx.sb256w);
        ctx.mask[slot].gdf[index] != 0
    };

    let plane_u = plane as usize;
    let stripe_u = stripe_h as usize;
    let w_u = w as usize;

    // `top` source: the cross-tile-row CDEF line when both HAVE_TOP and
    // HAVE_TOP_INTEGRATED are set; otherwise the deblocked-line store.
    let cdef_top: Option<usize> = if (edges & (LR_HAVE_TOP | LR_HAVE_TOP_INTEGRATED))
        == (LR_HAVE_TOP | LR_HAVE_TOP_INTEGRATED)
    {
        let cdef_off = x as usize;
        let off = cdef_off + (2 * (1 - chroma) as usize) * stride_u;
        if off < ctx.lr_cdef_line[plane_u].len() {
            Some(off)
        } else {
            None
        }
    } else {
        None
    };

    // GDF prep: compute the per-pixel error into gdf_err. Unlike the
    // Wiener kernels, which skip the first 2 of the 6 saved rows
    // themselves (looprestoration_tmpl.c `lpf += 2 * stride`), gdf_prep
    // reads all 6 from the start of the slot.
    if gdf_enabled {
        let (top_slice, top_off): (&[P], usize) = match cdef_top {
            Some(off) => (&ctx.lr_cdef_line[plane_u], off - 2 * stride_u),
            None => (&ctx.lr_db_line[plane_u], lpf_off),
        };
        gdf_prep(
            &mut gdf_err,
            64,
            &*p,
            p_off,
            stride_u,
            left,
            top_slice,
            top_off,
            &ctx.lr_db_line[plane_u],
            lpf_off + 6 * stride_u,
            w_u,
            stripe_u,
            ref_dst_idx as usize,
            qp_idx as usize,
            edges,
            ctx.bitdepth,
        );
    }

    if wkind != WKind::None {
        let (top_slice, top_off): (&[P], usize) = match cdef_top {
            Some(off) => (&ctx.lr_cdef_line[plane_u], off),
            None => (&ctx.lr_db_line[plane_u], lpf_off),
        };
        let db_line = &ctx.lr_db_line[plane_u];
        let bottom_off = lpf_off + 6 * stride_u;
        match wkind {
            WKind::NsSingle if chroma == 0 => {
                let mut filter = [0i8; 16];
                let src = if pd.frame_filters_on != 0 {
                    &pd.filter[0][..16]
                } else {
                    &lr.ns_filter[0][..16]
                };
                filter.copy_from_slice(src);
                ns_wiener_single_y(
                    p,
                    p_off,
                    stride_u,
                    left,
                    top_slice,
                    top_off,
                    db_line,
                    bottom_off,
                    w_u,
                    stripe_u,
                    &filter,
                    edges,
                    &ll_mask_buf,
                    ctx.bitdepth,
                );
            }
            WKind::NsSingle => {
                // chroma single wiener (uses luma for cross-component refine).
                let mut filter = [0i8; 18];
                let src = if pd.frame_filters_on != 0 {
                    &pd.filter[0][..18]
                } else {
                    &lr.ns_filter[0][..18]
                };
                filter.copy_from_slice(src);
                let luma_off = (x << ss_hor) as usize + (y << ss_ver) as usize * lstride_u;
                let luma_db = &ctx.lr_db_line[0];
                ns_wiener_single_uv(
                    p,
                    p_off,
                    stride_u,
                    left,
                    top_slice,
                    top_off,
                    db_line,
                    bottom_off,
                    w_u,
                    stripe_u,
                    &filter,
                    luma,
                    luma_off,
                    lstride_u,
                    luma_db,
                    llpf_off,
                    luma_db,
                    llpf_off + 6 * lstride_u,
                    ss_hor as usize,
                    ss_ver as usize,
                    ctx.cfl_ds_filter_index,
                    edges,
                    &ll_mask_buf,
                    ctx.bitdepth,
                );
            }
            WKind::NsMulti => {
                // Multi-class coefficients are signalled at frame level.
                ns_wiener_multi(
                    p,
                    p_off,
                    stride_u,
                    left,
                    top_slice,
                    top_off,
                    db_line,
                    bottom_off,
                    w_u,
                    stripe_u,
                    &pd.filter,
                    ctx.ns_subclass_lut,
                    &noskip_mask,
                    ctx.base_q,
                    edges,
                    &ll_mask_buf,
                    ctx.bitdepth,
                );
            }
            WKind::PcWiener => {
                pc_wiener(
                    p,
                    p_off,
                    stride_u,
                    left,
                    top_slice,
                    top_off,
                    db_line,
                    bottom_off,
                    w_u,
                    stripe_u,
                    ctx.pc_filters,
                    ctx.pc_subclass_lut,
                    &noskip_mask,
                    ctx.base_q,
                    edges,
                    &ll_mask_buf,
                    ctx.bitdepth,
                );
            }
            WKind::None => {}
        }
    }

    if gdf_enabled {
        gdf_add(
            &mut p[p_off..],
            stride_u,
            &gdf_err,
            64,
            w_u,
            stripe_u,
            gdf_scale,
            &ll_mask_buf,
            ctx.bitdepth,
        );
    }
}

/// §7.20.1. A trailing fragment shorter than half a unit belongs to the
/// preceding unit, except when it is the entire last tile.
fn unit_start(pos: i32, size: i32, length: i32, tile_start: impl FnOnce(i32) -> bool) -> i32 {
    let first = pos & !(size - 1);
    if first > 0 && first + size / 2 > length && !tile_start(first) {
        first - size
    } else {
        first
    }
}

fn lr_sbrow_plane<P: Pixel>(
    ctx: &LrContext<P>,
    p: &mut [P],
    luma: &[P],
    y: i32,
    stripe_h: i32,
    plane: i32,
    first: FirstSbInTileRow,
    db_row: usize,
) {
    let chroma = (plane != 0) as i32;
    let ss_ver = chroma & (ctx.layout == PixelLayout::I420) as i32;
    let ss_hor = chroma & (ctx.layout != PixelLayout::I444) as i32;
    let stride = ctx.cur_stride[chroma as usize].unsigned_abs();
    let w = ctx.bw * 4 >> ss_hor;
    let h = ctx.bh * 4 >> ss_ver;
    let unit_size =
        if ctx.restoration_p[plane as usize].restoration_type == RestorationType::None as u8 {
            512 // §7.20.1 RESTORATION_TILESIZE_MAX for a GDF-only plane
        } else {
            1 << ctx.unit_size[chroma as usize]
        };

    // Interior tile edges align to all restoration units (§6.17.7.7).
    // Keep each walk inside one unit and one tile even for subsampled UV.
    let col_edge = |x| ctx.tiles.vertical((x << ss_hor) >> 2);
    let row_y = y + if first == FirstSbInTileRow::None {
        8 >> ss_ver
    } else {
        0
    };
    let unit_y = unit_start(row_y.min(h - 1), unit_size, h, |v| {
        ctx.tiles.horizontal((v << ss_ver) >> 2)
    }) << ss_ver;
    let step = unit_size.clamp(32, 64);
    let mut border = [[[P::default(); 6]; 64]; 2];
    let mut bit = 0;
    let mut x = 0;
    while x < w {
        let width = (w - x).min(step);
        let end = x + width;
        let off = y as usize * stride + x as usize;
        let mut edges = 0;
        if x > 0 && !(ctx.tiles.isolated && col_edge(x)) {
            edges |= LR_HAVE_LEFT;
        }
        if end < w && !(ctx.tiles.isolated && col_edge(end)) {
            edges |= LR_HAVE_RIGHT;
            // Save columns before updating this unit. The next unit consumes
            // the unmodified values even when both sides are restored.
            backup_nxu(
                &mut border[bit],
                p,
                off + width as usize,
                stride as isize,
                stripe_h,
                if chroma == 0 { 6 } else { 2 },
            );
        }
        if y > 0 {
            edges |= match (first, ctx.tiles.isolated) {
                (FirstSbInTileRow::Bottom, true) => LR_TILE_TOP,
                (FirstSbInTileRow::Bottom, false) => LR_HAVE_TOP | LR_HAVE_TOP_INTEGRATED,
                _ => LR_HAVE_TOP,
            };
        }
        if !ctx.tiles.isolated && first == FirstSbInTileRow::Top {
            edges |= LR_HAVE_BOTTOM_INTEGRATED;
        }
        let unit_x = unit_start(x, unit_size, w, col_edge) << ss_hor;
        let (slot, index) = unit_address(unit_x, unit_y, ctx.sb256w);
        let unit = &ctx.lr_mask[slot].lr[plane as usize][index];
        lr_stripe(
            ctx,
            p,
            off,
            &border[1 - bit],
            x,
            y,
            plane,
            width,
            stripe_h,
            db_row,
            unit,
            edges,
            first,
            luma,
        );
        bit ^= 1;
        x = end;
    }
}

pub fn lr_sbrow_apply<P: Pixel>(ctx: &LrContext<P>, dst: &mut [&mut [P]; 3], sby: i32) {
    let start = sby << (6 + ctx.sb128 as i32);
    let split = ctx.tiles.horizontal(start >> 2);
    let end = if sby + 1 == ctx.sbh {
        ctx.bh * 4
    } else {
        start + (64 << ctx.sb128 as i32) - 8
    };
    let render = |plane: i32, pixels: &mut [P], luma: &[P]| {
        if pixels.is_empty() || ctx.restore_planes & (1 << plane) == 0 {
            return;
        }
        let ss = (plane != 0 && ctx.layout == PixelLayout::I420) as i32;
        let mut y = (start - 8).max(0) >> ss;
        // At every tile row the 64-row stripe schedule restarts. Finish
        // the previous tile's final eight rows before switching context.
        if split {
            lr_sbrow_plane(
                ctx,
                pixels,
                luma,
                y,
                8 >> ss,
                plane,
                FirstSbInTileRow::Top,
                0,
            );
            y = start >> ss;
        }
        let mut first = if split || sby == 0 {
            FirstSbInTileRow::Bottom
        } else {
            FirstSbInTileRow::None
        };
        let mut db_row = 0;
        while y < end >> ss {
            let stripe_h = if first == FirstSbInTileRow::Bottom {
                56
            } else {
                64
            };
            let h = (stripe_h >> ss).min((end >> ss) - y);
            lr_sbrow_plane(ctx, pixels, luma, y, h, plane, first, db_row);
            first = FirstSbInTileRow::None;
            y += h;
            db_row += 4;
        }
    };

    // Chroma reads pre-restoration luma for its cross-component terms.
    // Finish both chroma planes before modifying any luma in this row.
    let [y, u, v] = dst;
    render(1, u, y);
    render(2, v, y);
    render(0, y, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pc_wiener_normalizer() {
        assert_eq!(PC_WIENER_NORMALIZER[3], 7);
    }

    #[test]
    fn test_get_qval_given_tskip_8bpc() {
        let v = get_qval_given_tskip(16, 100, 0, 0);
        assert_ne!(v, 0);
    }

    #[test]
    fn test_get_qval_given_tskip_all_modes() {
        for i in 0..4 {
            let v = get_qval_given_tskip(32, 200, i, 0);
            let _ = v;
        }
    }

    #[test]
    fn test_get_qval_given_tskip_10bpc() {
        let v0 = get_qval_given_tskip(64, 300, 1, 0);
        let v2 = get_qval_given_tskip(64, 300, 1, 2);
        assert_ne!(v0, v2);
    }

    #[test]
    fn test_get_qval_given_tskip_zero() {
        let v = get_qval_given_tskip(0, 0, 0, 0);
        assert_eq!(v, 255 * MODE_OFFSETS[0] as i32);
    }

    #[test]
    fn test_lr_edge_flags() {
        assert_eq!(LR_HAVE_LEFT, 1);
        assert_eq!(LR_HAVE_RIGHT, 2);
        assert_eq!(LR_HAVE_TOP, 4);
        assert_eq!(LR_HAVE_BOTTOM, 8);
    }

    #[test]
    fn test_backup_row_no_edges() {
        let src = vec![10u8; 32];
        let left = vec![0u8; 32];
        let mut dst = vec![0u8; 32];
        let o = 6;
        backup_row(&mut dst, o, &src, 0, &left, 0, 16, 6, 0);
        assert!(dst[0..o].iter().all(|&v| v == 10));
        assert_eq!(&dst[o..o + 16], &src[0..16]);
        assert!(dst[o + 16..o + 16 + 6].iter().all(|&v| v == src[15]));
    }

    #[test]
    fn test_backup_row_both_edges() {
        let mut src = vec![50u8; 32];
        src[0] = 10;
        src[15] = 90;
        let left = vec![20u8; 16];
        let mut dst = vec![0u8; 32];
        let o = 6;
        backup_row(
            &mut dst,
            o,
            &src,
            0,
            &left,
            6,
            16,
            6,
            LR_HAVE_LEFT | LR_HAVE_RIGHT,
        );
        assert_eq!(&dst[o..o + 16], &src[0..16]);
    }

    #[test]
    fn test_backup_row_lpf_no_edges() {
        let src = vec![42u8; 32];
        let mut dst = vec![0u8; 32];
        let o = 6;
        backup_row_lpf(&mut dst, o, &src, 0, 16, 6, 0);
        assert!(dst[0..o].iter().all(|&v| v == 42));
        assert_eq!(&dst[o..o + 16], &src[0..16]);
        assert!(dst[o + 16..o + 16 + 6].iter().all(|&v| v == src[15]));
    }

    #[test]
    fn test_compute_gradient_row_flat() {
        let row = vec![128u8; 32];
        let rows: Vec<&[u8]> = vec![&row; 5];
        let mut dst = [[0u16; 4]; 16];
        compute_gradient_row(&mut dst, &rows, 2, 2, 4, 0);
        for d in &dst[..3] {
            for &v in d {
                assert_eq!(v, 0);
            }
        }
    }

    #[test]
    fn test_compute_gradient_row_edge() {
        let flat = vec![100u8; 32];
        let bright = vec![200u8; 32];
        let rows: Vec<&[u8]> = vec![&flat, &bright, &flat, &bright, &flat];
        let mut dst = [[0u16; 4]; 16];
        compute_gradient_row(&mut dst, &rows, 2, 2, 4, 0);
        assert!(dst[0][0] > 0);
    }

    #[test]
    fn test_gdf_add_basic() {
        let mut p = vec![128u8; 64];
        let err = vec![10i8; 64];
        let ll_mask = vec![[0u16; 4]; 2];
        gdf_add(&mut p, 8, &err, 8, 8, 8, 16, &ll_mask, 8);
        assert!(p[0] > 128);
    }

    #[test]
    fn test_gdf_add_skip_mask() {
        let mut p = vec![128u8; 64];
        let err = vec![10i8; 64];
        let ll_mask = vec![[0xFFFFu16; 4]; 2];
        gdf_add(&mut p, 8, &err, 8, 8, 8, 16, &ll_mask, 8);
        assert!(p.iter().all(|&v| v == 128));
    }

    #[test]
    fn test_gdf_add_negative_err() {
        let mut p = vec![128u8; 64];
        let err = vec![-10i8; 64];
        let ll_mask = vec![[0u16; 4]; 2];
        gdf_add(&mut p, 8, &err, 8, 8, 8, 16, &ll_mask, 8);
        assert!(p[0] < 128);
    }

    #[test]
    fn test_get_class_lut_idx_flat() {
        let row = vec![128u8; 64];
        let rows: Vec<&[u8]> = vec![&row; 16];
        let noskip = vec![0xFFFFu16; 16];
        let idx = get_class_lut_idx(&rows, 6, 0, &noskip, 32, 1, 1, 8, 0);
        let _ = idx;
    }

    #[test]
    fn test_backup_row_luma_no_ss_ver() {
        let src = vec![42u8; 64];
        let mut dst = vec![0u8; 32];
        let o = 6;
        backup_row_luma(&mut dst, o, &src, 0, 16, 16, 0, 0, 0, 0);
        assert_eq!(&dst[o..o + 16], &src[0..16]);
        assert!(dst[o - 4..o].iter().all(|&v| v == 42));
    }

    #[test]
    fn test_backup_row_luma_box_filter() {
        let stride = 32;
        let mut src = vec![0u8; stride * 2 + 16];
        for x in 0..16 {
            src[4 + x] = 100;
            src[4 + stride + x] = 200;
        }
        let mut dst = vec![0u8; 32];
        let o = 4;
        backup_row_luma(&mut dst, o, &src, 4, stride, 8, 0, 1, 1, 0);
        assert_eq!(dst[o], ((100 + 200 + 100 + 200) >> 2) as u8);
    }

    #[test]
    fn test_backup_row_luma_vert_avg() {
        let stride = 32;
        let mut src = vec![0u8; stride * 2 + 16];
        for x in 0..16 {
            src[4 + x] = 100;
            src[4 + stride + x] = 200;
        }
        let mut dst = vec![0u8; 32];
        let o = 4;
        backup_row_luma(&mut dst, o, &src, 4, stride, 8, 0, 0, 1, 1);
        for x in 0..8 {
            assert_eq!(dst[o + x], 150);
        }
    }

    #[test]
    fn test_backup_row_luma_copy() {
        let stride = 32;
        let mut src = vec![0u8; stride * 2 + 16];
        for x in 0..16 {
            src[4 + x] = 100;
            src[4 + stride + x] = 200;
        }
        let mut dst = vec![0u8; 32];
        let o = 4;
        backup_row_luma(&mut dst, o, &src, 4, stride, 8, 0, 0, 1, 2);
        for x in 0..8 {
            assert_eq!(dst[o + x], 100);
        }
    }

    #[test]
    fn test_backup_row_luma_edges() {
        let stride = 32;
        let src = vec![80u8; stride * 2 + 16];
        let mut dst = vec![0u8; 32];
        let o = 6;
        backup_row_luma(
            &mut dst,
            o,
            &src,
            6,
            stride,
            8,
            LR_HAVE_LEFT | LR_HAVE_RIGHT,
            0,
            1,
            2,
        );
        assert_eq!(&dst[o..o + 8], &[80u8; 8]);
        assert_eq!(&dst[o - 4..o], &[80u8; 4]);
        assert_eq!(&dst[o + 8..o + 12], &[80u8; 4]);
    }

    #[test]
    fn test_ns_wiener_single_y_identity() {
        let stride = 16;
        let h = 8;
        let w = 8;
        let p_off = stride + 4;
        let mut p = vec![128u8; stride * (h + 8)];
        for y in 0..h + 4 {
            for x in 0..w + 8 {
                p[p_off - 4 + y * stride + x] = 128;
            }
        }
        let left = vec![[128u8; 6]; h + 4];
        let lpf = vec![128u8; stride * 4 + 8];
        let lpf_bottom = vec![128u8; stride * 2 + 8];
        let filter = [0i8; 16];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let ll_mask = vec![[0u16; 4]; (h >> 2) + 1];
        ns_wiener_single_y(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            4,
            &lpf_bottom,
            4,
            w,
            h,
            &filter,
            edges,
            &ll_mask,
            8,
        );
        for y in 0..h {
            for x in 0..w {
                assert_eq!(
                    p[p_off + y * stride + x],
                    128,
                    "pixel ({x},{y}) changed from 128"
                );
            }
        }
    }

    #[test]
    fn test_ns_wiener_single_y_skip_mask() {
        let stride = 16;
        let h = 8;
        let w = 8;
        let p_off = stride + 4;
        let mut p = vec![100u8; stride * (h + 8)];
        p[p_off + 3 * stride + 3] = 80;
        let orig = p.clone();
        let left = vec![[100u8; 6]; h + 4];
        let lpf = vec![100u8; stride * 4 + 8];
        let lpf_bottom = vec![100u8; stride * 2 + 8];
        let filter = [4i8; 16];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let ll_mask = vec![[0xFFFFu16; 4]; (h >> 2) + 1];
        ns_wiener_single_y(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            4,
            &lpf_bottom,
            4,
            w,
            h,
            &filter,
            edges,
            &ll_mask,
            8,
        );
        for y in 0..h {
            for x in 0..w {
                assert_eq!(
                    p[p_off + y * stride + x],
                    orig[p_off + y * stride + x],
                    "pixel ({x},{y}) changed despite full skip mask"
                );
            }
        }
    }

    #[test]
    fn test_ns_wiener_single_y_filters_noise() {
        let stride = 16;
        let h = 8;
        let w = 8;
        let p_off = stride + 4;
        let mut p = vec![128u8; stride * (h + 8)];
        p[p_off + 4 * stride + 4] = 110;
        let left = vec![[128u8; 6]; h + 4];
        let lpf = vec![128u8; stride * 4 + 8];
        let lpf_bottom = vec![128u8; stride * 2 + 8];
        let filter = [8i8, 6, 4, 3, 2, 2, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let ll_mask = vec![[0u16; 4]; (h >> 2) + 1];
        ns_wiener_single_y(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            4,
            &lpf_bottom,
            4,
            w,
            h,
            &filter,
            edges,
            &ll_mask,
            8,
        );
        let filtered = p[p_off + 4 * stride + 4];
        assert!(
            filtered > 110 && filtered < 128,
            "noisy pixel should move toward neighbors: got {filtered}"
        );
    }

    #[test]
    fn test_wiener_ns_config_y_table() {
        assert_eq!(WIENER_NS_CONFIG_Y.len(), 16);
        assert_eq!(WIENER_NS_CONFIG_Y[0], [1, 0]);
        assert_eq!(WIENER_NS_CONFIG_Y[15], [3, -3]);
    }

    #[test]
    fn test_wiener_ns_config_uv() {
        assert_eq!(WIENER_NS_CONFIG_UV.len(), 6);
        assert_eq!(WIENER_NS_CONFIG_UV_FROM_Y.len(), 12);
    }

    #[test]
    fn test_pc_wiener_config() {
        assert_eq!(PC_WIENER_CONFIG.len(), 12);
        assert_eq!(PC_WIENER_CONFIG[0], [1, 0]);
        assert_eq!(PC_WIENER_CONFIG[11], [0, 3]);
    }

    /// Everything `wiener_multi` needs, in the order its parameters take it:
    /// the picture and its offset, the left-edge columns, the loop-filtered
    /// row above and its offset, the destination and its offset, the filter
    /// coefficients and the class map.
    type WienerMultiTestData = (
        Vec<u8>,
        usize,
        Vec<[u8; 6]>,
        Vec<u8>,
        usize,
        Vec<u8>,
        usize,
        Vec<[u16; 4]>,
        Vec<u16>,
    );

    fn make_wiener_multi_test_data(_w: usize, h: usize, stride: usize) -> WienerMultiTestData {
        let p_off = stride + 4;
        let p = vec![128u8; stride * (h + 8)];
        let left = vec![[128u8; 6]; h + 8];
        let lpf = vec![128u8; stride * 6 + 8];
        let lpf_off = 4usize;
        let lpf_bottom = vec![128u8; stride * 4 + 8];
        let lpf_bottom_off = 4usize;
        let ll_mask = vec![[0u16; 4]; (h >> 2) + 1];
        let noskip_mask = vec![0xFFFFu16; (h >> 2) + 1];
        (
            p,
            p_off,
            left,
            lpf,
            lpf_off,
            lpf_bottom,
            lpf_bottom_off,
            ll_mask,
            noskip_mask,
        )
    }

    #[test]
    fn test_wiener_multi_user_identity() {
        let w = 8;
        let h = 8;
        let stride = 16;
        let (mut p, p_off, left, lpf, lpf_off, lpf_bottom, lpf_bottom_off, ll_mask, noskip_mask) =
            make_wiener_multi_test_data(w, h, stride);
        let subclass_lut = vec![0u8; 256];
        let filters_user = [[0i8; 18]; 1];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;

        ns_wiener_multi(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            lpf_off,
            &lpf_bottom,
            lpf_bottom_off,
            w,
            h,
            &filters_user,
            &subclass_lut,
            &noskip_mask,
            32,
            edges,
            &ll_mask,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                assert_eq!(p[p_off + y * stride + x], 128, "mismatch at ({}, {})", x, y);
            }
        }
    }

    #[test]
    fn test_wiener_multi_pretrained_identity() {
        let w = 8;
        let h = 8;
        let stride = 16;
        let (mut p, p_off, left, lpf, lpf_off, lpf_bottom, lpf_bottom_off, ll_mask, noskip_mask) =
            make_wiener_multi_test_data(w, h, stride);
        let subclass_lut = vec![0u8; 256];
        let mut filters_pt = [[0i16; 13]; 1];
        filters_pt[0][12] = 128;
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;

        pc_wiener(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            lpf_off,
            &lpf_bottom,
            lpf_bottom_off,
            w,
            h,
            &filters_pt,
            &subclass_lut,
            &noskip_mask,
            32,
            edges,
            &ll_mask,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                assert_eq!(p[p_off + y * stride + x], 128, "mismatch at ({}, {})", x, y);
            }
        }
    }

    #[test]
    fn test_wiener_multi_skip_mask() {
        let w = 8;
        let h = 8;
        let stride = 16;
        let (mut p, p_off, left, lpf, lpf_off, lpf_bottom, lpf_bottom_off, _, noskip_mask) =
            make_wiener_multi_test_data(w, h, stride);
        p.fill(100);
        let subclass_lut = vec![0u8; 256];
        let filters_user = [[127i8; 18]; 1];
        let ll_mask = vec![[0xFFFFu16; 4]; (h >> 2) + 1];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;

        ns_wiener_multi(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            lpf_off,
            &lpf_bottom,
            lpf_bottom_off,
            w,
            h,
            &filters_user,
            &subclass_lut,
            &noskip_mask,
            32,
            edges,
            &ll_mask,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                assert_eq!(
                    p[p_off + y * stride + x],
                    100,
                    "skip mask should prevent changes"
                );
            }
        }
    }

    #[test]
    fn test_ns_wiener_single_uv_identity() {
        let w = 8;
        let h = 8;
        let stride = 16;
        let p_off = stride + 4;
        let mut p = vec![128u8; stride * (h + 6)];
        let left = vec![[128u8; 6]; h + 4];
        let lpf = vec![128u8; stride * 4 + 8];
        let lpf_bottom = vec![128u8; stride * 4 + 8];
        let lstride = 32usize;
        let luma_off = 4 * lstride + 8;
        let luma = vec![128u8; lstride * (h * 2 + 12)];
        let luma_top = vec![128u8; lstride * 4 + 8];
        let luma_bottom = vec![128u8; lstride * 4 + 8];
        let filter = [0i8; 18];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let ll_mask = vec![[0u16; 4]; (h >> 2) + 1];

        ns_wiener_single_uv(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            4,
            &lpf_bottom,
            4,
            w,
            h,
            &filter,
            &luma,
            luma_off,
            lstride,
            &luma_top,
            8,
            &luma_bottom,
            8,
            1,
            1,
            2,
            edges,
            &ll_mask,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                assert_eq!(p[p_off + y * stride + x], 128, "mismatch at ({}, {})", x, y);
            }
        }
    }

    #[test]
    fn test_ns_wiener_single_uv_no_subsample() {
        let w = 8;
        let h = 8;
        let stride = 16;
        let p_off = stride + 4;
        let mut p = vec![128u8; stride * (h + 6)];
        let left = vec![[128u8; 6]; h + 4];
        let lpf = vec![128u8; stride * 4 + 8];
        let lpf_bottom = vec![128u8; stride * 4 + 8];
        let lstride = 16usize;
        let luma_off = 4 * lstride + 4;
        let luma = vec![128u8; lstride * (h + 12)];
        let luma_top = vec![128u8; lstride * 4 + 8];
        let luma_bottom = vec![128u8; lstride * 4 + 8];
        let filter = [0i8; 18];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let ll_mask = vec![[0u16; 4]; (h >> 2) + 1];

        ns_wiener_single_uv(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            4,
            &lpf_bottom,
            4,
            w,
            h,
            &filter,
            &luma,
            luma_off,
            lstride,
            &luma_top,
            4,
            &luma_bottom,
            4,
            0,
            0,
            2,
            edges,
            &ll_mask,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                assert_eq!(p[p_off + y * stride + x], 128, "mismatch at ({}, {})", x, y);
            }
        }
    }

    #[test]
    fn test_ns_wiener_single_uv_skip_mask() {
        let w = 8;
        let h = 8;
        let stride = 16;
        let p_off = stride + 4;
        let mut p = vec![100u8; stride * (h + 6)];
        let left = vec![[100u8; 6]; h + 4];
        let lpf = vec![100u8; stride * 4 + 8];
        let lpf_bottom = vec![100u8; stride * 4 + 8];
        let lstride = 16usize;
        let luma_off = 4 * lstride + 4;
        let luma = vec![100u8; lstride * (h + 12)];
        let luma_top = vec![100u8; lstride * 4 + 8];
        let luma_bottom = vec![100u8; lstride * 4 + 8];
        let filter = [127i8; 18];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let ll_mask = vec![[0xFFFFu16; 4]; (h >> 2) + 1];

        ns_wiener_single_uv(
            &mut p,
            p_off,
            stride,
            &left,
            &lpf,
            4,
            &lpf_bottom,
            4,
            w,
            h,
            &filter,
            &luma,
            luma_off,
            lstride,
            &luma_top,
            4,
            &luma_bottom,
            4,
            0,
            0,
            2,
            edges,
            &ll_mask,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                assert_eq!(p[p_off + y * stride + x], 100, "skip mask failed");
            }
        }
    }

    #[test]
    fn test_gdf_coords() {
        assert_eq!(GDF_COORDS.len(), 18);
        assert_eq!(GDF_COORDS[0], [6, 0]);
        assert_eq!(GDF_COORDS[17], [0, 1]);
    }

    #[test]
    fn test_gdf_prep_uniform() {
        let w = 8;
        let h = 8;
        let stride = 24;
        let p_off = 6 * stride + 6;
        let p = vec![128u8; stride * (h + 14)];
        let left = vec![[128u8; 6]; h + 8];
        let lpf = vec![128u8; stride * 8 + 8];
        let lpf_bottom = vec![128u8; stride * 4 + 8];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let mut dst = vec![0i8; h * w];

        gdf_prep(
            &mut dst,
            w,
            &p,
            p_off,
            stride,
            &left,
            &lpf,
            6,
            &lpf_bottom,
            6,
            w,
            h,
            0,
            0,
            edges,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                let _ = dst[y * w + x];
            }
        }
    }

    #[test]
    fn test_gdf_prep_inter() {
        let w = 8;
        let h = 8;
        let stride = 24;
        let p_off = 6 * stride + 6;
        let p = vec![128u8; stride * (h + 14)];
        let left = vec![[128u8; 6]; h + 8];
        let lpf = vec![128u8; stride * 8 + 8];
        let lpf_bottom = vec![128u8; stride * 4 + 8];
        let edges = LR_HAVE_TOP | LR_HAVE_BOTTOM | LR_HAVE_LEFT | LR_HAVE_RIGHT;
        let mut dst = vec![0i8; h * w];

        gdf_prep(
            &mut dst,
            w,
            &p,
            p_off,
            stride,
            &left,
            &lpf,
            6,
            &lpf_bottom,
            6,
            w,
            h,
            1,
            0,
            edges,
            8,
        );

        for y in 0..h {
            for x in 0..w {
                let _ = dst[y * w + x];
            }
        }
    }

    #[test]
    fn test_backup_nxu_3_pixels() {
        let src: Vec<u8> = (0..32).collect();
        let stride: isize = 8;
        let mut dst = [[0u8; 6]; 4];
        backup_nxu(&mut dst, &src, 5, stride, 4, 3);
        assert_eq!(dst[0][3..6], src[2..5]);
        assert_eq!(dst[1][3..6], src[10..13]);
        assert_eq!(dst[2][3..6], src[18..21]);
        assert_eq!(dst[3][3..6], src[26..29]);
    }

    #[test]
    fn test_backup_nxu_6_pixels() {
        let src: Vec<u8> = (0..24).collect();
        let stride: isize = 8;
        let mut dst = [[0u8; 6]; 2];
        backup_nxu(&mut dst, &src, 6, stride, 2, 6);
        assert_eq!(dst[0], [0, 1, 2, 3, 4, 5]);
        assert_eq!(dst[1], [8, 9, 10, 11, 12, 13]);
    }

    #[test]
    fn restoration_units_clip_to_each_tile_including_a_short_last_tile() {
        assert_eq!(unit_start(64, 64, 72, |_| false), 0);
        assert_eq!(unit_start(64, 64, 72, |start| start == 64), 64);
        assert_eq!(unit_start(64, 64, 96, |_| false), 64);
        assert_eq!(unit_address(0, 64, 2), (0, 4));
        assert_eq!(unit_address(256, 320, 2), (3, 4));
    }

    #[test]
    fn wiener_chroma_uses_unmodified_luma_and_clips_both_axes() {
        use crate::headers::{FrameHeader, SequenceHeader};
        use crate::lf_mask::FilterTiles;

        for layout in [PixelLayout::I420, PixelLayout::I422, PixelLayout::I444] {
            let sx = usize::from(layout != PixelLayout::I444);
            let sy = usize::from(layout == PixelLayout::I420);
            let strides = [256, 256 >> sx];
            let mut frame = FrameHeader::default();
            frame.sb128 = 1;
            let grid = &mut frame.tiling.t;
            grid.cols = 2;
            grid.rows = 2;
            grid.col_start_sb[..3].copy_from_slice(&[0, 1, 2]);
            grid.row_start_sb[..3].copy_from_slice(&[0, 1, 2]);
            let mut lr = Av2Restoration::default();
            for (plane, units) in lr.lr.iter_mut().enumerate() {
                frame.restoration.p[plane].restoration_type = RestorationType::NsWiener as u8;
                for (i, unit) in units.iter_mut().enumerate() {
                    unit.restoration_type = RestorationType::NsWiener as u8;
                    unit.ns_filter[0][..2].fill(5);
                    if plane == 0 {
                        continue;
                    }
                    // Two 4:2:2 units per SB vertically. Give each a different
                    // cross-component coefficient to catch a stale mask index.
                    unit.ns_filter[0][6..10].fill(if layout == PixelLayout::I422 {
                        3 + (i / 4) as i8
                    } else {
                        3
                    });
                }
            }
            let source: [Vec<u16>; 3] = std::array::from_fn(|pl| {
                let uv = usize::from(pl != 0);
                let w = strides[uv] as usize;
                let h = 256 >> (uv * sy);
                (0..w * h)
                    .map(|i| ((31 * (i % w) + 73 * (i / w) + pl * 97) % 900 + 55) as u16)
                    .collect()
            });
            let inputs = source.each_ref().map(Vec::as_slice);
            for isolated in [false, true] {
                let mut seq = SequenceHeader::default();
                seq.disable_loopfilters_across_tiles = isolated;
                let mut dst = source.clone();
                let mut db = std::array::from_fn(|pl| {
                    vec![0u16; strides[usize::from(pl != 0)] as usize * 20]
                });
                let seam = std::array::from_fn(|pl| {
                    let uv = usize::from(pl != 0);
                    let w = strides[uv] as usize;
                    let top = 128 >> (sy * uv);
                    let lines = if uv == 0 { 6 } else { 2 };
                    source[pl][(top - lines) * w..top * w].to_vec()
                });
                for sby in 0..2 {
                    crate::deblock::copy_db(
                        &mut db,
                        &inputs,
                        &strides,
                        64,
                        64,
                        sby,
                        true,
                        sx != 0,
                        sy != 0,
                        true,
                    );
                    let ctx = LrContext {
                        restoration_p: &frame.restoration.p,
                        sb128: true,
                        gdf_qp_idx: 0,
                        gdf_scale: 0,
                        cfl_ds_filter_index: 3,
                        layout,
                        bw: 64,
                        bh: 64,
                        sb256w: 1,
                        sbh: 2,
                        mask: &[Av2Filter::default()],
                        lr_mask: std::slice::from_ref(&lr),
                        lr_db_line: &db,
                        lr_cdef_line: &seam,
                        tiles: FilterTiles::new(&seq, &frame),
                        base_q: 0,
                        gdf_ref_dst_idx: 0,
                        ns_subclass_lut: &[],
                        pc_subclass_lut: &[],
                        pc_filters: &[],
                        inloop_filters: INLOOPFILTER_WIENER,
                        cur_stride: strides,
                        unit_size: [7, 7 - sx as u8],
                        restore_planes: LR_RESTORE_Y | LR_RESTORE_U | LR_RESTORE_V,
                        bitdepth: 10,
                    };
                    lr_sbrow_apply(&ctx, &mut dst.each_mut().map(Vec::as_mut_slice), sby);
                }

                // Independent scalar view of the four cardinal taps, using
                // only immutable source samples (§§7.20.2–3).
                for pl in 0..3 {
                    let (hx, hy) = if pl == 0 { (0, 0) } else { (sx, sy) };
                    let w = 256 >> hx;
                    for (i, &pixel) in dst[pl].iter().enumerate() {
                        let x = (i % w) as i32;
                        let y = (i / w) as i32;
                        let edge = if isolated { 128 } else { 256 };
                        let x0 = ((x << hx) / edge) * edge;
                        let y0 = ((y << hy) / edge) * edge;
                        let sample = |xx: i32, yy: i32| {
                            let xx = xx.clamp(x0 >> hx, ((x0 + edge) >> hx) - 1);
                            let yy = yy.clamp(y0 >> hy, ((y0 + edge) >> hy) - 1);
                            i32::from(source[pl][yy as usize * w + xx as usize])
                        };
                        let luma = |xx: i32, yy: i32| {
                            let xx = (xx << sx).clamp(x0, x0 + edge - 1 - sx as i32);
                            let yy = (yy << sy).clamp(0, 255 - sy as i32);
                            let tap = |dx: i32, dy: i32| {
                                let row = (yy + dy).clamp(y0, y0 + edge - 1);
                                i32::from(source[0][(row * 256 + xx + dx) as usize])
                            };
                            if sy == 0 {
                                tap(0, 0)
                            } else {
                                (tap(0, 0) + tap(0, 1) + tap(1, 0) + tap(1, 1)) >> 2
                            }
                        };
                        let m = sample(x, y);
                        let mut sum = m << 7;
                        for (dx, dy) in [(0, 1), (0, -1), (1, 0), (-1, 0)] {
                            sum += (sample(x + dx, y + dy) - m) * 5;
                            if pl != 0 {
                                let weight = if layout == PixelLayout::I422 {
                                    3 + (y + 8).min((y / 128 + 1) * 128 - 1) / 64
                                } else {
                                    3
                                };
                                sum += (luma(x + dx, y + dy) - luma(x, y)) * weight;
                            }
                        }
                        assert_eq!(
                            i32::from(pixel),
                            ((sum + 64) >> 7).clamp(0, 1023),
                            "{layout:?} isolated={isolated} plane={pl} at ({x}, {y})"
                        );
                    }
                }
            }
        }
    }
}
