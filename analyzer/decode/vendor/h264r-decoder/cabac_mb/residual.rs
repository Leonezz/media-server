// Adapted from h264r-decoder 0.1.0 (ml-rust), src/cabac_mb/residual.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
use h264r_common::error::{Error, Result};
use h264r_common::frame::FrameBuf;
use h264r_common::tables::cabac::{LAST_8X8_CTX, SIG_8X8_CTX};
use h264r_common::tables::scan::{BLOCK_4X4_XY, ZIGZAG_4X4, ZIGZAG_8X8};
use h264r_common::transform::dct4::{add_residual_4x4, inverse_4x4};
use h264r_common::transform::dct8::{add_residual_8x8, inverse_8x8};
use h264r_common::transform::quant::{dequant_4x4, dequant_8x8};

use h264r_decoder::cabac::CabacDecoder;
use crate::avc::trace::mb::{PictureState, recon_chroma_from_coeffs};

use super::{CabacSliceCtx, mb_avail_a, mb_avail_b, mb_ctx_inc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BlockCat {
    LumaDc16x16 = 0,
    LumaAc16x16 = 1,
    Luma4x4 = 2,
    ChromaDc = 3,
    ChromaAc = 4,
    Luma8x8 = 5,
}

pub(super) fn decode_cbp_cabac(
    cabac: &mut CabacDecoder<'_>,
    state: &mut PictureState,
    mb_x: usize,
    mb_y: usize,
    first_mb: usize,
) -> Result<(u8, u8)> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    let avail_a = mb_avail_a(mb_x, mb_addr, first_mb);
    let avail_b = mb_avail_b(mb_y, state.mb_w, mb_addr, first_mb);

    let mut cbp_luma = 0u8;
    for blk8 in 0..4usize {
        let ca = usize::from(if (blk8 & 1) != 0 {
            (cbp_luma & (1 << (blk8 - 1))) == 0
        } else {
            avail_a.is_some_and(|a| {
                !state.mb_is_pcm[a]
                    && (state.mb_skip[a] || (state.mb_cbp[a] & (1 << (blk8 + 1))) == 0)
            })
        });
        let cb = usize::from(if blk8 >= 2 {
            (cbp_luma & (1 << (blk8 - 2))) == 0
        } else {
            avail_b.is_some_and(|b| {
                !state.mb_is_pcm[b]
                    && (state.mb_skip[b] || (state.mb_cbp[b] & (1 << (blk8 + 2))) == 0)
            })
        });
        if cabac.decode_decision(73 + ca + 2 * cb)? != 0 {
            cbp_luma |= 1 << blk8;
        }
    }

    let c_avail = |n: Option<usize>, th: u8| -> usize {
        usize::from(n.is_some_and(|m| !state.mb_skip[m] && (state.mb_cbp[m] >> 4) >= th))
    };
    let cbp_chroma =
        if cabac.decode_decision(77 + c_avail(avail_a, 1) + 2 * c_avail(avail_b, 1))? == 0 {
            0
        } else {
            1 + cabac.decode_decision(81 + c_avail(avail_a, 2) + 2 * c_avail(avail_b, 2))?
        };
    state.mb_cbp[mb_addr] = (cbp_chroma << 4) | cbp_luma;
    Ok((cbp_luma, cbp_chroma))
}

pub(super) fn decode_qp_if_coded(
    cabac: &mut CabacDecoder<'_>,
    state: &mut PictureState,
    ctx: &mut CabacSliceCtx<'_>,
    mb_addr: usize,
    coded: bool,
) -> Result<()> {
    if !coded {
        state.prev_qp_delta_nz = false;
        state.mb_qp[mb_addr] = ctx.cur_qp;
        return Ok(());
    }
    let code = cabac.decode_unary(64, "mb_qp_delta", |bin| {
        60 + match bin {
            0 => usize::from(state.prev_qp_delta_nz),
            1 => 2,
            _ => 3,
        }
    })?;
    let delta = if code == 0 {
        0
    } else if (code & 1) == 1 {
        code.div_ceil(2) as i32
    } else {
        -((code / 2) as i32)
    };
    if !(-26..=25).contains(&delta) {
        return Err(Error::InvalidValue {
            field: "mb_qp_delta",
            value: i64::from(delta),
            reason: "must be in -26..=25",
        });
    }
    state.prev_qp_delta_nz = delta != 0;
    ctx.cur_qp = (i32::from(ctx.cur_qp) + delta).rem_euclid(52) as u8;
    state.mb_qp[mb_addr] = ctx.cur_qp;
    Ok(())
}

fn cbf_cond(
    avail: Option<usize>,
    same_mb: bool,
    val: bool,
    state: &PictureState,
    con: bool,
    is_intra: bool,
) -> usize {
    if same_mb {
        return usize::from(val);
    }
    match avail {
        None => usize::from(is_intra),
        Some(n) if state.mb_skip[n] => 0,
        Some(n) if is_intra && con && !state.mb_is_intra[n] => 0,
        Some(n) if state.mb_is_pcm[n] => 1,
        Some(_) => usize::from(val),
    }
}

fn cbf_ctx_inc(
    state: &PictureState,
    ctx: &CabacSliceCtx<'_>,
    cat: BlockCat,
    bx: usize,
    by: usize,
    is_cr: bool,
    is_intra: bool,
) -> usize {
    let (mb_x, mb_y) = match cat {
        BlockCat::ChromaDc | BlockCat::ChromaAc => (bx / 2, by / 2),
        _ => (bx / 4, by / 4),
    };
    let mb_addr = mb_y * state.mb_w + mb_x;
    let avail_a = mb_avail_a(mb_x, mb_addr, ctx.first_mb);
    let avail_b = mb_avail_b(mb_y, state.mb_w, mb_addr, ctx.first_mb);
    let con = ctx.pps.constrained_intra_pred_flag;

    match cat {
        BlockCat::LumaDc16x16 => {
            let dc =
                |n: usize| state.mb_is_intra[n] && !state.mb_is_i_nxn[n] && state.cbf_luma_dc[n];
            cbf_cond(
                avail_a,
                false,
                avail_a.is_some_and(dc),
                state,
                con,
                is_intra,
            ) + 2 * cbf_cond(
                avail_b,
                false,
                avail_b.is_some_and(dc),
                state,
                con,
                is_intra,
            )
        }
        BlockCat::ChromaDc => {
            let arr = if is_cr {
                &state.cbf_cr_dc
            } else {
                &state.cbf_cb_dc
            };
            let (va, vb) = (
                avail_a.is_some_and(|n| arr[n]),
                avail_b.is_some_and(|n| arr[n]),
            );
            cbf_cond(avail_a, false, va, state, con, is_intra)
                + 2 * cbf_cond(avail_b, false, vb, state, con, is_intra)
        }
        BlockCat::LumaAc16x16 | BlockCat::Luma4x4 => {
            let na = bx > 0 && state.cbf_luma_ac[state.b4_idx(bx - 1, by)];
            let nb = by > 0 && state.cbf_luma_ac[state.b4_idx(bx, by - 1)];
            cbf_cond(avail_a, (bx & 3) != 0, na, state, con, is_intra)
                + 2 * cbf_cond(avail_b, (by & 3) != 0, nb, state, con, is_intra)
        }
        BlockCat::ChromaAc => {
            let arr = if is_cr {
                &state.cbf_cr_ac
            } else {
                &state.cbf_cb_ac
            };
            let na = bx > 0 && arr[state.bc_idx(bx - 1, by)];
            let nb = by > 0 && arr[state.bc_idx(bx, by - 1)];
            cbf_cond(avail_a, (bx & 1) != 0, na, state, con, is_intra)
                + 2 * cbf_cond(avail_b, (by & 1) != 0, nb, state, con, is_intra)
        }
        BlockCat::Luma8x8 => 0,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_cabac_block(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    ctx: &CabacSliceCtx<'_>,
    cat: BlockCat,
    bx: usize,
    by: usize,
    is_cr: bool,
    is_intra: bool,
    coeffs: &mut [i32],
) -> Result<(bool, u8)> {
    let (sig_base, last_base, level_base, max_coeffs) = match cat {
        BlockCat::LumaDc16x16 => (105usize, 166usize, 227usize, 16usize),
        BlockCat::LumaAc16x16 => (120, 181, 237, 15),
        BlockCat::Luma4x4 => (134, 195, 247, 16),
        BlockCat::ChromaDc => (149, 210, 257, 4),
        BlockCat::ChromaAc => (152, 213, 266, 15),
        BlockCat::Luma8x8 => (402, 417, 426, 64),
    };
    coeffs[..max_coeffs].fill(0);

    if cat != BlockCat::Luma8x8 {
        let inc = cbf_ctx_inc(state, ctx, cat, bx, by, is_cr, is_intra);
        if cabac.decode_decision(85 + (cat as usize) * 4 + inc)? == 0 {
            return Ok((false, 0));
        }
    }

    let is_8x8 = cat == BlockCat::Luma8x8;
    let mut sig_pos = [0usize; 64];
    let mut sig_count = 0usize;
    let mut saw_last = false;
    for i in 0..(max_coeffs - 1) {
        let sig_ctx = sig_base + if is_8x8 { SIG_8X8_CTX[i] } else { i };
        if cabac.decode_decision(sig_ctx)? != 0 {
            sig_pos[sig_count] = i;
            sig_count += 1;
            let last_ctx = last_base + if is_8x8 { LAST_8X8_CTX[i] } else { i };
            if cabac.decode_decision(last_ctx)? != 0 {
                saw_last = true;
                break;
            }
        }
    }
    if !saw_last {
        sig_pos[sig_count] = max_coeffs - 1;
        sig_count += 1;
    }

    let (mut num_eq1, mut num_gt1) = (0u32, 0u32);
    let max_gt1_ctx = if cat == BlockCat::ChromaDc {
        3u32
    } else {
        4u32
    };
    for &pos in sig_pos[..sig_count].iter().rev() {
        let ctx_bin0 = level_base
            + if num_gt1 != 0 {
                0
            } else {
                (1 + num_eq1).min(4) as usize
            };
        let ctx_gt0 = level_base + 5 + num_gt1.min(max_gt1_ctx) as usize;
        let abs_m1 = cabac.decode_ueg3(ctx_bin0, ctx_gt0)?;
        let sign = cabac.decode_bypass();
        let abs_val = abs_m1
            .checked_add(1)
            .and_then(|v| i32::try_from(v).ok())
            .ok_or(Error::InvalidValue {
                field: "coeff_abs_level_minus1",
                value: i64::from(abs_m1),
                reason: "coefficient out of i32 range",
            })?;
        coeffs[pos] = if sign != 0 { -abs_val } else { abs_val };
        if abs_m1 == 0 {
            num_eq1 += 1;
        } else {
            num_gt1 += 1;
        }
    }
    Ok((true, sig_count as u8))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_4x4_residual(
    state: &mut PictureState,
    frame: &mut FrameBuf,
    px: usize,
    py: usize,
    scan: &[i32],
    dc_override: Option<i32>,
    qp: u8,
    scale: &[u8; 16],
    scan_offset: usize,
) {
    let mut raster = [0i32; 16];
    for (k, &v) in scan.iter().enumerate() {
        raster[usize::from(ZIGZAG_4X4[k + scan_offset])] = v;
    }
    let mut dq = dequant_4x4(&raster, qp, scale);
    if let Some(dc) = dc_override {
        dq[0] = dc;
    }
    let res = inverse_4x4(&dq);
    let y_stride = frame.y_stride();
    state.probe.residual(frame, 0, (px, py), qp, [&raster, &dq], &res);
    add_residual_4x4(&mut frame.y[py * y_stride + px..], y_stride, &res);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_luma_8x8_block(
    cabac: &mut CabacDecoder<'_>,
    ctx: &CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    blk8: usize,
    coded: bool,
    is_intra: bool,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let (ox, oy) = ((blk8 & 1) * 8, (blk8 >> 1) * 8);
    let mut has_nz = false;
    if coded {
        let mut scan8 = [0i32; 64];
        let (_, tc) = decode_cabac_block(
            cabac,
            state,
            ctx,
            BlockCat::Luma8x8,
            mb_x * 4 + ox / 4,
            mb_y * 4 + oy / 4,
            false,
            is_intra,
            &mut scan8,
        )?;
        has_nz = tc > 0;
        if has_nz {
            let mut coeffs8 = [0i32; 64];
            for (k, &v) in scan8.iter().enumerate() {
                coeffs8[usize::from(ZIGZAG_8X8[k])] = v;
            }
            let scale = &ctx.scaling.scaling_8x8[usize::from(!is_intra)];
            let dq = dequant_8x8(&coeffs8, ctx.cur_qp, scale);
            let res = inverse_8x8(&dq);
            let y_stride = frame.y_stride();
            let off = (mb_y * 16 + oy) * y_stride + mb_x * 16 + ox;
            state.probe.residual(frame, 0, (mb_x * 16 + ox, mb_y * 16 + oy), ctx.cur_qp, [&coeffs8, &dq], &res);
            add_residual_8x8(&mut frame.y[off..], y_stride, &res);
        }
    }
    if !has_nz {
        state.probe.uncoded(0, mb_x * 16 + ox, mb_y * 16 + oy, 8);
    }
    for dy in 0..2 {
        for dx in 0..2 {
            let idx = state.b4_idx(mb_x * 4 + ox / 4 + dx, mb_y * 4 + oy / 4 + dy);
            state.cbf_luma_ac[idx] = coded;
            state.nz_luma[idx] = u8::from(has_nz);
            state.deblock_info[idx].has_nz_coeff = has_nz;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_luma_4x4_block(
    cabac: &mut CabacDecoder<'_>,
    ctx: &CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    ox: u8,
    oy: u8,
    coded: bool,
    is_intra: bool,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let (bx, by) = (
        mb_x * 4 + usize::from(ox / 4),
        mb_y * 4 + usize::from(oy / 4),
    );
    let idx = state.b4_idx(bx, by);
    if !coded {
        if is_intra || state.mb_cbp[mb_y * state.mb_w + mb_x] & 15 != 0 {
            state.probe.uncoded(0, bx * 4, by * 4, 4);
        }
        state.cbf_luma_ac[idx] = false;
        state.nz_luma[idx] = 0;
        state.deblock_info[idx].has_nz_coeff = false;
        return Ok(());
    }
    let mut scan_c = [0i32; 16];
    let (cbf, tc) = decode_cabac_block(
        cabac,
        state,
        ctx,
        BlockCat::Luma4x4,
        bx,
        by,
        false,
        is_intra,
        &mut scan_c,
    )?;
    state.cbf_luma_ac[idx] = cbf;
    state.nz_luma[idx] = tc;
    state.deblock_info[idx].has_nz_coeff = tc > 0;
    if tc > 0 {
        let scale = &ctx.scaling.scaling_4x4[if is_intra { 0 } else { 3 }];
        apply_4x4_residual(
            state,
            frame,
            mb_x * 16 + usize::from(ox),
            mb_y * 16 + usize::from(oy),
            &scan_c,
            None,
            ctx.cur_qp,
            scale,
            0,
        );
    } else {
        state.probe.uncoded(0, bx * 4, by * 4, 4);
    }
    Ok(())
}

pub(super) fn decode_use_8x8(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    mb_x: usize,
    mb_y: usize,
    first_mb: usize,
) -> Result<bool> {
    let inc = mb_ctx_inc(state, mb_x, mb_y, first_mb, |n| state.mb_transform_8x8[n]);
    Ok(cabac.decode_decision(399 + inc)? != 0)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_chroma_residual_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    cbp_chroma: u8,
    is_intra: bool,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    if cbp_chroma == 0 {
        state.probe.uncoded_chroma(mb_x, mb_y);
        state.cbf_cb_dc[mb_addr] = false;
        state.cbf_cr_dc[mb_addr] = false;
        for blk in 0..4usize {
            let bc = state.bc_idx(mb_x * 2 + (blk & 1), mb_y * 2 + (blk >> 1));
            state.nz_cb[bc] = 0;
            state.nz_cr[bc] = 0;
            state.cbf_cb_ac[bc] = false;
            state.cbf_cr_ac[bc] = false;
        }
        return Ok(());
    }

    let (mut dc_u, mut dc_v) = ([0i32; 4], [0i32; 4]);
    state.cbf_cb_dc[mb_addr] = decode_cabac_block(
        cabac,
        state,
        ctx,
        BlockCat::ChromaDc,
        mb_x * 2,
        mb_y * 2,
        false,
        is_intra,
        &mut dc_u,
    )?
    .0;
    state.cbf_cr_dc[mb_addr] = decode_cabac_block(
        cabac,
        state,
        ctx,
        BlockCat::ChromaDc,
        mb_x * 2,
        mb_y * 2,
        true,
        is_intra,
        &mut dc_v,
    )?
    .0;

    let (mut ac_u, mut ac_v) = ([[0i32; 16]; 4], [[0i32; 16]; 4]);
    let (mut tc_u, mut tc_v) = ([0u8; 4], [0u8; 4]);
    for is_cr in [false, true] {
        for blk in 0..4usize {
            let (bx, by) = (mb_x * 2 + (blk & 1), mb_y * 2 + (blk >> 1));
            let bc = state.bc_idx(bx, by);
            let mut cbf = false;
            if cbp_chroma == 2 {
                let mut ac = [0i32; 15];
                let (c, tc) = decode_cabac_block(
                    cabac,
                    state,
                    ctx,
                    BlockCat::ChromaAc,
                    bx,
                    by,
                    is_cr,
                    is_intra,
                    &mut ac,
                )?;
                cbf = c;
                let (dst_ac, dst_tc) = if is_cr {
                    (&mut ac_v[blk], &mut tc_v[blk])
                } else {
                    (&mut ac_u[blk], &mut tc_u[blk])
                };
                *dst_tc = tc;
                for (k, &v) in ac.iter().enumerate() {
                    dst_ac[usize::from(ZIGZAG_4X4[k + 1])] = v;
                }
            }
            if is_cr {
                state.cbf_cr_ac[bc] = cbf;
            } else {
                state.cbf_cb_ac[bc] = cbf;
            }
        }
    }

    recon_chroma_from_coeffs(
        ctx.pps,
        ctx.scaling,
        mb_x,
        mb_y,
        ctx.cur_qp,
        is_intra,
        &dc_u,
        &dc_v,
        &ac_u,
        &ac_v,
        &tc_u,
        &tc_v,
        frame,
        state,
    );
    Ok(())
}

pub(crate) fn decode_inter_residual_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    no_sub_lt_8x8: bool,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    let (cbp_luma, cbp_chroma) = decode_cbp_cabac(cabac, state, mb_x, mb_y, ctx.first_mb)?;
    // With no coded inter luma the decoder visits 4×4 context cells but
    // never decodes a transform size. Retain the whole macroblock.
    if cbp_luma == 0 {
        state.probe.uncoded(0, mb_x * 16, mb_y * 16, 16);
    }
    let use_8x8 = ctx.pps.transform_8x8_mode_flag
        && no_sub_lt_8x8
        && cbp_luma != 0
        && decode_use_8x8(cabac, state, mb_x, mb_y, ctx.first_mb)?;
    state.mb_transform_8x8[mb_addr] = use_8x8;
    decode_qp_if_coded(cabac, state, ctx, mb_addr, cbp_luma != 0 || cbp_chroma != 0)?;

    if use_8x8 {
        for blk8 in 0..4usize {
            decode_luma_8x8_block(
                cabac,
                ctx,
                mb_x,
                mb_y,
                blk8,
                (cbp_luma & (1 << blk8)) != 0,
                false,
                frame,
                state,
            )?;
        }
    } else {
        for (blk_idx, &(ox, oy)) in BLOCK_4X4_XY.iter().enumerate() {
            decode_luma_4x4_block(
                cabac,
                ctx,
                mb_x,
                mb_y,
                ox,
                oy,
                (cbp_luma & (1 << (blk_idx / 4))) != 0,
                false,
                frame,
                state,
            )?;
        }
    }

    decode_chroma_residual_cabac(cabac, ctx, mb_x, mb_y, cbp_chroma, false, frame, state)
}
