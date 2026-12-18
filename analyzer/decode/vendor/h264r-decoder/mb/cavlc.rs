// Adapted from h264r-decoder 0.1.0 (ml-rust), src/mb/cavlc.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
use h264r_common::bits::BitReader;
use h264r_common::error::{Error, Result};
use h264r_common::frame::FrameBuf;
use h264r_common::intra::pred4::predict_4x4;
use h264r_common::intra::pred8::predict_8x8;
use h264r_common::intra::pred16::predict_16x16;
use h264r_common::intra::{Intra4x4Mode, Intra16x16Mode, IntraChromaMode};
use h264r_common::params::{Pps, ScalingLists, Sps};
use h264r_common::tables::cavlc::CBP_INTRA_420;
use h264r_common::tables::scan::{BLOCK_4X4_XY, ZIGZAG_4X4, ZIGZAG_8X8};
use h264r_common::transform::dct4::{add_residual_4x4, inverse_4x4};
use h264r_common::transform::dct8::{add_residual_8x8, inverse_8x8};
use h264r_common::transform::hadamard::inverse_hadamard_4x4;
use h264r_common::transform::quant::{dequant_4x4, dequant_8x8, dequant_luma_dc_4x4};

use h264r_decoder::cavlc::decode_cavlc_block;
use h264r_decoder::dpb::Dpb;
use h264r_decoder::slice::{SliceHeader, SliceType};

use super::PictureState;
use super::cavlc_inter::decode_p_mb_cavlc;
use super::inter_mc::decode_skip_mb;
use super::intra_ref::{
    gather_intra_4x4_ref, gather_intra_8x8_ref, gather_intra_16x16_ref, most_probable_mode,
    recon_chroma_from_coeffs, write_intra_chroma_pred,
};

#[inline]
pub(super) fn apply_qp_delta(cur_qp: &mut u8, qp_delta: i32) {
    *cur_qp = (i64::from(*cur_qp) + i64::from(qp_delta)).rem_euclid(52) as u8;
}

/// Decode all macroblocks of a CAVLC slice into `frame` and `state`.
#[allow(clippy::too_many_arguments)]
pub fn decode_cavlc_slice(
    r: &mut BitReader<'_>,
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
    let mut mb_addr = sh.first_mb_in_slice as usize;
    let mut cur_qp = sh.slice_qp_y;
    let scaling = pps.scaling_lists.as_ref().unwrap_or(&sps.scaling_lists);

    while mb_addr < total_mbs {
        if matches!(sh.slice_type, SliceType::P | SliceType::B) {
            let skip_run = r.read_ue("mb_skip_run")? as usize;
            if skip_run > total_mbs - mb_addr {
                return Err(Error::InvalidValue {
                    field: "mb_skip_run",
                    value: skip_run as i64,
                    reason: "exceeds remaining macroblocks in picture",
                });
            }
            for _ in 0..skip_run {
                decode_skip_mb(mb_addr, pps, sh, dpb, ref_l0, ref_l1, cur_qp, frame, state)?;
                mb_addr += 1;
            }
            if mb_addr >= total_mbs || !r.more_rbsp_data() {
                break;
            }
        }

        let mb_x = mb_addr % state.mb_w;
        let mb_y = mb_addr / state.mb_w;
        let mb_type = r.read_ue("mb_type")?;

        match sh.slice_type {
            SliceType::I => {
                decode_i_mb_cavlc(
                    r,
                    pps,
                    scaling,
                    mb_x,
                    mb_y,
                    mb_type,
                    &mut cur_qp,
                    frame,
                    state,
                )?;
            }
            SliceType::P => {
                if mb_type >= 5 {
                    decode_i_mb_cavlc(
                        r,
                        pps,
                        scaling,
                        mb_x,
                        mb_y,
                        mb_type - 5,
                        &mut cur_qp,
                        frame,
                        state,
                    )?;
                } else {
                    decode_p_mb_cavlc(
                        r,
                        pps,
                        sh,
                        scaling,
                        dpb,
                        ref_l0,
                        mb_x,
                        mb_y,
                        mb_type,
                        &mut cur_qp,
                        frame,
                        state,
                    )?;
                }
            }
            // Rejected before replay by ParsedSlice::parse.
            SliceType::B => return Err(Error::Unsupported {
                feature: "CAVLC B-slice", value: 0, reason: "motion unavailable",
            }),
        }

        mb_addr += 1;
        if !r.more_rbsp_data() {
            break;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_i_mb_cavlc(
    r: &mut BitReader<'_>,
    pps: &Pps,
    scaling: &ScalingLists,
    mb_x: usize,
    mb_y: usize,
    mb_type: u32,
    cur_qp: &mut u8,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_is_intra[mb_addr] = true;

    if mb_type == 25 {
        state.probe.pcm(mb_x, mb_y);
        // I_PCM: byte-align then read 256 Y + 64 Cb + 64 Cr raw bytes.
        r.align_to_byte("pcm_alignment_zero_bit")?;
        let y_stride = frame.y_stride();
        let c_stride = frame.c_stride();
        for row in 0..16 {
            for col in 0..16 {
                frame.y[(mb_y * 16 + row) * y_stride + mb_x * 16 + col] =
                    r.read_bits(8, "pcm_sample_luma")? as u8;
            }
        }
        for row in 0..8 {
            for col in 0..8 {
                frame.u[(mb_y * 8 + row) * c_stride + mb_x * 8 + col] =
                    r.read_bits(8, "pcm_sample_chroma_u")? as u8;
            }
        }
        for row in 0..8 {
            for col in 0..8 {
                frame.v[(mb_y * 8 + row) * c_stride + mb_x * 8 + col] =
                    r.read_bits(8, "pcm_sample_chroma_v")? as u8;
            }
        }
        state.mb_qp[mb_addr] = 0;
        for dy in 0..4 {
            for dx in 0..4 {
                let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
                state.nz_luma[idx] = 16;
                state.deblock_info[idx].is_intra = true;
            }
        }
        return Ok(());
    }

    if mb_type > 25 {
        return Err(Error::InvalidValue {
            field: "i_mb_type",
            value: i64::from(mb_type),
            reason: "must be in 0..=25",
        });
    }

    let y_stride = frame.y_stride();

    if mb_type == 0 {
        // Intra_4x4 or Intra_8x8 (High profile).
        let use_8x8 = if pps.transform_8x8_mode_flag {
            r.read_bit("transform_size_8x8_flag")?
        } else {
            false
        };

        let mut modes_4x4 = [2u8; 16];
        let mut modes_8x8 = [2u8; 4];

        if use_8x8 {
            for (blk8, mode_slot) in modes_8x8.iter_mut().enumerate() {
                let bx = mb_x * 4 + (blk8 & 1) * 2;
                let by = mb_y * 4 + (blk8 >> 1) * 2;
                let pred = most_probable_mode(state, bx, by);
                let mode = if r.read_bit("prev_intra8x8_pred_mode_flag")? {
                    pred
                } else {
                    let rem = r.read_bits(3, "rem_intra8x8_pred_mode")? as u8;
                    if rem < pred { rem } else { rem + 1 }
                };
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
                let bx = mb_x * 4 + usize::from(ox / 4);
                let by = mb_y * 4 + usize::from(oy / 4);
                let pred = most_probable_mode(state, bx, by);
                let mode = if r.read_bit("prev_intra4x4_pred_mode_flag")? {
                    pred
                } else {
                    let rem = r.read_bits(3, "rem_intra4x4_pred_mode")? as u8;
                    if rem < pred { rem } else { rem + 1 }
                };
                state.probe.intra(bx * 4, by * 4, 4, blk_idx, mode, Some(pred));
                modes_4x4[blk_idx] = mode;
                let idx = state.b4_idx(bx, by);
                state.intra_4x4_mode[idx] = mode;
            }
        }

        let chroma_mode_u32 = r.read_ue("intra_chroma_pred_mode")?;
        let chroma_mode = u8::try_from(chroma_mode_u32)
            .ok()
            .and_then(IntraChromaMode::from_u8)
            .ok_or(Error::InvalidValue {
                field: "intra_chroma_pred_mode",
                value: i64::from(chroma_mode_u32),
                reason: "must be in 0..=3",
            })?;

        let cbp_code = r.read_ue("coded_block_pattern")? as usize;
        let cbp = *CBP_INTRA_420.get(cbp_code).ok_or(Error::InvalidValue {
            field: "coded_block_pattern",
            value: cbp_code as i64,
            reason: "must be in 0..=47",
        })?;
        let cbp_luma = cbp & 0x0F;
        let cbp_chroma = cbp >> 4;

        if cbp_luma != 0 || cbp_chroma != 0 {
            let qp_delta = r.read_se("mb_qp_delta")?;
            apply_qp_delta(cur_qp, qp_delta);
        }
        state.mb_qp[mb_addr] = *cur_qp;

        // Decode & reconstruct luma blocks.
        if use_8x8 {
            for (blk8, &mode_u8) in modes_8x8.iter().enumerate() {
                let ox = (blk8 & 1) * 8;
                let oy = (blk8 >> 1) * 8;
                let px = mb_x * 16 + ox;
                let py = mb_y * 16 + oy;
                let mode = Intra4x4Mode::from_u8(mode_u8).unwrap_or(Intra4x4Mode::Dc);
                let ref8 = gather_intra_8x8_ref(&frame.y, y_stride, frame.coded_width, px, py, (&mut state.probe.capture.inputs, mode as u8));
                let mut pred_blk = [0u8; 64];
                predict_8x8(mode, &ref8, &mut pred_blk, 8);
                for row in 0..8 {
                    frame.y[(py + row) * y_stride + px..(py + row) * y_stride + px + 8]
                        .copy_from_slice(&pred_blk[row * 8..row * 8 + 8]);
                }
                if (cbp_luma & (1 << blk8)) != 0 {
                    let mut coeffs8 = [0i32; 64];
                    for sub in 0..4usize {
                        let sub_bx = mb_x * 4 + (blk8 & 1) * 2 + (sub & 1);
                        let sub_by = mb_y * 4 + (blk8 >> 1) * 2 + (sub >> 1);
                        let nc = state.luma_nc(sub_bx, sub_by);
                        let mut sub_c = [0i32; 16];
                        let tc = decode_cavlc_block(r, nc, 16, &mut sub_c)?;
                        let idx = state.b4_idx(sub_bx, sub_by);
                        state.nz_luma[idx] = tc;
                        state.deblock_info[idx].has_nz_coeff = tc > 0;
                        for (k, &v) in sub_c.iter().enumerate() {
                            coeffs8[usize::from(ZIGZAG_8X8[k * 4 + sub])] = v;
                        }
                    }
                    let dq = dequant_8x8(&coeffs8, *cur_qp, &scaling.scaling_8x8[0]);
                    let res = inverse_8x8(&dq);
                    state.probe.residual(frame, 0, (px, py), *cur_qp, [&coeffs8, &dq], &res);
                    add_residual_8x8(&mut frame.y[py * y_stride + px..], y_stride, &res);
                } else {
                    state.probe.uncoded(0, px, py, 8);
                }
            }
        } else {
            for (blk_idx, &(ox, oy)) in BLOCK_4X4_XY.iter().enumerate() {
                let px = mb_x * 16 + usize::from(ox);
                let py = mb_y * 16 + usize::from(oy);
                let bx = mb_x * 4 + usize::from(ox / 4);
                let by = mb_y * 4 + usize::from(oy / 4);
                let mode = Intra4x4Mode::from_u8(modes_4x4[blk_idx]).unwrap_or(Intra4x4Mode::Dc);
                let ref4 =
                    gather_intra_4x4_ref(&frame.y, y_stride, frame.coded_width, px, py, blk_idx, (&mut state.probe.capture.inputs, mode as u8));
                let mut pred_blk = [0u8; 16];
                predict_4x4(mode, &ref4, &mut pred_blk, 4);
                for row in 0..4 {
                    frame.y[(py + row) * y_stride + px..(py + row) * y_stride + px + 4]
                        .copy_from_slice(&pred_blk[row * 4..row * 4 + 4]);
                }
                let blk8 = blk_idx / 4;
                if (cbp_luma & (1 << blk8)) != 0 {
                    let nc = state.luma_nc(bx, by);
                    let mut scan_c = [0i32; 16];
                    let tc = decode_cavlc_block(r, nc, 16, &mut scan_c)?;
                    let idx = state.b4_idx(bx, by);
                    state.nz_luma[idx] = tc;
                    state.deblock_info[idx].has_nz_coeff = tc > 0;
                    if tc > 0 {
                        let mut raster = [0i32; 16];
                        for (k, &v) in scan_c.iter().enumerate() {
                            raster[usize::from(ZIGZAG_4X4[k])] = v;
                        }
                        let dq = dequant_4x4(&raster, *cur_qp, &scaling.scaling_4x4[0]);
                        let res = inverse_4x4(&dq);
                        state.probe.residual(frame, 0, (px, py), *cur_qp, [&raster, &dq], &res);
                        add_residual_4x4(&mut frame.y[py * y_stride + px..], y_stride, &res);
                    } else {
                        state.probe.uncoded(0, px, py, 4);
                    }
                } else {
                    state.probe.uncoded(0, px, py, 4);
                }
            }
        }

        // Chroma prediction & residual.
        reconstruct_intra_chroma_cavlc(
            r,
            pps,
            scaling,
            mb_x,
            mb_y,
            chroma_mode,
            cbp_chroma,
            *cur_qp,
            frame,
            state,
        )?;
    } else {
        // Intra_16x16 (mb_type 1..=24).
        let t = mb_type - 1;
        state.probe.intra(mb_x * 16, mb_y * 16, 16, 0, (t % 4) as u8, None);
        let pred_mode = Intra16x16Mode::from_u8((t % 4) as u8).unwrap_or(Intra16x16Mode::Dc);
        let cbp_chroma = ((t / 4) % 3) as u8;
        let cbp_luma = if t >= 12 { 15u8 } else { 0u8 };

        let chroma_mode_u32 = r.read_ue("intra_chroma_pred_mode")?;
        let chroma_mode = u8::try_from(chroma_mode_u32)
            .ok()
            .and_then(IntraChromaMode::from_u8)
            .ok_or(Error::InvalidValue {
                field: "intra_chroma_pred_mode",
                value: i64::from(chroma_mode_u32),
                reason: "must be in 0..=3",
            })?;
        let qp_delta = r.read_se("mb_qp_delta")?;
        apply_qp_delta(cur_qp, qp_delta);
        state.mb_qp[mb_addr] = *cur_qp;

        // Predict 16x16 luma.
        let ref16 = gather_intra_16x16_ref(&frame.y, y_stride, mb_x * 16, mb_y * 16, (&mut state.probe.capture.inputs, pred_mode as u8));
        let mut pred16 = [0u8; 256];
        predict_16x16(pred_mode, &ref16, &mut pred16, 16);
        for row in 0..16 {
            let off = (mb_y * 16 + row) * y_stride + mb_x * 16;
            frame.y[off..off + 16].copy_from_slice(&pred16[row * 16..row * 16 + 16]);
        }

        // Decode 4x4 Luma DC Hadamard block.
        let nc_dc = state.luma_nc(mb_x * 4, mb_y * 4);
        let mut dc_scan = [0i32; 16];
        let _ = decode_cavlc_block(r, nc_dc, 16, &mut dc_scan)?;
        let mut dc_raster = [0i32; 16];
        for (k, &v) in dc_scan.iter().enumerate() {
            dc_raster[usize::from(ZIGZAG_4X4[k])] = v;
        }
        let dc_had = inverse_hadamard_4x4(&dc_raster);
        let dc_dq = dequant_luma_dc_4x4(&dc_had, *cur_qp, scaling.scaling_4x4[0][0]);
        state.probe.dc_group(0, mb_x, mb_y, &dc_raster, &dc_had, &dc_dq);

        // Decode 16 AC blocks and reconstruct.
        for &(ox, oy) in &BLOCK_4X4_XY {
            let px = mb_x * 16 + usize::from(ox);
            let py = mb_y * 16 + usize::from(oy);
            let bx = mb_x * 4 + usize::from(ox / 4);
            let by = mb_y * 4 + usize::from(oy / 4);
            let dc_pos = usize::from(oy / 4) * 4 + usize::from(ox / 4);
            let mut raster = [0i32; 16];
            let mut tc = 0u8;
            if cbp_luma != 0 {
                let nc = state.luma_nc(bx, by);
                let mut ac_scan = [0i32; 15];
                tc = decode_cavlc_block(r, nc, 15, &mut ac_scan)?;
                for (k, &v) in ac_scan.iter().enumerate() {
                    raster[usize::from(ZIGZAG_4X4[k + 1])] = v;
                }
            }
            let idx = state.b4_idx(bx, by);
            state.nz_luma[idx] = tc;
            state.deblock_info[idx].has_nz_coeff = tc > 0 || dc_dq[dc_pos] != 0;

            let mut dq = dequant_4x4(&raster, *cur_qp, &scaling.scaling_4x4[0]);
            dq[0] = dc_dq[dc_pos];
            let res = inverse_4x4(&dq);
            state.probe.residual(frame, 0, (px, py), *cur_qp, [&raster, &dq], &res);
            add_residual_4x4(&mut frame.y[py * y_stride + px..], y_stride, &res);
        }

        reconstruct_intra_chroma_cavlc(
            r,
            pps,
            scaling,
            mb_x,
            mb_y,
            chroma_mode,
            cbp_chroma,
            *cur_qp,
            frame,
            state,
        )?;
    }

    for dy in 0..4 {
        for dx in 0..4 {
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            state.deblock_info[idx].is_intra = true;
            state.ref_idx_l0[idx] = -1;
            state.mv_l0[idx] = [0, 0];
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reconstruct_intra_chroma_cavlc(
    r: &mut BitReader<'_>,
    pps: &Pps,
    scaling: &ScalingLists,
    mb_x: usize,
    mb_y: usize,
    chroma_mode: IntraChromaMode,
    cbp_chroma: u8,
    luma_qp: u8,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    write_intra_chroma_pred(frame, mb_x, mb_y, chroma_mode, &mut state.probe.capture.inputs);
    decode_chroma_residual_cavlc(
        r, pps, scaling, mb_x, mb_y, cbp_chroma, luma_qp, true, frame, state,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_chroma_residual_cavlc(
    r: &mut BitReader<'_>,
    pps: &Pps,
    scaling: &ScalingLists,
    mb_x: usize,
    mb_y: usize,
    cbp_chroma: u8,
    luma_qp: u8,
    is_intra: bool,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    if cbp_chroma == 0 {
        state.probe.uncoded_chroma(mb_x, mb_y);
        return Ok(());
    }
    let mut dc_u = [0i32; 4];
    let mut dc_v = [0i32; 4];
    let _ = decode_cavlc_block(r, -1, 4, &mut dc_u)?;
    let _ = decode_cavlc_block(r, -1, 4, &mut dc_v)?;

    let mut ac_u = [[0i32; 16]; 4];
    let mut ac_v = [[0i32; 16]; 4];
    let mut tc_u = [0u8; 4];
    let mut tc_v = [0u8; 4];
    if cbp_chroma == 2 {
        for is_cr in [false, true] {
            for blk in 0..4usize {
                let bx = mb_x * 2 + (blk & 1);
                let by = mb_y * 2 + (blk >> 1);
                let nc = state.chroma_nc(is_cr, bx, by);
                let mut ac = [0i32; 15];
                let tc = decode_cavlc_block(r, nc, 15, &mut ac)?;
                let dst = if is_cr {
                    &mut ac_v[blk]
                } else {
                    &mut ac_u[blk]
                };
                for (k, &v) in ac.iter().enumerate() {
                    dst[usize::from(ZIGZAG_4X4[k + 1])] = v;
                }
                let bc = state.bc_idx(bx, by);
                if is_cr {
                    tc_v[blk] = tc;
                    state.nz_cr[bc] = tc;
                } else {
                    tc_u[blk] = tc;
                    state.nz_cb[bc] = tc;
                }
            }
        }
    }

    recon_chroma_from_coeffs(
        pps, scaling, mb_x, mb_y, luma_qp, is_intra, &dc_u, &dc_v, &ac_u, &ac_v, &tc_u, &tc_v,
        frame, state,
    );
    Ok(())
}
