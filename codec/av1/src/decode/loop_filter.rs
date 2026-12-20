//! The loop filter (section 7.14): every transform and block edge filtered across, vertical edges first, with
//! strengths from the frame, segment, reference and mode, and 4, 6, 8 or 14-tap filters by the edge's size.

use crate::decode::consts::*;
use crate::decode::frame::{FrameState, Plane};
use crate::decode::frame_header::FrameHeader;
use crate::decode::sequence::SequenceHeader;

struct Strength {
    lvl: i32,
    limit: i32,
    blimit: i32,
    thresh: i32,
}

fn strength(
    st: &FrameState,
    h: &FrameHeader,
    row: usize,
    col: usize,
    plane: usize,
    pass: usize,
) -> Strength {
    let m = st.mi(row, col);
    let segment = usize::from(m.segment_id & 7);
    let rf = m.ref_frame[0];
    let mode = m.y_mode;
    let mode_type = usize::from(mode >= NEARESTMV && mode != GLOBALMV && mode != GLOBAL_GLOBALMV);
    let i = if plane == 0 { pass } else { plane + 1 };
    let delta_lf = i32::from(if h.delta_lf_multi {
        m.delta_lf[i]
    } else {
        m.delta_lf[0]
    });
    let base = (delta_lf + h.loop_filter_level[i]).clamp(0, MAX_LOOP_FILTER);
    let mut lvl = base;
    let feature = SEG_LVL_ALT_LF_Y_V + i;
    if h.seg_feature_active(segment, feature) {
        lvl = (h.seg.data[segment][feature] + lvl).clamp(0, MAX_LOOP_FILTER);
    }
    if h.loop_filter_delta_enabled {
        let n_shift = lvl >> 5;
        if rf <= INTRA_FRAME {
            lvl += h.loop_filter_ref_deltas[0] << n_shift;
        } else {
            lvl += (h.loop_filter_ref_deltas[rf as usize] << n_shift)
                + (h.loop_filter_mode_deltas[mode_type] << n_shift);
        }
        lvl = lvl.clamp(0, MAX_LOOP_FILTER);
    }
    let sharp = h.loop_filter_sharpness;
    let shift = if sharp > 4 {
        2
    } else if sharp > 0 {
        1
    } else {
        0
    };
    let limit = if sharp > 0 {
        (lvl >> shift).clamp(1, 9 - sharp)
    } else {
        (lvl >> shift).max(1)
    };
    Strength {
        lvl,
        limit,
        blimit: 2 * (lvl + 2) + limit,
        thresh: lvl >> 4,
    }
}

/// Filters the samples across one edge position: `at` is the first sample past the edge, `step` the distance
/// between samples across it.
fn filter_sample(
    data: &mut [u16],
    at: usize,
    step: usize,
    plane: usize,
    s: &Strength,
    filter_size: usize,
    bd: u32,
) {
    // The samples the filter reads must be in the plane (they always are for a stream that's whole)
    let (back, ahead) = if filter_size >= 16 { (7, 6) } else { (4, 3) };
    if at < back * step || at + ahead * step >= data.len() {
        return;
    }
    let get = |data: &[u16], k: isize| i32::from(data[(at as isize + k * step as isize) as usize]);
    let q0 = get(data, 0);
    let q1 = get(data, 1);
    let q2 = get(data, 2);
    let q3 = get(data, 3);
    let p0 = get(data, -1);
    let p1 = get(data, -2);
    let p2 = get(data, -3);
    let p3 = get(data, -4);
    let sh = bd - 8;
    let hev = (p1 - p0).abs() > (s.thresh << sh) || (q1 - q0).abs() > (s.thresh << sh);
    let filter_len = if filter_size == 4 {
        4
    } else if plane != 0 {
        6
    } else if filter_size == 8 {
        8
    } else {
        16
    };
    let limit_bd = s.limit << sh;
    let blimit_bd = s.blimit << sh;
    let mut mask = (p1 - p0).abs() > limit_bd
        || (q1 - q0).abs() > limit_bd
        || (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > blimit_bd;
    if filter_len >= 6 {
        mask |= (p2 - p1).abs() > limit_bd || (q2 - q1).abs() > limit_bd;
    }
    if filter_len >= 8 {
        mask |= (p3 - p2).abs() > limit_bd || (q3 - q2).abs() > limit_bd;
    }
    if mask {
        return;
    }
    let thr = 1 << sh;
    let mut flat = false;
    if filter_size >= 8 {
        let mut m = (p1 - p0).abs() > thr
            || (q1 - q0).abs() > thr
            || (p2 - p0).abs() > thr
            || (q2 - q0).abs() > thr;
        if filter_len >= 8 {
            m |= (p3 - p0).abs() > thr || (q3 - q0).abs() > thr;
        }
        flat = !m;
    }
    let mut flat2 = false;
    if filter_size >= 16 {
        let q4 = get(data, 4);
        let q5 = get(data, 5);
        let q6 = get(data, 6);
        let p4 = get(data, -5);
        let p5 = get(data, -6);
        let p6 = get(data, -7);
        flat2 = !((p6 - p0).abs() > thr
            || (q6 - q0).abs() > thr
            || (p5 - p0).abs() > thr
            || (q5 - q0).abs() > thr
            || (p4 - p0).abs() > thr
            || (q4 - q0).abs() > thr);
    }
    if filter_size == 4 || !flat {
        narrow_filter(data, at, step, hev, bd);
    } else if filter_size == 8 || !flat2 {
        wide_filter(data, at, step, plane, 3);
    } else {
        wide_filter(data, at, step, plane, 4);
    }
}

fn narrow_filter(data: &mut [u16], at: usize, step: usize, hev: bool, bd: u32) {
    let idx = |k: isize| (at as isize + k * step as isize) as usize;
    let lo = -(1 << (bd - 1));
    let hi = (1 << (bd - 1)) - 1;
    let c = |v: i32| v.clamp(lo, hi);
    let off = 0x80 << (bd - 8);
    let q0 = i32::from(data[idx(0)]);
    let q1 = i32::from(data[idx(1)]);
    let p0 = i32::from(data[idx(-1)]);
    let p1 = i32::from(data[idx(-2)]);
    let (ps1, ps0, qs0, qs1) = (p1 - off, p0 - off, q0 - off, q1 - off);
    let mut filter = if hev { c(ps1 - qs1) } else { 0 };
    filter = c(filter + 3 * (qs0 - ps0));
    let filter1 = c(filter + 4) >> 3;
    let filter2 = c(filter + 3) >> 3;
    data[idx(0)] = (c(qs0 - filter1) + off) as u16;
    data[idx(-1)] = (c(ps0 + filter2) + off) as u16;
    if !hev {
        let f = round2(filter1, 1);
        data[idx(1)] = (c(qs1 - f) + off) as u16;
        data[idx(-2)] = (c(ps1 + f) + off) as u16;
    }
}

fn wide_filter(data: &mut [u16], at: usize, step: usize, plane: usize, log2_size: u32) {
    let n: isize = if log2_size == 4 {
        6
    } else if plane == 0 {
        3
    } else {
        2
    };
    let n2: isize = if log2_size == 3 && plane == 0 { 0 } else { 1 };
    let idx = |k: isize| (at as isize + k * step as isize) as usize;
    let mut src = [0i32; 14];
    for k in -(n + 1)..=n {
        src[(k + 7) as usize] = i32::from(data[idx(k)]);
    }
    let mut f = [0i32; 12];
    for i in -n..n {
        let mut t = 0;
        for j in -n..=n {
            let p = (i + j).clamp(-(n + 1), n);
            let tap = if j.abs() <= n2 { 2 } else { 1 };
            t += src[(p + 7) as usize] * tap;
        }
        f[(i + 6) as usize] = round2(t, log2_size);
    }
    for i in -n..n {
        data[idx(i)] = f[(i + 6) as usize] as u16;
    }
}

fn filter_size(prev_tx: u8, tx: u8, pass: usize, plane: usize) -> usize {
    let base = if pass == 0 {
        tx_width(prev_tx).min(tx_width(tx))
    } else {
        tx_height(prev_tx).min(tx_height(tx))
    };
    if plane == 0 {
        base.min(16)
    } else {
        base.min(8)
    }
}

/// The loop filter process over the whole frame.
pub fn filter_frame(
    st: &mut FrameState,
    h: &FrameHeader,
    seq: &SequenceHeader,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(), crate::decode::Av1Error> {
    let num_planes = seq.color_config.num_planes();
    let (ssx, ssy) = (
        usize::from(seq.color_config.subsampling_x),
        usize::from(seq.color_config.subsampling_y),
    );
    let bd = u32::from(seq.color_config.bit_depth.as_u8());
    for plane in 0..num_planes {
        if plane != 0 && h.loop_filter_level[1 + plane] == 0 {
            continue;
        }
        let (sx, sy) = if plane > 0 { (ssx, ssy) } else { (0, 0) };
        for pass in 0..2 {
            let row_step = 1 << sy;
            let col_step = 1 << sx;
            let mut row = 0;
            while row < st.mi_rows {
                crate::decode::inspect::check(cancelled)?;
                let mut col = 0;
                while col < st.mi_cols {
                    edge(st, h, plane, pass, row, col, sx, sy, bd);
                    col += col_step;
                }
                row += row_step;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn edge(
    st: &mut FrameState,
    h: &FrameHeader,
    plane: usize,
    pass: usize,
    row: usize,
    col: usize,
    sx: usize,
    sy: usize,
    bd: u32,
) {
    let (dx, dy) = if pass == 0 { (1, 0) } else { (0, 1) };
    let x = col * 4;
    let y = row * 4;
    let row = row | sy;
    let col = col | sx;
    if x >= h.frame_width as usize
        || y >= h.frame_height as usize
        || (pass == 0 && x == 0)
        || (pass == 1 && y == 0)
    {
        return;
    }
    let xp = x >> sx;
    let yp = y >> sy;
    let prev_row = row - (dy << sy);
    let prev_col = col - (dx << sx);
    let m = *st.mi(row, col);
    let stride = st.mi_stride;
    let tx = st.lf_tx_sizes[plane][(row >> sy) * stride + (col >> sx)];
    let plane_size = plane_residual_size(m.mi_size, sx, sy);
    if plane_size == BLOCK_INVALID {
        return;
    }
    let is_intra = m.ref_frame[0] <= INTRA_FRAME;
    let prev_tx = st.lf_tx_sizes[plane][(prev_row >> sy) * stride + (prev_col >> sx)];
    let is_block_edge = if pass == 0 {
        xp.is_multiple_of(block_width(plane_size))
    } else {
        yp.is_multiple_of(block_height(plane_size))
    };
    let is_tx_edge = if pass == 0 {
        xp.is_multiple_of(tx_width(tx))
    } else {
        yp.is_multiple_of(tx_height(tx))
    };
    let apply = is_tx_edge && (is_block_edge || !m.skip || is_intra);
    if !apply {
        return;
    }
    let size = filter_size(prev_tx, tx, pass, plane);
    let mut s = strength(st, h, row, col, plane, pass);
    if s.lvl == 0 {
        s = strength(st, h, prev_row, prev_col, plane, pass);
    }
    if s.lvl == 0 {
        return;
    }
    let p: &mut Plane = &mut st.cur.planes[plane];
    let pstride = p.stride;
    let step = if pass == 0 { 1 } else { pstride };
    for i in 0..4 {
        let (sxp, syp) = (xp + dy * i, yp + dx * i);
        if sxp >= p.width || syp >= p.height {
            continue;
        }
        filter_sample(&mut p.data, syp * pstride + sxp, step, plane, &s, size, bd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_step_is_smoothed_and_a_big_one_kept() {
        let s = Strength {
            lvl: 32,
            limit: 8,
            blimit: 76,
            thresh: 2,
        };
        // A step of 4 across the edge in a flat area: the wide filter evens it out
        let mut d = vec![100u16; 8];
        d.extend(vec![104u16; 8]);
        filter_sample(&mut d, 8, 1, 0, &s, 8, 8);
        assert!(d.windows(2).all(|w| w[0] <= w[1]));
        assert!(d[7] > 100 && d[8] < 104);
        // A step of 100 is an edge in the picture: left alone
        let mut d = vec![50u16; 8];
        d.extend(vec![150u16; 8]);
        let before = d.clone();
        filter_sample(&mut d, 8, 1, 0, &s, 8, 8);
        assert_eq!(d, before);
    }

    #[test]
    fn the_narrow_filter_moves_the_two_samples_nearest_the_edge() {
        let mut d = vec![90u16, 90, 100, 100, 110, 110, 120, 120];
        narrow_filter(&mut d, 4, 1, false, 8);
        assert_eq!(&d[..2], &[90, 90]);
        assert!(d[3] > 100 && d[4] < 110);
        assert_eq!(&d[6..], &[120, 120]);
    }

    #[test]
    fn filter_sizes_follow_the_smaller_transform() {
        assert_eq!(filter_size(TX_32X32, 1, 0, 0), 8);
        assert_eq!(filter_size(TX_32X32, TX_32X32, 0, 0), 16);
        assert_eq!(filter_size(TX_32X32, TX_32X32, 1, 1), 8);
        assert_eq!(filter_size(TX_4X4, TX_64X64, 1, 0), 4);
    }
}
