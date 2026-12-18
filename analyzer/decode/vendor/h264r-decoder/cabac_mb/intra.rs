// Adapted from h264r-decoder 0.1.0 (ml-rust), src/cabac_mb/intra.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
use h264r_common::error::{Error, Result};
use h264r_common::frame::FrameBuf;
use h264r_common::intra::pred4::predict_4x4;
use h264r_common::intra::pred8::predict_8x8;
use h264r_common::intra::pred16::predict_16x16;
use h264r_common::intra::{Intra4x4Mode, Intra16x16Mode, IntraChromaMode};
use h264r_common::tables::scan::{BLOCK_4X4_XY, ZIGZAG_4X4};
use h264r_common::transform::hadamard::inverse_hadamard_4x4;
use h264r_common::transform::quant::dequant_luma_dc_4x4;

use h264r_decoder::cabac::CabacDecoder;
use crate::avc::trace::mb::{
    PictureState, gather_intra_4x4_ref, gather_intra_8x8_ref, gather_intra_16x16_ref,
    write_intra_chroma_pred,
};

use super::residual::{
    BlockCat, apply_4x4_residual, decode_cabac_block, decode_cbp_cabac,
    decode_chroma_residual_cabac, decode_luma_4x4_block, decode_luma_8x8_block, decode_qp_if_coded,
    decode_use_8x8,
};
use super::{CabacSliceCtx, b4_avail_a, b4_avail_b, decode_i16x16_suffix, mb_ctx_inc};

pub(super) fn decode_i_mb_type_cabac(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    mb_x: usize,
    mb_y: usize,
    first_mb: usize,
) -> Result<u32> {
    let inc = mb_ctx_inc(state, mb_x, mb_y, first_mb, |n| !state.mb_is_i_nxn[n]);
    if cabac.decode_decision(3 + inc)? == 0 {
        return Ok(0);
    }
    if cabac.decode_terminate() != 0 {
        return Ok(25);
    }
    decode_i16x16_suffix(cabac, 6, 7, 8, 9, 10)
}

fn decode_intra_chroma_pred_mode(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    mb_x: usize,
    mb_y: usize,
    first_mb: usize,
) -> Result<IntraChromaMode> {
    let inc = mb_ctx_inc(state, mb_x, mb_y, first_mb, |n| {
        state.mb_is_intra[n] && !state.mb_is_pcm[n] && state.intra_chroma_mode[n] != 0
    });
    let mode_u32 = cabac.decode_tu(3, |bin| if bin == 0 { 64 + inc } else { 67 })?;
    IntraChromaMode::from_u8(mode_u32 as u8).ok_or(Error::InvalidValue {
        field: "intra_chroma_pred_mode",
        value: i64::from(mode_u32),
        reason: "must be in 0..=3",
    })
}

fn most_probable_mode_slice(
    state: &PictureState,
    ctx: &CabacSliceCtx<'_>,
    bx: usize,
    by: usize,
) -> u8 {
    let Some(a) = b4_avail_a(state, bx, by, ctx.first_mb) else {
        return 2;
    };
    let Some(b) = b4_avail_b(state, bx, by, ctx.first_mb) else {
        return 2;
    };
    if ctx.pps.constrained_intra_pred_flag {
        let ma = (by / 4) * state.mb_w + (bx - 1) / 4;
        let mb = (by - 1) / 4 * state.mb_w + bx / 4;
        if !state.mb_is_intra[ma] || !state.mb_is_intra[mb] {
            return 2;
        }
    }
    state.intra_4x4_mode[a].min(state.intra_4x4_mode[b])
}

fn decode_intra_nxn_mode(
    cabac: &mut CabacDecoder<'_>,
    state: &PictureState,
    ctx: &CabacSliceCtx<'_>,
    bx: usize,
    by: usize,
) -> Result<(u8, u8)> {
    let pred = most_probable_mode_slice(state, ctx, bx, by);
    if cabac.decode_decision(68)? != 0 {
        Ok((pred, pred))
    } else {
        let rem = cabac.decode_fl(3, 69)? as u8;
        Ok((if rem < pred { rem } else { rem + 1 }, pred))
    }
}

fn mark_intra_4x4_blocks(state: &mut PictureState, mb_x: usize, mb_y: usize) {
    for dy in 0..4 {
        for dx in 0..4 {
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            state.deblock_info[idx].is_intra = true;
            state.deblock_info[idx].ref_poc = [None, None];
            state.deblock_info[idx].mv = [[0, 0], [0, 0]];
            state.ref_idx_l0[idx] = -1;
            state.ref_poc_l0[idx] = None;
            state.mv_l0[idx] = [0, 0];
            state.mvd_l0[idx] = [0, 0];
            state.ref_idx_l1[idx] = -1;
            state.ref_poc_l1[idx] = None;
            state.mv_l1[idx] = [0, 0];
            state.mvd_l1[idx] = [0, 0];
            state.b4_is_direct[idx] = false;
        }
    }
}

fn copy_luma_block(dst: &mut FrameBuf, px: usize, py: usize, w: usize, src: &[u8]) {
    let y_stride = dst.y_stride();
    for (row, chunk) in src.chunks_exact(w).enumerate() {
        let off = (py + row) * y_stride + px;
        dst.y[off..off + w].copy_from_slice(chunk);
    }
}

fn decode_i_pcm_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    let raw = cabac.read_pcm_bytes(384, "pcm_samples")?;
    copy_luma_block(frame, mb_x * 16, mb_y * 16, 16, &raw[..256]);
    let c_stride = frame.c_stride();
    for row in 0..8 {
        let off = (mb_y * 8 + row) * c_stride + mb_x * 8;
        frame.u[off..off + 8].copy_from_slice(&raw[256 + row * 8..256 + row * 8 + 8]);
        frame.v[off..off + 8].copy_from_slice(&raw[320 + row * 8..320 + row * 8 + 8]);
    }

    ctx.cur_qp = 0;
    state.mb_qp[mb_addr] = 0;
    state.mb_is_intra[mb_addr] = true;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_is_pcm[mb_addr] = true;
    state.mb_transform_8x8[mb_addr] = false;
    state.mb_skip[mb_addr] = false;
    state.mb_is_direct[mb_addr] = false;
    state.mb_cbp[mb_addr] = 0x2F;
    state.cbf_luma_dc[mb_addr] = true;
    state.cbf_cb_dc[mb_addr] = true;
    state.cbf_cr_dc[mb_addr] = true;
    state.prev_qp_delta_nz = false;
    mark_intra_4x4_blocks(state, mb_x, mb_y);

    for dy in 0..4 {
        for dx in 0..4 {
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            state.nz_luma[idx] = 16;
            state.cbf_luma_ac[idx] = true;
            state.intra_4x4_mode[idx] = 2;
            state.deblock_info[idx].has_nz_coeff = false;
        }
    }
    for dy in 0..2 {
        for dx in 0..2 {
            let bc = state.bc_idx(mb_x * 2 + dx, mb_y * 2 + dy);
            state.nz_cb[bc] = 16;
            state.nz_cr[bc] = 16;
            state.cbf_cb_ac[bc] = true;
            state.cbf_cr_ac[bc] = true;
        }
    }
    cabac.reinit_after_pcm()
}

pub(crate) fn decode_i_mb_body(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    mb_type: u32,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    if mb_type == 25 {
        state.probe.pcm(mb_x, mb_y);
        return decode_i_pcm_cabac(cabac, ctx, mb_x, mb_y, frame, state);
    }
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_is_intra[mb_addr] = true;
    state.mb_is_pcm[mb_addr] = false;
    state.mb_skip[mb_addr] = false;
    state.mb_is_direct[mb_addr] = false;
    if mb_type == 0 {
        decode_i_nxn_cabac(cabac, ctx, mb_x, mb_y, frame, state)?;
    } else {
        decode_i_16x16_cabac(cabac, ctx, mb_x, mb_y, mb_type, frame, state)?;
    }
    mark_intra_4x4_blocks(state, mb_x, mb_y);
    Ok(())
}

fn decode_i_nxn_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_is_i_nxn[mb_addr] = true;
    state.cbf_luma_dc[mb_addr] = false;

    let use_8x8 =
        ctx.pps.transform_8x8_mode_flag && decode_use_8x8(cabac, state, mb_x, mb_y, ctx.first_mb)?;
    state.mb_transform_8x8[mb_addr] = use_8x8;

    let (mut modes_4x4, mut modes_8x8) = ([2u8; 16], [2u8; 4]);
    if use_8x8 {
        for (blk8, mode_slot) in modes_8x8.iter_mut().enumerate() {
            let (bx, by) = (mb_x * 4 + (blk8 & 1) * 2, mb_y * 4 + (blk8 >> 1) * 2);
            let (mode, pred) = decode_intra_nxn_mode(cabac, state, ctx, bx, by)?;
            state.probe.intra(bx * 4, by * 4, 8, blk8, mode, Some(pred));
            *mode_slot = mode;
            for dy in 0..2 {
                for dx in 0..2 {
                    let idx = state.b4_idx(bx + dx, by + dy);
                    state.intra_4x4_mode[idx] = mode;
                }
            }
        }
    } else {
        for (blk_idx, &(ox, oy)) in BLOCK_4X4_XY.iter().enumerate() {
            let (bx, by) = (
                mb_x * 4 + usize::from(ox / 4),
                mb_y * 4 + usize::from(oy / 4),
            );
            let (mode, pred) = decode_intra_nxn_mode(cabac, state, ctx, bx, by)?;
            state.probe.intra(bx * 4, by * 4, 4, blk_idx, mode, Some(pred));
            modes_4x4[blk_idx] = mode;
            let idx = state.b4_idx(bx, by);
            state.intra_4x4_mode[idx] = mode;
        }
    }

    let chroma_mode = decode_intra_chroma_pred_mode(cabac, state, mb_x, mb_y, ctx.first_mb)?;
    state.intra_chroma_mode[mb_addr] = chroma_mode as u8;
    let (cbp_luma, cbp_chroma) = decode_cbp_cabac(cabac, state, mb_x, mb_y, ctx.first_mb)?;
    decode_qp_if_coded(cabac, state, ctx, mb_addr, cbp_luma != 0 || cbp_chroma != 0)?;

    let y_stride = frame.y_stride();
    if use_8x8 {
        for (blk8, &mode_u8) in modes_8x8.iter().enumerate() {
            let (px, py) = (mb_x * 16 + (blk8 & 1) * 8, mb_y * 16 + (blk8 >> 1) * 8);
            let mode = Intra4x4Mode::from_u8(mode_u8).unwrap_or(Intra4x4Mode::Dc);
            let ref8 = gather_intra_8x8_ref(&frame.y, y_stride, frame.coded_width, px, py, (&mut state.probe.capture.inputs, mode as u8));
            let mut pred = [0u8; 64];
            predict_8x8(mode, &ref8, &mut pred, 8);
            copy_luma_block(frame, px, py, 8, &pred);
            decode_luma_8x8_block(
                cabac,
                ctx,
                mb_x,
                mb_y,
                blk8,
                (cbp_luma & (1 << blk8)) != 0,
                true,
                frame,
                state,
            )?;
        }
    } else {
        for (blk_idx, &(ox, oy)) in BLOCK_4X4_XY.iter().enumerate() {
            let (px, py) = (mb_x * 16 + usize::from(ox), mb_y * 16 + usize::from(oy));
            let mode = Intra4x4Mode::from_u8(modes_4x4[blk_idx]).unwrap_or(Intra4x4Mode::Dc);
            let ref4 = gather_intra_4x4_ref(&frame.y, y_stride, frame.coded_width, px, py, blk_idx, (&mut state.probe.capture.inputs, mode as u8));
            let mut pred = [0u8; 16];
            predict_4x4(mode, &ref4, &mut pred, 4);
            copy_luma_block(frame, px, py, 4, &pred);
            decode_luma_4x4_block(
                cabac,
                ctx,
                mb_x,
                mb_y,
                ox,
                oy,
                (cbp_luma & (1 << (blk_idx / 4))) != 0,
                true,
                frame,
                state,
            )?;
        }
    }

    write_intra_chroma_pred(frame, mb_x, mb_y, chroma_mode, &mut state.probe.capture.inputs);
    decode_chroma_residual_cabac(cabac, ctx, mb_x, mb_y, cbp_chroma, true, frame, state)
}

fn decode_i_16x16_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    mb_type: u32,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_transform_8x8[mb_addr] = false;

    let t = mb_type - 1;
    state.probe.intra(mb_x * 16, mb_y * 16, 16, 0, (t % 4) as u8, None);
    let pred_mode = Intra16x16Mode::from_u8((t % 4) as u8).unwrap_or(Intra16x16Mode::Dc);
    let cbp_chroma = ((t / 4) % 3) as u8;
    let cbp_luma = if t >= 12 { 15u8 } else { 0u8 };
    state.mb_cbp[mb_addr] = (cbp_chroma << 4) | cbp_luma;

    let chroma_mode = decode_intra_chroma_pred_mode(cabac, state, mb_x, mb_y, ctx.first_mb)?;
    state.intra_chroma_mode[mb_addr] = chroma_mode as u8;
    decode_qp_if_coded(cabac, state, ctx, mb_addr, true)?;

    let ref16 = gather_intra_16x16_ref(&frame.y, frame.y_stride(), mb_x * 16, mb_y * 16, (&mut state.probe.capture.inputs, pred_mode as u8));
    let mut pred16 = [0u8; 256];
    predict_16x16(pred_mode, &ref16, &mut pred16, 16);
    copy_luma_block(frame, mb_x * 16, mb_y * 16, 16, &pred16);

    let mut dc_scan = [0i32; 16];
    state.cbf_luma_dc[mb_addr] = decode_cabac_block(
        cabac,
        state,
        ctx,
        BlockCat::LumaDc16x16,
        mb_x * 4,
        mb_y * 4,
        false,
        true,
        &mut dc_scan,
    )?
    .0;
    let mut dc_raster = [0i32; 16];
    for (k, &v) in dc_scan.iter().enumerate() {
        dc_raster[usize::from(ZIGZAG_4X4[k])] = v;
    }
    let dc_had = inverse_hadamard_4x4(&dc_raster);
    let dc_dq = dequant_luma_dc_4x4(
        &dc_had,
        ctx.cur_qp,
        ctx.scaling.scaling_4x4[0][0],
    );
    state.probe.dc_group(0, mb_x, mb_y, &dc_raster, &dc_had, &dc_dq);

    for &(ox, oy) in &BLOCK_4X4_XY {
        let (bx, by) = (
            mb_x * 4 + usize::from(ox / 4),
            mb_y * 4 + usize::from(oy / 4),
        );
        let dc_pos = usize::from(oy / 4) * 4 + usize::from(ox / 4);
        let mut ac_scan = [0i32; 15];
        let (cbf, tc) = if cbp_luma != 0 {
            decode_cabac_block(
                cabac,
                state,
                ctx,
                BlockCat::LumaAc16x16,
                bx,
                by,
                false,
                true,
                &mut ac_scan,
            )?
        } else {
            (false, 0)
        };
        let idx = state.b4_idx(bx, by);
        state.cbf_luma_ac[idx] = cbf;
        state.nz_luma[idx] = tc;
        let has_nz = tc > 0 || dc_dq[dc_pos] != 0;
        state.deblock_info[idx].has_nz_coeff = has_nz;
        if has_nz {
            apply_4x4_residual(
                state,
                frame,
                mb_x * 16 + usize::from(ox),
                mb_y * 16 + usize::from(oy),
                &ac_scan,
                Some(dc_dq[dc_pos]),
                ctx.cur_qp,
                &ctx.scaling.scaling_4x4[0],
                1,
            );
        } else {
            state.probe.uncoded(0, bx * 4, by * 4, 4);
        }
    }

    write_intra_chroma_pred(frame, mb_x, mb_y, chroma_mode, &mut state.probe.capture.inputs);
    decode_chroma_residual_cabac(cabac, ctx, mb_x, mb_y, cbp_chroma, true, frame, state)
}
