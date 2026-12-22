// Adapted from h264r-decoder 0.1.0 (ml-rust), src/cabac_mb/mod.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
//! CABAC macroblock syntax decoding for I and P slices (ITU-T H.264 Clause 7.3.5 / 9.3).

use analyzer_playback::prediction::PredictorRule;

mod inter;
mod intra;
mod residual;

pub(crate) use intra::decode_i_mb_body;
pub(crate) use residual::decode_inter_residual_cabac;

use h264r_common::error::{Error, Result};
use h264r_common::frame::FrameBuf;
use h264r_common::params::{Pps, ScalingLists, Sps};
use h264r_common::tables::scan::BLOCK_4X4_INDEX;

use h264r_decoder::cabac::CabacDecoder;
use h264r_decoder::dpb::Dpb;
use crate::avc::trace::mb::{PictureState, decode_skip_mb};
use h264r_decoder::slice::{SliceHeader, SliceType};

use inter::decode_p_or_i_mb_cabac;
use intra::decode_i_mb_type_cabac;

pub(crate) struct CabacSliceCtx<'a> {
    pub(crate) pps: &'a Pps,
    pub(crate) sh: &'a SliceHeader,
    pub(crate) scaling: &'a ScalingLists,
    pub(crate) dpb: &'a Dpb,
    pub(crate) ref_l0: &'a [usize],
    pub(crate) ref_l1: &'a [usize],
    pub(crate) first_mb: usize,
    pub(crate) cur_qp: u8,
    pub(crate) cur_poc: i32,
    pub(crate) direct_8x8_inference_flag: bool,
}

/// Decode all macroblocks of a CABAC I, P, or B slice into `frame` and `state`.
#[allow(clippy::too_many_arguments)]
pub fn decode_cabac_slice(
    cabac: &mut CabacDecoder<'_>,
    sps: &Sps,
    pps: &Pps,
    sh: &SliceHeader,
    dpb: &Dpb,
    ref_l0: &[usize],
    ref_l1: &[usize],
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let total_mbs = state.mb_w * state.mb_h;
    let first_mb = sh.first_mb_in_slice as usize;
    let mut ctx = CabacSliceCtx {
        pps,
        sh,
        scaling: pps.scaling_lists.as_ref().unwrap_or(&sps.scaling_lists),
        dpb,
        ref_l0,
        ref_l1,
        first_mb,
        cur_qp: sh.slice_qp_y,
        cur_poc: state.cur_poc,
        direct_8x8_inference_flag: sps.direct_8x8_inference_flag,
    };
    state.prev_qp_delta_nz = false;
    if sh.slice_type == SliceType::B {
        return crate::avc::trace::cabac_b::decode_b_slice_cabac(cabac, &mut ctx, frame, state);
    }

    let mut mb_addr = first_mb;
    loop {
        if mb_addr >= total_mbs {
            return Err(Error::InvalidSyntax {
                field: "end_of_slice_flag",
                reason: "CABAC slice exceeded total macroblocks without termination",
            });
        }
        let (mb_x, mb_y) = (mb_addr % state.mb_w, mb_addr / state.mb_w);
        if sh.slice_type == SliceType::P {
            let ctx_idx = 11 + mb_ctx_inc(state, mb_x, mb_y, first_mb, |n| !state.mb_skip[n]);
            if cabac.decode_decision(ctx_idx)? != 0 {
                decode_skip_mb(
                    mb_addr,
                    ctx.pps,
                    ctx.sh,
                    dpb,
                    ref_l0,
                    &[],
                    ctx.cur_qp,
                    frame,
                    state,
                )?;
            } else {
                decode_p_or_i_mb_cabac(cabac, &mut ctx, mb_x, mb_y, frame, state)?;
            }
        } else {
            let mb_type = decode_i_mb_type_cabac(cabac, state, mb_x, mb_y, first_mb)?;
            decode_i_mb_body(cabac, &mut ctx, mb_x, mb_y, mb_type, frame, state)?;
        }
        mb_addr += 1;
        if cabac.decode_terminate() != 0 {
            break;
        }
    }
    Ok(())
}

#[inline]
pub(crate) fn mb_avail_a(mb_x: usize, mb_addr: usize, first_mb: usize) -> Option<usize> {
    (mb_x > 0 && mb_addr > first_mb).then(|| mb_addr - 1)
}

#[inline]
pub(crate) fn mb_avail_b(
    mb_y: usize,
    mb_w: usize,
    mb_addr: usize,
    first_mb: usize,
) -> Option<usize> {
    (mb_y > 0 && mb_addr >= first_mb + mb_w).then(|| mb_addr - mb_w)
}

pub(crate) fn mb_ctx_inc(
    state: &PictureState,
    mb_x: usize,
    mb_y: usize,
    first_mb: usize,
    pred: impl Fn(usize) -> bool,
) -> usize {
    let mb_addr = mb_y * state.mb_w + mb_x;
    let ca = usize::from(mb_avail_a(mb_x, mb_addr, first_mb).is_some_and(&pred));
    let cb = usize::from(mb_avail_b(mb_y, state.mb_w, mb_addr, first_mb).is_some_and(pred));
    ca + cb
}

pub(crate) fn b4_avail_a(
    state: &PictureState,
    bx: usize,
    by: usize,
    first_mb: usize,
) -> Option<usize> {
    if bx == 0 || ((bx & 3) == 0 && (by / 4) * state.mb_w + (bx / 4) - 1 < first_mb) {
        return None;
    }
    Some(state.b4_idx(bx - 1, by))
}

pub(crate) fn b4_avail_b(
    state: &PictureState,
    bx: usize,
    by: usize,
    first_mb: usize,
) -> Option<usize> {
    if by == 0 || ((by & 3) == 0 && (by / 4 - 1) * state.mb_w + (bx / 4) < first_mb) {
        return None;
    }
    Some(state.b4_idx(bx, by - 1))
}

pub(crate) fn b4_avail_c_or_d(
    state: &PictureState,
    bx: usize,
    by: usize,
    pw4: usize,
    first_mb: usize,
) -> Option<usize> {
    let cx = bx + pw4;
    let c_avail = if by == 0 || cx >= state.mb_w * 4 {
        false
    } else if (by & 3) == 0 {
        (by / 4 - 1) * state.mb_w + (cx / 4) >= first_mb
    } else if (bx & 3) + pw4 < 4 {
        BLOCK_4X4_INDEX[(by & 3) - 1][(bx & 3) + pw4] < BLOCK_4X4_INDEX[by & 3][bx & 3]
    } else {
        false
    };
    if c_avail {
        return Some(state.b4_idx(cx, by - 1));
    }
    if bx == 0 || by == 0 || ((by - 1) / 4) * state.mb_w + ((bx - 1) / 4) < first_mb {
        return None;
    }
    Some(state.b4_idx(bx - 1, by - 1))
}

#[inline]
fn median3(a: i16, b: i16, c: i16) -> i16 {
    a.max(b).min(c.max(a.min(b)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mvp_partition_list(
    state: &PictureState,
    mv_list: &[[i16; 2]],
    ref_idx_list: &[i8],
    bx: usize,
    by: usize,
    pw4: usize,
    ref_idx: i8,
    mb_type: u32,
    part_idx: usize,
    first_mb: usize,
) -> ([i16; 2], PredictorRule) {
    let a = b4_avail_a(state, bx, by, first_mb).map(|i| (mv_list[i], ref_idx_list[i]));
    let b = b4_avail_b(state, bx, by, first_mb).map(|i| (mv_list[i], ref_idx_list[i]));
    let c = b4_avail_c_or_d(state, bx, by, pw4, first_mb).map(|i| (mv_list[i], ref_idx_list[i]));

    if (mb_type == 1 && part_idx == 0) || (mb_type == 2 && part_idx == 1) {
        let dir = if mb_type == 1 { b } else { c };
        if let Some((mv, r)) = dir
            && r == ref_idx
        {
            return (mv, PredictorRule::Directional(if mb_type == 1 { 1 } else { 2 }));
        }
    } else if ((mb_type == 1 && part_idx == 1) || (mb_type == 2 && part_idx == 0))
        && let Some((mv, r)) = a
        && r == ref_idx
    {
        return (mv, PredictorRule::Directional(0));
    }

    let mut matches = [None; 3];
    let mut match_count = 0usize;
    for (i, n) in [a, b, c].into_iter().enumerate() {
        if let Some((mv, r)) = n && r == ref_idx {
            matches[match_count] = Some((mv, PredictorRule::UniqueMatch(i)));
            match_count += 1;
        }
    }
    if match_count == 1
        && let Some(mv) = matches[0]
    {
        return mv;
    }
    if b.is_none() && c.is_none() {
        return a.map_or(([0, 0], PredictorRule::NoNeighbors), |x| (x.0, PredictorRule::Left));
    }
    let (va, vb, vc) = (
        a.map_or([0, 0], |x| x.0),
        b.map_or([0, 0], |x| x.0),
        c.map_or([0, 0], |x| x.0),
    );
    ([median3(va[0], vb[0], vc[0]), median3(va[1], vb[1], vc[1])], PredictorRule::Median)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn mvp_partition(
    state: &PictureState,
    bx: usize,
    by: usize,
    pw4: usize,
    ref_idx: i8,
    mb_type: u32,
    part_idx: usize,
    first_mb: usize,
) -> ([i16; 2], PredictorRule) {
    mvp_partition_list(
        state,
        &state.mv_l0,
        &state.ref_idx_l0,
        bx,
        by,
        pw4,
        ref_idx,
        mb_type,
        part_idx,
        first_mb,
    )
}

pub(crate) fn decode_i16x16_suffix(
    cabac: &mut CabacDecoder<'_>,
    luma_c: usize,
    c0: usize,
    c1: usize,
    pm1: usize,
    pm0: usize,
) -> Result<u32> {
    let cbp_luma = cabac.decode_decision(luma_c)?;
    let c0 = cabac.decode_decision(c0)?;
    let cbp_chroma = if c0 == 0 {
        0
    } else {
        1 + cabac.decode_decision(c1)?
    };
    let pred_mode = (cabac.decode_decision(pm1)? << 1) | cabac.decode_decision(pm0)?;
    Ok(1 + u32::from(pred_mode) + 4 * u32::from(cbp_chroma) + if cbp_luma != 0 { 12 } else { 0 })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_ref_idx_cabac(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    ref_idx_list: &[i8],
    num_ref: u8,
    field: &'static str,
    bx: usize,
    by: usize,
    first_mb: usize,
) -> Result<u32> {
    if num_ref <= 1 {
        return Ok(0);
    }
    let inc = |pos: Option<usize>| {
        usize::from(pos.is_some_and(|i| !state.b4_is_direct[i] && ref_idx_list[i] > 0))
    };
    let ctx0 = 54
        + inc(b4_avail_a(state, bx, by, first_mb))
        + 2 * inc(b4_avail_b(state, bx, by, first_mb));
    let val = cabac.decode_unary(u32::from(num_ref - 1), field, |b| match b {
        0 => ctx0,
        1 => 58,
        _ => 59,
    })?;
    if val >= u32::from(num_ref) {
        return Err(Error::InvalidValue {
            field,
            value: i64::from(val),
            reason: "exceeds active reference list length",
        });
    }
    Ok(val)
}

pub(crate) fn decode_mvd_comp(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    mvd_list: &[[i16; 2]],
    bx: usize,
    by: usize,
    first_mb: usize,
    field: &'static str,
) -> Result<[i16; 2]> {
    let mvd_a = b4_avail_a(state, bx, by, first_mb).map_or([0, 0], |i| mvd_list[i]);
    let mvd_b = b4_avail_b(state, bx, by, first_mb).map_or([0, 0], |i| mvd_list[i]);
    let mut out = [0i16; 2];
    for (comp, base) in [(0usize, 40usize), (1usize, 47usize)] {
        let abs_sum = u32::from(mvd_a[comp].unsigned_abs()) + u32::from(mvd_b[comp].unsigned_abs());
        let inc0 = if abs_sum < 3 {
            0
        } else if abs_sum <= 32 {
            1
        } else {
            2
        };
        let v = cabac.decode_ueg0(base, inc0)?;
        out[comp] = i16::try_from(v).map_err(|_| Error::InvalidValue {
            field,
            value: i64::from(v),
            reason: "out of i16 range",
        })?;
    }
    Ok(out)
}
