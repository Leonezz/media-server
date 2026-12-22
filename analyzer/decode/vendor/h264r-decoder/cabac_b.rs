// Adapted from h264r-decoder 0.1.0 (ml-rust), src/cabac_b.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
//! CABAC macroblock syntax decoding for B slices (ITU-T H.264 Clause 7.3.5 / 8.4 / 9.3).

use h264r_common::deblock::BlockDeblockInfo;
use h264r_common::error::{Error, Result};
use h264r_common::frame::FrameBuf;
use h264r_common::inter::{
    apply_bi_weight, apply_uni_weight, avg_pred, implicit_weights, mc_chroma, mc_luma,
};

use h264r_decoder::cabac::CabacDecoder;
use crate::avc::trace::cabac_mb::{
    CabacSliceCtx, b4_avail_a, b4_avail_b, b4_avail_c_or_d, decode_i_mb_body, decode_i16x16_suffix,
    decode_inter_residual_cabac, decode_mvd_comp, decode_ref_idx_cabac, mb_ctx_inc,
    mvp_partition_list,
};
use h264r_decoder::dpb::RefStatus;
use crate::avc::trace::mb::PictureState;
use analyzer_playback::prediction::{MotionMethod, PredictorRule, TemporalScale};
use crate::prediction::rect;

/// Decode all macroblocks of a CABAC B slice into `frame` and `state`.
pub(crate) fn decode_b_slice_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let total_mbs = state.mb_w * state.mb_h;
    let mut mb_addr = ctx.first_mb;
    loop {
        if mb_addr >= total_mbs {
            return Err(Error::InvalidSyntax {
                field: "end_of_slice_flag",
                reason: "CABAC B slice exceeded total macroblocks without termination",
            });
        }
        let (mb_x, mb_y) = (mb_addr % state.mb_w, mb_addr / state.mb_w);
        let skip_ctx = 24 + mb_ctx_inc(state, mb_x, mb_y, ctx.first_mb, |n| !state.mb_skip[n]);
        if cabac.decode_decision(skip_ctx)? != 0 {
            decode_b_skip_mb(ctx, mb_x, mb_y, frame, state)?;
        } else {
            decode_b_mb_cabac(cabac, ctx, mb_x, mb_y, frame, state)?;
        }
        mb_addr += 1;
        if cabac.decode_terminate() != 0 {
            break;
        }
    }
    Ok(())
}

fn decode_b_mb_type(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    mb_x: usize,
    mb_y: usize,
    first_mb: usize,
) -> Result<u32> {
    let inc = mb_ctx_inc(state, mb_x, mb_y, first_mb, |n| {
        !state.mb_skip[n] && !state.mb_is_direct[n]
    });
    if cabac.decode_decision(27 + inc)? == 0 {
        return Ok(0);
    }
    if cabac.decode_decision(30)? == 0 {
        let b2 = u32::from(cabac.decode_decision(32)?);
        return Ok(1 + b2);
    }
    if cabac.decode_decision(31)? == 0 {
        let b3 = u32::from(cabac.decode_decision(32)?);
        let b4 = u32::from(cabac.decode_decision(32)?);
        let b5 = u32::from(cabac.decode_decision(32)?);
        return Ok(3 + ((b3 << 2) | (b4 << 1) | b5));
    }
    if cabac.decode_decision(32)? == 0 {
        let b4 = u32::from(cabac.decode_decision(32)?);
        let b5 = u32::from(cabac.decode_decision(32)?);
        let b6 = u32::from(cabac.decode_decision(32)?);
        return Ok(12 + ((b4 << 2) | (b5 << 1) | b6));
    }
    let b4 = cabac.decode_decision(32)?;
    let b5 = cabac.decode_decision(32)?;
    match (b4, b5) {
        (0, 0) => {
            let b6 = u32::from(cabac.decode_decision(32)?);
            Ok(20 + b6)
        }
        (0, 1) => {
            if cabac.decode_decision(32)? == 0 {
                Ok(23)
            } else if cabac.decode_terminate() != 0 {
                Ok(23 + 25)
            } else {
                Ok(23 + decode_i16x16_suffix(cabac, 33, 34, 34, 35, 35)?)
            }
        }
        (1, 0) => Ok(11),
        _ => Ok(22),
    }
}

fn decode_b_skip_mb(
    ctx: &CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_qp[mb_addr] = ctx.cur_qp;
    state.mb_is_intra[mb_addr] = false;
    state.mb_skip[mb_addr] = true;
    state.mb_is_direct[mb_addr] = true;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_is_pcm[mb_addr] = false;
    state.mb_transform_8x8[mb_addr] = false;
    state.mb_cbp[mb_addr] = 0;
    state.cbf_luma_dc[mb_addr] = false;
    state.cbf_cb_dc[mb_addr] = false;
    state.cbf_cr_dc[mb_addr] = false;
    state.prev_qp_delta_nz = false;

    derive_and_mc_b_direct(ctx, mb_x, mb_y, frame, state)?;

    for dy in 0..4usize {
        for dx in 0..4usize {
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            state.nz_luma[idx] = 0;
            state.cbf_luma_ac[idx] = false;
            state.deblock_info[idx].has_nz_coeff = false;
        }
    }
    for dy in 0..2usize {
        for dx in 0..2usize {
            let bc = state.bc_idx(mb_x * 2 + dx, mb_y * 2 + dy);
            state.nz_cb[bc] = 0;
            state.nz_cr[bc] = 0;
            state.cbf_cb_ac[bc] = false;
            state.cbf_cr_ac[bc] = false;
        }
    }
    Ok(())
}

fn decode_b_mb_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_type = decode_b_mb_type(cabac, state, mb_x, mb_y, ctx.first_mb)?;
    if mb_type >= 23 {
        return decode_i_mb_body(cabac, ctx, mb_x, mb_y, mb_type - 23, frame, state);
    }
    if mb_type >= 4 {
        return Err(Error::Unsupported {
            feature: "b_mb_type",
            value: i64::from(mb_type),
            reason: "sub-partitioned B macroblock type is not supported in CABAC path",
        });
    }

    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_is_intra[mb_addr] = false;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_is_pcm[mb_addr] = false;
    state.mb_skip[mb_addr] = false;
    state.cbf_luma_dc[mb_addr] = false;

    if mb_type == 0 {
        state.mb_is_direct[mb_addr] = true;
        derive_and_mc_b_direct(ctx, mb_x, mb_y, frame, state)?;
    } else {
        state.mb_is_direct[mb_addr] = false;
        let use_l0 = matches!(mb_type, 1 | 3);
        let use_l1 = matches!(mb_type, 2 | 3);
        let bx = mb_x * 4;
        let by = mb_y * 4;

        let ref0_i = if use_l0 {
            decode_ref_idx_cabac(
                cabac,
                state,
                &state.ref_idx_l0,
                ctx.sh.num_ref_idx_l0_active,
                "ref_idx_l0",
                bx,
                by,
                ctx.first_mb,
            )? as usize
        } else {
            0
        };
        let ref1_i = if use_l1 {
            decode_ref_idx_cabac(
                cabac,
                state,
                &state.ref_idx_l1,
                ctx.sh.num_ref_idx_l1_active,
                "ref_idx_l1",
                bx,
                by,
                ctx.first_mb,
            )? as usize
        } else {
            0
        };

        let mut predictors = [None; 2];
        let (mv0, mvd0) = if use_l0 {
            let (mvp, rule) = mvp_partition_list(
                state,
                &state.mv_l0,
                &state.ref_idx_l0,
                bx,
                by,
                4,
                ref0_i as i8,
                0,
                0,
                ctx.first_mb,
            );
            let mvd = decode_mvd_comp(cabac, state, &state.mvd_l0, bx, by, ctx.first_mb, "mvd_l0")?;
            predictors[0] = Some(((mvp, rule), Some(mvd)));
            (
                [mvp[0].wrapping_add(mvd[0]), mvp[1].wrapping_add(mvd[1])],
                mvd,
            )
        } else {
            ([0, 0], [0, 0])
        };

        let (mv1, mvd1) = if use_l1 {
            let (mvp, rule) = mvp_partition_list(
                state,
                &state.mv_l1,
                &state.ref_idx_l1,
                bx,
                by,
                4,
                ref1_i as i8,
                0,
                0,
                ctx.first_mb,
            );
            let mvd = decode_mvd_comp(cabac, state, &state.mvd_l1, bx, by, ctx.first_mb, "mvd_l1")?;
            predictors[1] = Some(((mvp, rule), Some(mvd)));
            (
                [mvp[0].wrapping_add(mvd[0]), mvp[1].wrapping_add(mvd[1])],
                mvd,
            )
        } else {
            ([0, 0], [0, 0])
        };

        state.b_partition((mb_x, mb_y), [use_l0.then_some((ref0_i, mv0)), use_l1.then_some((ref1_i, mv1))],
            predictors, MotionMethod::Inter, None, false);
        mc_b_partition(
            ctx, mb_x, mb_y, 0, 0, 16, 16, use_l0, ref0_i, mv0, mvd0, use_l1, ref1_i, mv1, mvd1,
            false, frame, state,
        )?;
    }

    let no_sub_lt_8x8 = mb_type != 0 || ctx.direct_8x8_inference_flag;
    decode_inter_residual_cabac(cabac, ctx, mb_x, mb_y, no_sub_lt_8x8, frame, state)
}

#[inline]
fn min_non_neg(vals: [i8; 3]) -> i8 {
    let mut best = -1i8;
    for v in vals {
        if v >= 0 && (best < 0 || v < best) {
            best = v;
        }
    }
    best
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirectBlk {
    use_l0: bool,
    ref0: usize,
    mv0: [i16; 2],
    use_l1: bool,
    ref1: usize,
    mv1: [i16; 2],
}

#[inline]
fn col_b4_idx(
    state: &PictureState,
    bx: usize,
    by: usize,
    dx: usize,
    dy: usize,
    direct_8x8: bool,
) -> usize {
    let col_dx = if direct_8x8 { (dx / 2) * 3 } else { dx };
    let col_dy = if direct_8x8 { (dy / 2) * 3 } else { dy };
    state.b4_idx(bx + col_dx, by + col_dy)
}

#[allow(clippy::too_many_arguments)]
fn mc_ref_planes(
    rp: &h264r_decoder::dpb::DpbPicture,
    mv: [i16; 2],
    mb_x: usize,
    mb_y: usize,
    ox: usize,
    oy: usize,
    pw: usize,
    ph: usize,
    py: &mut [u8],
    pu: &mut [u8],
    pv: &mut [u8],
) {
    let (cw, ch, cox, coy) = (pw / 2, ph / 2, ox / 2, oy / 2);
    mc_luma(
        &rp.frame.y,
        rp.frame.y_stride(),
        rp.frame.coded_width,
        rp.frame.coded_height,
        (mb_x * 16 + ox) as i32 * 4 + i32::from(mv[0]),
        (mb_y * 16 + oy) as i32 * 4 + i32::from(mv[1]),
        pw,
        ph,
        py,
        pw,
    );
    mc_chroma(
        &rp.frame.u,
        rp.frame.c_stride(),
        rp.frame.coded_width / 2,
        rp.frame.coded_height / 2,
        (mb_x * 8 + cox) as i32 * 8 + i32::from(mv[0]),
        (mb_y * 8 + coy) as i32 * 8 + i32::from(mv[1]),
        cw,
        ch,
        pu,
        cw,
    );
    mc_chroma(
        &rp.frame.v,
        rp.frame.c_stride(),
        rp.frame.coded_width / 2,
        rp.frame.coded_height / 2,
        (mb_x * 8 + cox) as i32 * 8 + i32::from(mv[0]),
        (mb_y * 8 + coy) as i32 * 8 + i32::from(mv[1]),
        cw,
        ch,
        pv,
        cw,
    );
}

fn derive_and_mc_b_direct(
    ctx: &CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let &col_dpb_idx = ctx.ref_l1.first().ok_or(Error::InvalidState {
        operation: "derive_and_mc_b_direct",
        reason: "RefPicList1 is empty",
    })?;
    let col_pic = ctx.dpb.get(col_dpb_idx).ok_or(Error::InvalidState {
        operation: "derive_and_mc_b_direct",
        reason: "missing collocated L1 picture in DPB",
    })?;

    let bx = mb_x * 4;
    let by = mb_y * 4;
    let mut blocks = [DirectBlk {
        use_l0: false,
        ref0: 0,
        mv0: [0, 0],
        use_l1: false,
        ref1: 0,
        mv1: [0, 0],
    }; 16];

    if ctx.sh.direct_spatial_mv_pred_flag {
        // Spatial direct (ITU-T H.264 Clause 8.4.1.2.2).
        let a = b4_avail_a(state, bx, by, ctx.first_mb);
        let b = b4_avail_b(state, bx, by, ctx.first_mb);
        let c = b4_avail_c_or_d(state, bx, by, 4, ctx.first_mb);
        let ref_idx_l0 = min_non_neg([a, b, c].map(|o| o.map_or(-1, |i| state.ref_idx_l0[i])));
        let ref_idx_l1 = min_non_neg([a, b, c].map(|o| o.map_or(-1, |i| state.ref_idx_l1[i])));

        if ref_idx_l0 < 0 && ref_idx_l1 < 0 {
            let fallback = Some((([0, 0], PredictorRule::DirectZero), None));
            state.b_partition((mb_x, mb_y), [Some((0, [0, 0])); 2], [fallback; 2],
                MotionMethod::SpatialDirect { zero_fallback: true, col_zero: false },
                None, ctx.direct_8x8_inference_flag);
            return mc_b_partition(
                ctx,
                mb_x,
                mb_y,
                0,
                0,
                16,
                16,
                true,
                0,
                [0, 0],
                [0, 0],
                true,
                0,
                [0, 0],
                [0, 0],
                true,
                frame,
                state,
            );
        }

        let use_l0 = ref_idx_l0 >= 0;
        let use_l1 = ref_idx_l1 >= 0;
        let r0_i = ref_idx_l0.max(0) as usize;
        let r1_i = ref_idx_l1.max(0) as usize;
        let (mvp0, rule0) = if use_l0 {
            mvp_partition_list(
                state,
                &state.mv_l0,
                &state.ref_idx_l0,
                bx,
                by,
                4,
                ref_idx_l0,
                0,
                0,
                ctx.first_mb,
            )
        } else {
            ([0, 0], PredictorRule::NoNeighbors)
        };
        let (mvp1, rule1) = if use_l1 {
            mvp_partition_list(
                state,
                &state.mv_l1,
                &state.ref_idx_l1,
                bx,
                by,
                4,
                ref_idx_l1,
                0,
                0,
                ctx.first_mb,
            )
        } else {
            ([0, 0], PredictorRule::NoNeighbors)
        };
        let col_short_term = col_pic.ref_status == RefStatus::ShortTerm;

        for dy in 0..4usize {
            for dx in 0..4usize {
                let col_idx = col_b4_idx(state, bx, by, dx, dy, ctx.direct_8x8_inference_flag);
                let col_zero = if col_short_term {
                    let ri0 = col_pic.ref_idx_l0.get(col_idx).copied().unwrap_or(-1);
                    if ri0 >= 0 {
                        let mv = col_pic.mv_l0.get(col_idx).copied().unwrap_or([0, 0]);
                        ri0 == 0 && mv[0].abs() <= 1 && mv[1].abs() <= 1
                    } else {
                        let ri1 = col_pic.ref_idx_l1.get(col_idx).copied().unwrap_or(-1);
                        if ri1 >= 0 {
                            let mv = col_pic.mv_l1.get(col_idx).copied().unwrap_or([0, 0]);
                            ri1 == 0 && mv[0].abs() <= 1 && mv[1].abs() <= 1
                        } else {
                            false
                        }
                    }
                } else {
                    false
                };
                let mv0 = if !use_l0 || (ref_idx_l0 == 0 && col_zero) {
                    [0, 0]
                } else {
                    mvp0
                };
                let mv1 = if !use_l1 || (ref_idx_l1 == 0 && col_zero) {
                    [0, 0]
                } else {
                    mvp1
                };
                if state.probe.capture.contains(rect((bx + dx) * 4, (by + dy) * 4, 4, 4)) {
                    state.b_partition((mb_x, mb_y),
                        [use_l0.then_some((r0_i, mv0)), use_l1.then_some((r1_i, mv1))],
                        [use_l0.then_some(((mvp0, rule0), None)), use_l1.then_some(((mvp1, rule1), None))],
                        MotionMethod::SpatialDirect { zero_fallback: false, col_zero },
                        col_short_term.then_some((col_pic, col_idx, None)), ctx.direct_8x8_inference_flag);
                }
                blocks[dy * 4 + dx] = DirectBlk {
                    use_l0,
                    ref0: r0_i,
                    mv0,
                    use_l1,
                    ref1: r1_i,
                    mv1,
                };
            }
        }
    } else {
        // Temporal direct (ITU-T H.264 Clause 8.4.1.2.3).
        for dy in 0..4usize {
            for dx in 0..4usize {
                let col_idx = col_b4_idx(state, bx, by, dx, dy, ctx.direct_8x8_inference_flag);
                let (mv_col, ref_poc_col) =
                    if col_pic.ref_idx_l0.get(col_idx).copied().unwrap_or(-1) >= 0 {
                        (
                            col_pic.mv_l0.get(col_idx).copied().unwrap_or([0, 0]),
                            col_pic.ref_poc_l0.get(col_idx).copied().flatten(),
                        )
                    } else if col_pic.ref_idx_l1.get(col_idx).copied().unwrap_or(-1) >= 0 {
                        (
                            col_pic.mv_l1.get(col_idx).copied().unwrap_or([0, 0]),
                            col_pic.ref_poc_l1.get(col_idx).copied().flatten(),
                        )
                    } else {
                        ([0, 0], None)
                    };

                let mut scaling = None;
                let (r0_i, mv0, mv1) = if let Some(poc_col) = ref_poc_col {
                    let r0_i = ctx
                        .ref_l0
                        .iter()
                        .position(|&dpb_i| ctx.dpb.get(dpb_i).is_some_and(|p| p.poc == poc_col))
                        .unwrap_or(0);
                    let &dpb0 = ctx.ref_l0.get(r0_i).ok_or(Error::InvalidState {
                        operation: "derive_and_mc_b_direct",
                        reason: "RefPicList0 is empty",
                    })?;
                    let pic0 = ctx.dpb.get(dpb0).ok_or(Error::InvalidState {
                        operation: "derive_and_mc_b_direct",
                        reason: "missing L0 reference picture in DPB",
                    })?;
                    if pic0.ref_status != RefStatus::ShortTerm
                        || col_pic.ref_status != RefStatus::ShortTerm
                    {
                        (r0_i, mv_col, [0, 0])
                    } else {
                        let td = (col_pic.poc.saturating_sub(pic0.poc)).clamp(-128, 127);
                        if td == 0 {
                            (r0_i, mv_col, [0, 0])
                        } else {
                            let tb = (state.cur_poc.saturating_sub(pic0.poc)).clamp(-128, 127);
                            let tx = (16384 + (td.abs() >> 1)) / td;
                            let dist_scale = ((tb * tx + 32) >> 6).clamp(-1024, 1023);
                            scaling = Some(TemporalScale { td, tb, factor: dist_scale });
                            let mv0 = [
                                ((dist_scale * i32::from(mv_col[0]) + 128) >> 8) as i16,
                                ((dist_scale * i32::from(mv_col[1]) + 128) >> 8) as i16,
                            ];
                            let mv1 = [
                                mv0[0].wrapping_sub(mv_col[0]),
                                mv0[1].wrapping_sub(mv_col[1]),
                            ];
                            (r0_i, mv0, mv1)
                        }
                    }
                } else {
                    (0, [0, 0], [0, 0])
                };

                if state.probe.capture.contains(rect((bx + dx) * 4, (by + dy) * 4, 4, 4)) {
                    state.b_partition((mb_x, mb_y), [Some((r0_i, mv0)), Some((0, mv1))],
                        [None; 2], MotionMethod::TemporalDirect, Some((col_pic, col_idx, scaling)), ctx.direct_8x8_inference_flag);
                }
                blocks[dy * 4 + dx] = DirectBlk {
                    use_l0: true,
                    ref0: r0_i,
                    mv0,
                    use_l1: true,
                    ref1: 0,
                    mv1,
                };
            }
        }
    }

    let first = blocks[0];
    if blocks.iter().all(|&b| b == first) {
        return mc_b_partition(
            ctx,
            mb_x,
            mb_y,
            0,
            0,
            16,
            16,
            first.use_l0,
            first.ref0,
            first.mv0,
            [0, 0],
            first.use_l1,
            first.ref1,
            first.mv1,
            [0, 0],
            true,
            frame,
            state,
        );
    }

    for dy in 0..4usize {
        for dx in 0..4usize {
            let b = blocks[dy * 4 + dx];
            mc_b_partition(
                ctx,
                mb_x,
                mb_y,
                dx * 4,
                dy * 4,
                4,
                4,
                b.use_l0,
                b.ref0,
                b.mv0,
                [0, 0],
                b.use_l1,
                b.ref1,
                b.mv1,
                [0, 0],
                true,
                frame,
                state,
            )?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn mc_b_partition(
    ctx: &CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    ox: usize,
    oy: usize,
    pw: usize,
    ph: usize,
    use_l0: bool,
    ref0_i: usize,
    mv0: [i16; 2],
    mvd0: [i16; 2],
    use_l1: bool,
    ref1_i: usize,
    mv1: [i16; 2],
    mvd1: [i16; 2],
    is_direct: bool,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    if pw > 16 || ph > 16 || !pw.is_multiple_of(2) || !ph.is_multiple_of(2) {
        return Err(Error::InvalidState {
            operation: "mc_b_partition",
            reason: "invalid partition dimensions",
        });
    }

    let rp0 = if use_l0 {
        let dpb_idx = *ctx.ref_l0.get(ref0_i).ok_or(Error::InvalidValue {
            field: "ref_idx_l0",
            value: ref0_i as i64,
            reason: "out of RefPicList0 bounds",
        })?;
        Some(ctx.dpb.get(dpb_idx).ok_or(Error::InvalidState {
            operation: "mc_b_partition",
            reason: "missing L0 reference picture in DPB",
        })?)
    } else {
        None
    };

    let rp1 = if use_l1 {
        let dpb_idx = *ctx.ref_l1.get(ref1_i).ok_or(Error::InvalidValue {
            field: "ref_idx_l1",
            value: ref1_i as i64,
            reason: "out of RefPicList1 bounds",
        })?;
        Some(ctx.dpb.get(dpb_idx).ok_or(Error::InvalidState {
            operation: "mc_b_partition",
            reason: "missing L1 reference picture in DPB",
        })?)
    } else {
        None
    };

    let cw = pw / 2;
    let ch = ph / 2;
    let cox = ox / 2;
    let coy = oy / 2;

    let mut py0 = [0u8; 256];
    let mut pu0 = [0u8; 64];
    let mut pv0 = [0u8; 64];
    let mut py1 = [0u8; 256];
    let mut pu1 = [0u8; 64];
    let mut pv1 = [0u8; 64];

    if let Some(rp) = rp0 {
        mc_ref_planes(
            rp,
            mv0,
            mb_x,
            mb_y,
            ox,
            oy,
            pw,
            ph,
            &mut py0[..pw * ph],
            &mut pu0[..cw * ch],
            &mut pv0[..cw * ch],
        );
        state.probe.motion(
            [mb_x * 16 + ox, mb_y * 16 + oy, pw, ph], (0, ref0_i), mv0, &rp.frame,
            [&py0, &pu0, &pv0],
        );
    }
    if let Some(rp) = rp1 {
        mc_ref_planes(
            rp,
            mv1,
            mb_x,
            mb_y,
            ox,
            oy,
            pw,
            ph,
            &mut py1[..pw * ph],
            &mut pu1[..cw * ch],
            &mut pv1[..cw * ch],
        );
        state.probe.motion(
            [mb_x * 16 + ox, mb_y * 16 + oy, pw, ph], (1, ref1_i), mv1, &rp.frame,
            [&py1, &pu1, &pv1],
        );
    }

    let mut fy = [0u8; 256];
    let mut fu = [0u8; 64];
    let mut fv = [0u8; 64];
    combine_b_pred(
        ctx,
        rp0,
        rp1,
        ref0_i,
        ref1_i,
        pw,
        ph,
        &py0[..pw * ph],
        &pu0[..cw * ch],
        &pv0[..cw * ch],
        &py1[..pw * ph],
        &pu1[..cw * ch],
        &pv1[..cw * ch],
        &mut fy[..pw * ph],
        &mut fu[..cw * ch],
        &mut fv[..cw * ch],
    )?;

    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();
    for row in 0..ph {
        let off = (mb_y * 16 + oy + row) * y_stride + mb_x * 16 + ox;
        frame.y[off..off + pw].copy_from_slice(&fy[row * pw..row * pw + pw]);
    }
    for row in 0..ch {
        let off = (mb_y * 8 + coy + row) * c_stride + mb_x * 8 + cox;
        frame.u[off..off + cw].copy_from_slice(&fu[row * cw..row * cw + cw]);
        frame.v[off..off + cw].copy_from_slice(&fv[row * cw..row * cw + cw]);
    }

    let poc0 = rp0.map(|p| p.poc);
    let poc1 = rp1.map(|p| p.poc);
    for dy in (oy / 4)..((oy + ph) / 4) {
        for dx in (ox / 4)..((ox + pw) / 4) {
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            state.mv_l0[idx] = if use_l0 { mv0 } else { [0, 0] };
            state.mvd_l0[idx] = if use_l0 && !is_direct { mvd0 } else { [0, 0] };
            state.ref_idx_l0[idx] = if use_l0 { ref0_i as i8 } else { -1 };
            state.ref_poc_l0[idx] = poc0;
            state.mv_l1[idx] = if use_l1 { mv1 } else { [0, 0] };
            state.mvd_l1[idx] = if use_l1 && !is_direct { mvd1 } else { [0, 0] };
            state.ref_idx_l1[idx] = if use_l1 { ref1_i as i8 } else { -1 };
            state.ref_poc_l1[idx] = poc1;
            state.b4_is_direct[idx] = is_direct;
            state.deblock_info[idx] = BlockDeblockInfo {
                is_intra: false,
                has_nz_coeff: false,
                ref_poc: [poc0, poc1],
                mv: [
                    if use_l0 { mv0 } else { [0, 0] },
                    if use_l1 { mv1 } else { [0, 0] },
                ],
            };
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn combine_b_pred(
    ctx: &CabacSliceCtx<'_>,
    rp0: Option<&h264r_decoder::dpb::DpbPicture>,
    rp1: Option<&h264r_decoder::dpb::DpbPicture>,
    ref0_i: usize,
    ref1_i: usize,
    pw: usize,
    ph: usize,
    py0: &[u8],
    pu0: &[u8],
    pv0: &[u8],
    py1: &[u8],
    pu1: &[u8],
    pv1: &[u8],
    fy: &mut [u8],
    fu: &mut [u8],
    fv: &mut [u8],
) -> Result<()> {
    let cw = pw / 2;
    let ch = ph / 2;
    match (rp0, rp1) {
        (Some(p0), Some(p1)) => match ctx.pps.weighted_bipred_idc {
            1 => {
                let pwt = ctx
                    .sh
                    .pred_weight_table
                    .as_ref()
                    .ok_or(Error::InvalidState {
                        operation: "combine_b_pred",
                        reason: "missing pred_weight_table for explicit bipred",
                    })?;
                let &(w0y, w0u, w0v) = pwt.l0.get(ref0_i).ok_or(Error::InvalidValue {
                    field: "ref_idx_l0",
                    value: ref0_i as i64,
                    reason: "out of pred_weight_table L0 bounds",
                })?;
                let &(w1y, w1u, w1v) = pwt.l1.get(ref1_i).ok_or(Error::InvalidValue {
                    field: "ref_idx_l1",
                    value: ref1_i as i64,
                    reason: "out of pred_weight_table L1 bounds",
                })?;
                apply_bi_weight(py0, pw, py1, pw, pw, ph, pwt.luma_log2_wd, w0y, w1y, fy, pw);
                apply_bi_weight(
                    pu0,
                    cw,
                    pu1,
                    cw,
                    cw,
                    ch,
                    pwt.chroma_log2_wd,
                    w0u,
                    w1u,
                    fu,
                    cw,
                );
                apply_bi_weight(
                    pv0,
                    cw,
                    pv1,
                    cw,
                    cw,
                    ch,
                    pwt.chroma_log2_wd,
                    w0v,
                    w1v,
                    fv,
                    cw,
                );
            }
            2 if p0.ref_status == RefStatus::ShortTerm && p1.ref_status == RefStatus::ShortTerm => {
                let (w0, w1) = implicit_weights(ctx.cur_poc, p0.poc, p1.poc);
                apply_bi_weight(py0, pw, py1, pw, pw, ph, 5, w0, w1, fy, pw);
                apply_bi_weight(pu0, cw, pu1, cw, cw, ch, 5, w0, w1, fu, cw);
                apply_bi_weight(pv0, cw, pv1, cw, cw, ch, 5, w0, w1, fv, cw);
            }
            _ => {
                avg_pred(py0, pw, py1, pw, pw, ph, fy, pw);
                avg_pred(pu0, cw, pu1, cw, cw, ch, fu, cw);
                avg_pred(pv0, cw, pv1, cw, cw, ch, fv, cw);
            }
        },
        (Some(_), None) => apply_uni_or_copy(ctx, true, ref0_i, pw, ph, py0, pu0, pv0, fy, fu, fv)?,
        (None, Some(_)) => {
            apply_uni_or_copy(ctx, false, ref1_i, pw, ph, py1, pu1, pv1, fy, fu, fv)?
        }
        (None, None) => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_uni_or_copy(
    ctx: &CabacSliceCtx<'_>,
    is_l0: bool,
    ref_i: usize,
    pw: usize,
    ph: usize,
    py: &[u8],
    pu: &[u8],
    pv: &[u8],
    fy: &mut [u8],
    fu: &mut [u8],
    fv: &mut [u8],
) -> Result<()> {
    let cw = pw / 2;
    let ch = ph / 2;
    if ctx.pps.weighted_bipred_idc == 1
        && let Some(ref pwt) = ctx.sh.pred_weight_table
    {
        let (list, field, reason) = if is_l0 {
            (&pwt.l0, "ref_idx_l0", "out of pred_weight_table L0 bounds")
        } else {
            (&pwt.l1, "ref_idx_l1", "out of pred_weight_table L1 bounds")
        };
        let &(wy, wu, wv) = list.get(ref_i).ok_or(Error::InvalidValue {
            field,
            value: ref_i as i64,
            reason,
        })?;
        apply_uni_weight(py, pw, pw, ph, pwt.luma_log2_wd, wy, fy, pw);
        apply_uni_weight(pu, cw, cw, ch, pwt.chroma_log2_wd, wu, fu, cw);
        apply_uni_weight(pv, cw, cw, ch, pwt.chroma_log2_wd, wv, fv, cw);
    } else {
        fy.copy_from_slice(py);
        fu.copy_from_slice(pu);
        fv.copy_from_slice(pv);
    }
    Ok(())
}
