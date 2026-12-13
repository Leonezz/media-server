// Adapted from h264r-decoder 0.1.0 (ml-rust), src/mb/intra_ref.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
use h264r_common::frame::FrameBuf;
use h264r_common::intra::IntraChromaMode;
use h264r_common::intra::chroma::{IntraChromaRef, predict_chroma_8x8};
use h264r_common::intra::pred4::Intra4x4Ref;
use h264r_common::intra::pred8::Intra8x8Ref;
use h264r_common::intra::pred16::Intra16x16Ref;
use h264r_common::params::{Pps, ScalingLists};
use h264r_common::tables::scan::chroma_qp;
use h264r_common::transform::dct4::{add_residual_4x4, inverse_4x4};
use h264r_common::transform::hadamard::hadamard_2x2;
use h264r_common::transform::quant::{dequant_4x4, dequant_chroma_dc_2x2};

use super::PictureState;
use crate::{dependencies::InputCapture, prediction::rect};

pub(crate) fn write_intra_chroma_pred(
    frame: &mut FrameBuf,
    mb_x: usize,
    mb_y: usize,
    chroma_mode: IntraChromaMode,
    inputs: &mut InputCapture,
) {
    let c_stride = frame.c_stride();
    let cx = mb_x * 8;
    let cy = mb_y * 8;

    let ref_u = gather_intra_chroma_ref(&frame.u, c_stride, cx, cy, (inputs, 1, chroma_mode as u8));
    let mut pred_u = [0u8; 64];
    predict_chroma_8x8(chroma_mode, &ref_u, &mut pred_u, 8);
    for row in 0..8 {
        frame.u[(cy + row) * c_stride + cx..(cy + row) * c_stride + cx + 8]
            .copy_from_slice(&pred_u[row * 8..row * 8 + 8]);
    }

    let ref_v = gather_intra_chroma_ref(&frame.v, c_stride, cx, cy, (inputs, 2, chroma_mode as u8));
    let mut pred_v = [0u8; 64];
    predict_chroma_8x8(chroma_mode, &ref_v, &mut pred_v, 8);
    for row in 0..8 {
        frame.v[(cy + row) * c_stride + cx..(cy + row) * c_stride + cx + 8]
            .copy_from_slice(&pred_v[row * 8..row * 8 + 8]);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn recon_chroma_from_coeffs(
    pps: &Pps,
    scaling: &ScalingLists,
    mb_x: usize,
    mb_y: usize,
    luma_qp: u8,
    is_intra: bool,
    dc_u: &[i32; 4],
    dc_v: &[i32; 4],
    ac_u: &[[i32; 16]; 4],
    ac_v: &[[i32; 16]; 4],
    tc_u: &[u8; 4],
    tc_v: &[u8; 4],
    frame: &mut FrameBuf,
    state: &mut PictureState,
) {
    let c_stride = frame.c_stride();
    let qp_cb = chroma_qp(luma_qp, pps.chroma_qp_index_offset);
    let qp_cr = chroma_qp(luma_qp, pps.second_chroma_qp_index_offset);
    let scale_cb = if is_intra {
        &scaling.scaling_4x4[1]
    } else {
        &scaling.scaling_4x4[4]
    };
    let scale_cr = if is_intra {
        &scaling.scaling_4x4[2]
    } else {
        &scaling.scaling_4x4[5]
    };
    let dc_u_had = hadamard_2x2(dc_u);
    let dc_v_had = hadamard_2x2(dc_v);
    let dc_u_dq = dequant_chroma_dc_2x2(&dc_u_had, qp_cb, scale_cb[0]);
    let dc_v_dq = dequant_chroma_dc_2x2(&dc_v_had, qp_cr, scale_cr[0]);
    state.probe.dc_group(1, mb_x, mb_y, dc_u, &dc_u_had, &dc_u_dq);
    state.probe.dc_group(2, mb_x, mb_y, dc_v, &dc_v_had, &dc_v_dq);

    for is_cr in [false, true] {
        let qp_c = if is_cr { qp_cr } else { qp_cb };
        let scale = if is_cr { scale_cr } else { scale_cb };
        let dc_dq = if is_cr { &dc_v_dq } else { &dc_u_dq };
        let ac_blocks = if is_cr { ac_v } else { ac_u };
        let tc_blocks = if is_cr { tc_v } else { tc_u };
        for (blk, &dc_val) in dc_dq.iter().enumerate() {
            let bx = mb_x * 2 + (blk & 1);
            let by = mb_y * 2 + (blk >> 1);
            let tc = tc_blocks[blk];
            let bc = state.bc_idx(bx, by);
            if is_cr {
                state.nz_cr[bc] = tc;
            } else {
                state.nz_cb[bc] = tc;
            }
            if tc > 0 || dc_val != 0 {
                let mut dq = dequant_4x4(&ac_blocks[blk], qp_c, scale);
                dq[0] = dc_val;
                let res = inverse_4x4(&dq);
                let px = bx * 4;
                let py = by * 4;
                state.probe.residual(frame, 1 + usize::from(is_cr), (px, py), qp_c, [&ac_blocks[blk], &dq], &res);
                let plane = if is_cr { &mut frame.v } else { &mut frame.u };
                add_residual_4x4(&mut plane[py * c_stride + px..], c_stride, &res);
            } else {
                state.probe.uncoded(1 + usize::from(is_cr), bx * 4, by * 4, 4);
            }
        }
    }
}

pub(crate) fn most_probable_mode(state: &PictureState, bx: usize, by: usize) -> u8 {
    if bx == 0 || by == 0 {
        return 2; // DC
    }
    let left = state.intra_4x4_mode[state.b4_idx(bx - 1, by)];
    let top = state.intra_4x4_mode[state.b4_idx(bx, by - 1)];
    left.min(top)
}

pub(crate) fn gather_intra_4x4_ref(
    y: &[u8],
    stride: usize,
    width: usize,
    px: usize,
    py: usize,
    blk_idx: usize,
    (inputs, mode): (&mut InputCapture, u8),
) -> Intra4x4Ref {
    let has_top = py > 0;
    let has_left = px > 0;
    let mut top = [128u8; 8];
    let mut left = [128u8; 4];
    let tr_avail = px + 4 < width && !matches!(blk_idx, 3 | 7 | 11 | 13 | 15);

    if has_top {
        for (i, slot) in top.iter_mut().take(4).enumerate() {
            *slot = y[(py - 1) * stride + px + i];
        }
        if tr_avail {
            for i in 0..4 {
                top[4 + i] = y[(py - 1) * stride + px + 4 + i];
            }
        } else {
            let edge = top[3];
            top[4..8].fill(edge);
        }
    }
    if has_left {
        for (i, slot) in left.iter_mut().enumerate() {
            *slot = y[(py + i) * stride + px - 1];
        }
    }
    let top_left = if has_top && has_left {
        y[(py - 1) * stride + px - 1]
    } else {
        128
    };
    inputs.intra(0, rect(px, py, 4, 4), mode,
        top.into_iter().take(if tr_avail { 8 } else { 4 }).map(|v| has_top.then_some(v)),
        left.into_iter().map(|v| has_left.then_some(v)),
        (has_top && has_left).then_some(top_left));
    Intra4x4Ref {
        top,
        left,
        top_left,
        has_top,
        has_left,
    }
}

pub(crate) fn gather_intra_8x8_ref(
    y: &[u8],
    stride: usize,
    width: usize,
    px: usize,
    py: usize,
    (inputs, mode): (&mut InputCapture, u8),
) -> Intra8x8Ref {
    let has_top = py > 0;
    let has_left = px > 0;
    let has_top_left = has_top && has_left;
    let mut top = [128u8; 16];
    let mut left = [128u8; 8];
    let tr_avail = px + 8 < width && !((px & 15) == 8 && (py & 15) == 8);
    if has_top {
        for (i, slot) in top.iter_mut().take(8).enumerate() {
            *slot = y[(py - 1) * stride + px + i];
        }
        if tr_avail {
            for i in 0..8 {
                top[8 + i] = y[(py - 1) * stride + px + 8 + i];
            }
        } else {
            let edge = top[7];
            top[8..16].fill(edge);
        }
    }
    if has_left {
        for (i, slot) in left.iter_mut().enumerate() {
            *slot = y[(py + i) * stride + px - 1];
        }
    }
    let top_left = if has_top_left {
        y[(py - 1) * stride + px - 1]
    } else {
        128
    };
    inputs.intra(0, rect(px, py, 8, 8), mode,
        top.into_iter().take(if tr_avail { 16 } else { 8 }).map(|v| has_top.then_some(v)),
        left.into_iter().map(|v| has_left.then_some(v)),
        (has_top && has_left).then_some(top_left));
    Intra8x8Ref {
        top,
        left,
        top_left,
        has_top,
        has_left,
        has_top_left,
    }
}

pub(crate) fn gather_intra_16x16_ref(
    y: &[u8],
    stride: usize,
    px: usize,
    py: usize,
    (inputs, mode): (&mut InputCapture, u8),
) -> Intra16x16Ref {
    let has_top = py > 0;
    let has_left = px > 0;
    let mut top = [128u8; 16];
    let mut left = [128u8; 16];
    if has_top {
        top.copy_from_slice(&y[(py - 1) * stride + px..(py - 1) * stride + px + 16]);
    }
    if has_left {
        for (i, slot) in left.iter_mut().enumerate() {
            *slot = y[(py + i) * stride + px - 1];
        }
    }
    let top_left = if has_top && has_left {
        y[(py - 1) * stride + px - 1]
    } else {
        128
    };
    inputs.intra(0, rect(px, py, 16, 16), mode,
        top.into_iter().take(16).map(|v| has_top.then_some(v)),
        left.into_iter().map(|v| has_left.then_some(v)),
        (has_top && has_left).then_some(top_left));
    Intra16x16Ref {
        top,
        left,
        top_left,
        has_top,
        has_left,
    }
}

pub(crate) fn gather_intra_chroma_ref(
    c: &[u8],
    stride: usize,
    cx: usize,
    cy: usize,
    (inputs, component, mode): (&mut InputCapture, usize, u8),
) -> IntraChromaRef {
    let has_top = cy > 0;
    let has_left = cx > 0;
    let mut top = [128u8; 8];
    let mut left = [128u8; 8];
    if has_top {
        top.copy_from_slice(&c[(cy - 1) * stride + cx..(cy - 1) * stride + cx + 8]);
    }
    if has_left {
        for (i, slot) in left.iter_mut().enumerate() {
            *slot = c[(cy + i) * stride + cx - 1];
        }
    }
    let top_left = if has_top && has_left {
        c[(cy - 1) * stride + cx - 1]
    } else {
        128
    };
    inputs.intra(component, rect(cx, cy, 8, 8), mode,
        top.into_iter().take(8).map(|v| has_top.then_some(v)),
        left.into_iter().map(|v| has_left.then_some(v)),
        (has_top && has_left).then_some(top_left));
    IntraChromaRef {
        top,
        left,
        top_left,
        has_top,
        has_left,
    }
}
