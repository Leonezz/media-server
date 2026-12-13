// Adapted from h264r-decoder 0.1.0 (ml-rust), src/mb/cavlc_inter.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
use h264r_common::bits::BitReader;
use h264r_common::error::{Error, Result};
use h264r_common::frame::FrameBuf;
use h264r_common::params::{Pps, ScalingLists};
use h264r_common::tables::cavlc::CBP_INTER_420;
use h264r_common::tables::scan::{BLOCK_4X4_XY, ZIGZAG_4X4};
use h264r_common::transform::dct4::{add_residual_4x4, inverse_4x4};
use h264r_common::transform::quant::dequant_4x4;

use h264r_decoder::cavlc::decode_cavlc_block;
use h264r_decoder::dpb::Dpb;
use h264r_decoder::slice::SliceHeader;

use super::PictureState;
use super::cavlc::{apply_qp_delta, decode_chroma_residual_cavlc};
use super::inter_mc::mc_p_partition;

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_inter_residual_cavlc(
    r: &mut BitReader<'_>,
    pps: &Pps,
    scaling: &ScalingLists,
    mb_x: usize,
    mb_y: usize,
    cur_qp: &mut u8,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let cbp_code = r.read_ue("coded_block_pattern")? as usize;
    let cbp = *CBP_INTER_420.get(cbp_code).ok_or(Error::InvalidValue {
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
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_qp[mb_addr] = *cur_qp;

    if cbp_luma == 0 {
        state.probe.uncoded(0, mb_x * 16, mb_y * 16, 16);
    }
    let y_stride = frame.y_stride();
    for (blk_idx, &(ox, oy)) in BLOCK_4X4_XY.iter().enumerate() {
        let blk8 = blk_idx / 4;
        if (cbp_luma & (1 << blk8)) != 0 {
            let px = mb_x * 16 + usize::from(ox);
            let py = mb_y * 16 + usize::from(oy);
            let bx = mb_x * 4 + usize::from(ox / 4);
            let by = mb_y * 4 + usize::from(oy / 4);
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
                let dq = dequant_4x4(&raster, *cur_qp, &scaling.scaling_4x4[3]);
                let res = inverse_4x4(&dq);
                state.probe.residual(frame, 0, (px, py), *cur_qp, [&raster, &dq], &res);
                add_residual_4x4(&mut frame.y[py * y_stride + px..], y_stride, &res);
            } else {
                state.probe.uncoded(0, px, py, 4);
            }
        } else if cbp_luma != 0 {
            state.probe.uncoded(0, mb_x * 16 + usize::from(ox), mb_y * 16 + usize::from(oy), 4);
        }
    }

    decode_chroma_residual_cavlc(
        r, pps, scaling, mb_x, mb_y, cbp_chroma, *cur_qp, false, frame, state,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_p_mb_cavlc(
    r: &mut BitReader<'_>,
    pps: &Pps,
    sh: &SliceHeader,
    scaling: &ScalingLists,
    dpb: &Dpb,
    ref_l0: &[usize],
    mb_x: usize,
    mb_y: usize,
    mb_type: u32,
    cur_qp: &mut u8,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_is_intra[mb_addr] = false;

    // Determine partition layout (P_16x16 = 0, P_16x8 = 1, P_8x16 = 2, P_8x8 = 3/4).
    let parts: &[(usize, usize, usize, usize)] = match mb_type {
        0 => &[(0, 0, 16, 16)],
        1 => &[(0, 0, 16, 8), (0, 8, 16, 8)],
        2 => &[(0, 0, 8, 16), (8, 0, 8, 16)],
        3 | 4 => &[(0, 0, 8, 8), (8, 0, 8, 8), (0, 8, 8, 8), (8, 8, 8, 8)],
        _ => {
            return Err(Error::InvalidValue {
                field: "p_mb_type",
                value: i64::from(mb_type),
                reason: "must be in 0..=4",
            });
        }
    };

    let mut sub_mb_types = [0u8; 4];
    if mb_type == 3 || mb_type == 4 {
        for slot in &mut sub_mb_types {
            let sub = r.read_ue("sub_mb_type")?;
            if sub > 3 {
                return Err(Error::InvalidValue {
                    field: "sub_mb_type",
                    value: i64::from(sub),
                    reason: "must be in 0..=3",
                });
            }
            *slot = sub as u8;
        }
    }

    let mut ref_indices = [0u32; 4];
    if sh.num_ref_idx_l0_active > 1 && mb_type != 4 {
        for slot in ref_indices.iter_mut().take(parts.len()) {
            let r_idx = r.read_te(u32::from(sh.num_ref_idx_l0_active - 1), "ref_idx_l0")?;
            if r_idx >= u32::from(sh.num_ref_idx_l0_active) {
                return Err(Error::InvalidValue {
                    field: "ref_idx_l0",
                    value: i64::from(r_idx),
                    reason: "exceeds active reference list length",
                });
            }
            *slot = r_idx;
        }
    }
    for (p, &(ox, oy, pw, ph)) in parts.iter().enumerate() {
        for dy in (oy / 4)..((oy + ph) / 4) {
            for dx in (ox / 4)..((ox + pw) / 4) {
                let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
                state.ref_idx_l0[idx] = ref_indices[p] as i8;
            }
        }
    }

    for (p, &(ox, oy, pw, ph)) in parts.iter().enumerate() {
        let sub_parts: &[(usize, usize, usize, usize)] = if mb_type == 3 || mb_type == 4 {
            match sub_mb_types[p] {
                0 => &[(0, 0, 8, 8)],
                1 => &[(0, 0, 8, 4), (0, 4, 8, 4)],
                2 => &[(0, 0, 4, 8), (4, 0, 4, 8)],
                _ => &[(0, 0, 4, 4), (4, 0, 4, 4), (0, 4, 4, 4), (4, 4, 4, 4)],
            }
        } else {
            &[(0, 0, pw, ph)]
        };
        for (sub, &(sox, soy, spw, sph)) in sub_parts.iter().enumerate() {
            let (px, py) = (ox + sox, oy + soy);
            let (bx, by) = (mb_x * 4 + px / 4, mb_y * 4 + py / 4);
            let mvd_x = r.read_se("mvd_l0_x")? as i16;
            let mvd_y = r.read_se("mvd_l0_y")? as i16;
            let (mvp, rule) = crate::avc::trace::cabac_mb::mvp_partition_list(
                state,
                &state.mv_l0,
                &state.ref_idx_l0,
                bx,
                by,
                spw / 4,
                ref_indices[p] as i8,
                mb_type,
                p,
                sh.first_mb_in_slice as usize,
            );
            let mv = [mvp[0].wrapping_add(mvd_x), mvp[1].wrapping_add(mvd_y)];
            state.p_partition((bx, by), (spw, sph), mb_type, p, (sub_parts.len() > 1).then_some(sub), ref_indices[p], mv, (mvp, rule), [mvd_x, mvd_y]);
            mc_p_partition(
                pps,
                sh,
                dpb,
                ref_l0,
                ref_indices[p],
                mv,
                mb_x,
                mb_y,
                px,
                py,
                spw,
                sph,
                frame,
                state,
            )?;
        }
    }

    decode_inter_residual_cavlc(r, pps, scaling, mb_x, mb_y, cur_qp, frame, state)
}
