// Adapted from h264r-decoder 0.1.0 (ml-rust), src/cabac_mb/inter.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
use h264r_common::error::Result;
use h264r_common::frame::FrameBuf;

use h264r_decoder::cabac::CabacDecoder;
use crate::avc::trace::mb::{PictureState, mc_p_partition};

use super::intra::decode_i_mb_body;
use super::residual::decode_inter_residual_cabac;
use super::{
    CabacSliceCtx, decode_i16x16_suffix, decode_mvd_comp, decode_ref_idx_cabac, mvp_partition,
};

pub(super) fn decode_p_or_i_mb_cabac(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    if cabac.decode_decision(14)? != 0 {
        let i_mb_type = if cabac.decode_decision(17)? == 0 {
            0
        } else if cabac.decode_terminate() != 0 {
            25
        } else {
            decode_i16x16_suffix(cabac, 18, 19, 19, 20, 20)?
        };
        return decode_i_mb_body(cabac, ctx, mb_x, mb_y, i_mb_type, frame, state);
    }
    let mb_type = if cabac.decode_decision(15)? == 0 {
        if cabac.decode_decision(16)? == 0 {
            0
        } else {
            3
        }
    } else if cabac.decode_decision(17)? == 0 {
        2
    } else {
        1
    };
    decode_p_mb_body(cabac, ctx, mb_x, mb_y, mb_type, frame, state)
}

fn decode_sub_mb_type_p(cabac: &mut CabacDecoder<'_>) -> Result<u8> {
    if cabac.decode_decision(21)? != 0 {
        Ok(0)
    } else if cabac.decode_decision(22)? == 0 {
        Ok(1)
    } else if cabac.decode_decision(23)? == 0 {
        Ok(2)
    } else {
        Ok(3)
    }
}

fn decode_p_mb_body(
    cabac: &mut CabacDecoder<'_>,
    ctx: &mut CabacSliceCtx<'_>,
    mb_x: usize,
    mb_y: usize,
    mb_type: u32,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let mb_addr = mb_y * state.mb_w + mb_x;
    state.mb_is_intra[mb_addr] = false;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_is_pcm[mb_addr] = false;
    state.mb_skip[mb_addr] = false;
    state.mb_is_direct[mb_addr] = false;
    state.cbf_luma_dc[mb_addr] = false;

    let mut sub_mb_types = [0u8; 4];
    if mb_type == 3 {
        for slot in &mut sub_mb_types {
            *slot = decode_sub_mb_type_p(cabac)?;
        }
    }

    let parts: &[(usize, usize, usize, usize)] = match mb_type {
        0 => &[(0, 0, 16, 16)],
        1 => &[(0, 0, 16, 8), (0, 8, 16, 8)],
        2 => &[(0, 0, 8, 16), (8, 0, 8, 16)],
        _ => &[(0, 0, 8, 8), (8, 0, 8, 8), (0, 8, 8, 8), (8, 8, 8, 8)],
    };

    let mut ref_indices = [0u32; 4];
    for (p, &(ox, oy, pw, ph)) in parts.iter().enumerate() {
        let r_idx = decode_ref_idx_cabac(
            cabac,
            state,
            &state.ref_idx_l0,
            ctx.sh.num_ref_idx_l0_active,
            "ref_idx_l0",
            mb_x * 4 + ox / 4,
            mb_y * 4 + oy / 4,
            ctx.first_mb,
        )?;
        ref_indices[p] = r_idx;
        for dy in (oy / 4)..((oy + ph) / 4) {
            for dx in (ox / 4)..((ox + pw) / 4) {
                let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
                state.ref_idx_l0[idx] = r_idx as i8;
            }
        }
    }

    for (p, &(ox, oy, pw, ph)) in parts.iter().enumerate() {
        let sub_parts: &[(usize, usize, usize, usize)] = if mb_type == 3 {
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
            let (mvp, rule) = mvp_partition(
                state,
                bx,
                by,
                spw / 4,
                ref_indices[p] as i8,
                mb_type,
                p,
                ctx.first_mb,
            );
            let mvd = decode_mvd_comp(cabac, state, &state.mvd_l0, bx, by, ctx.first_mb, "mvd_l0")?;
            let mv = [mvp[0].wrapping_add(mvd[0]), mvp[1].wrapping_add(mvd[1])];
            state.p_partition((bx, by), (spw, sph), mb_type, p, (sub_parts.len() > 1).then_some(sub), ref_indices[p], mv, (mvp, rule), mvd);
            for dy in (py / 4)..((py + sph) / 4) {
                for dx in (px / 4)..((px + spw) / 4) {
                    let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
                    state.mvd_l0[idx] = mvd;
                }
            }
            mc_p_partition(
                ctx.pps,
                ctx.sh,
                ctx.dpb,
                ctx.ref_l0,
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

    let no_sub_lt_8x8 = mb_type != 3 || sub_mb_types.iter().all(|&s| s == 0);
    decode_inter_residual_cabac(cabac, ctx, mb_x, mb_y, no_sub_lt_8x8, frame, state)
}
