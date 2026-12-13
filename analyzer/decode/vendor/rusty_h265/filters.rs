// Adapted from rusty_h265 1.0.0 (Mata Network), src/filters.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE.
use rusty_h265::{pic::{PRED_INTRA, PicState}, ps::Pps};

/// §8.7.2.4 boundary strength for the edge between the 4×4 blocks `p` and `q`
/// (indices into the per-4×4 maps); `tu_edge` says the edge is a transform
/// block edge.
pub(crate) fn boundary_strength(st: &PicState, p: usize, q: usize, tu_edge: bool) -> u8 {
    if st.cell[p].pred_mode == PRED_INTRA || st.cell[q].pred_mode == PRED_INTRA {
        return 2;
    }
    if tu_edge && (st.cell[p].nz != 0 || st.cell[q].nz != 0) {
        return 1;
    }
    let mp = &st.motion[p];
    let mq = &st.motion[q];
    let np = mp.pred_flags.count_ones();
    let nq = mq.pred_flags.count_ones();
    if np != nq {
        return 1;
    }
    let far = |a: [i16; 2], b: [i16; 2]| (a[0] as i32 - b[0] as i32).abs() >= 4 || (a[1] as i32 - b[1] as i32).abs() >= 4;
    if np == 1 {
        let (rp, vp) = if mp.pred_flags & 1 != 0 { (mp.ref_poc[0], mp.mv[0]) } else { (mp.ref_poc[1], mp.mv[1]) };
        let (rq, vq) = if mq.pred_flags & 1 != 0 { (mq.ref_poc[0], mq.mv[0]) } else { (mq.ref_poc[1], mq.mv[1]) };
        if rp != rq {
            return 1;
        }
        return far(vp, vq) as u8;
    }
    // two motion vectors each
    let (p0, p1, q0, q1) = (mp.ref_poc[0], mp.ref_poc[1], mq.ref_poc[0], mq.ref_poc[1]);
    let same_set = (p0 == q0 && p1 == q1) || (p0 == q1 && p1 == q0);
    if !same_set {
        return 1;
    }
    if p0 != p1 {
        // distinct reference pictures: compare the vectors that share a picture
        if p0 == q0 {
            (far(mp.mv[0], mq.mv[0]) || far(mp.mv[1], mq.mv[1])) as u8
        } else {
            (far(mp.mv[0], mq.mv[1]) || far(mp.mv[1], mq.mv[0])) as u8
        }
    } else {
        // both vectors point at the same picture
        let straight = far(mp.mv[0], mq.mv[0]) || far(mp.mv[1], mq.mv[1]);
        let crossed = far(mp.mv[0], mq.mv[1]) || far(mp.mv[1], mq.mv[0]);
        (straight && crossed) as u8
    }
}

/// The tile/slice half of [`edge_allowed`], for the two blocks in DIFFERENT
/// CTBs.
///
/// `#[cold]`: an edge crosses a CTB boundary once every 16 (or 32, or 64)
/// samples along the scan, so the overwhelming majority of edges answer
/// `cp == cq` and never come here -- but inlined, its four indexed reads put
/// twelve guard branches into `apply_in_loop_filters` for a path almost no
/// edge takes.
#[cold]
#[inline(never)]
fn across_ctb(st: &PicState, pps: &Pps, cp: usize, cq: usize, lf_across_slices: bool) -> bool {
    if st.tile_id[cp] != st.tile_id[cq] && !pps.loop_filter_across_tiles_enabled {
        return false;
    }
    if st.slice_addr[cp] != st.slice_addr[cq] && !lf_across_slices {
        return false;
    }
    true
}

/// Whether the edge between 4×4 blocks p (left/above) and q may be filtered
/// at all (picture, tile and slice boundaries, disabled slices).
///
/// `cq` and the q block's filter parameters come from the caller: the two
/// directions of one 4×4 block share a q, so deriving them here computed the
/// same `ctb_of` twice, read `ctb_filter` twice and tested `deblock_disabled`
/// twice per block.
#[inline]
pub(crate) fn edge_allowed(st: &PicState, pps: &Pps, cp: usize, cq: usize, lf_across_slices: bool) -> bool {
    cp == cq || across_ctb(st, pps, cp, cq, lf_across_slices)
}
