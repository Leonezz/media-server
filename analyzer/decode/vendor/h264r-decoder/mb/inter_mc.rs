// Adapted from h264r-decoder 0.1.0 (ml-rust), src/mb/inter_mc.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
use h264r_common::deblock::BlockDeblockInfo;
use h264r_common::error::{Error, Result};
use h264r_common::frame::FrameBuf;
use h264r_common::inter::{apply_uni_weight, avg_pred, mc_chroma, mc_luma};
use h264r_common::params::Pps;

use h264r_decoder::dpb::Dpb;
use h264r_decoder::slice::{SliceHeader, SliceType};

use super::PictureState;

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_skip_mb(
    mb_addr: usize,
    pps: &Pps,
    sh: &SliceHeader,
    dpb: &Dpb,
    ref_l0: &[usize],
    ref_l1: &[usize],
    qp: u8,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let slice_type = sh.slice_type;
    let mb_x = mb_addr % state.mb_w;
    let mb_y = mb_addr / state.mb_w;
    state.mb_qp[mb_addr] = qp;
    state.mb_is_intra[mb_addr] = false;
    state.mb_skip[mb_addr] = true;
    state.mb_is_i_nxn[mb_addr] = false;
    state.mb_is_pcm[mb_addr] = false;
    state.mb_transform_8x8[mb_addr] = false;
    state.mb_cbp[mb_addr] = 0;
    state.cbf_luma_dc[mb_addr] = false;
    state.cbf_cb_dc[mb_addr] = false;
    state.cbf_cr_dc[mb_addr] = false;
    state.prev_qp_delta_nz = false;

    let ref0_idx = *ref_l0.first().ok_or(Error::InvalidState {
        operation: "decode_skip_mb",
        reason: "RefPicList0 is empty",
    })?;
    let ref0 = dpb.get(ref0_idx).ok_or(Error::InvalidState {
        operation: "decode_skip_mb",
        reason: "missing reference picture in DPB",
    })?;

    // P_Skip MV derivation (Clause 8.4.1.1).
    let (mv0, rule) = if slice_type == SliceType::P {
        let bx = mb_x * 4;
        let by = mb_y * 4;
        let zero_a = bx == 0 || {
            let i = state.b4_idx(bx - 1, by);
            state.ref_idx_l0[i] == 0 && state.mv_l0[i] == [0, 0]
        };
        let zero_b = by == 0 || {
            let i = state.b4_idx(bx, by - 1);
            state.ref_idx_l0[i] == 0 && state.mv_l0[i] == [0, 0]
        };
        if zero_a || zero_b {
            ([0, 0], analyzer_playback::prediction::PredictorRule::SkipZero)
        } else {
            state.mvp_16x16(mb_x, mb_y, 0)
        }
    } else {
        state.mvp_16x16(mb_x, mb_y, 0)
    };

    state.skip(mb_x, mb_y, mv0, rule);
    let px = (mb_x * 16) as i32;
    let py = (mb_y * 16) as i32;

    let mut pred_y0 = [0u8; 256];
    let mut pred_u0 = [0u8; 64];
    let mut pred_v0 = [0u8; 64];
    mc_luma(
        &ref0.frame.y,
        ref0.frame.y_stride(),
        ref0.frame.coded_width,
        ref0.frame.coded_height,
        px * 4 + i32::from(mv0[0]),
        py * 4 + i32::from(mv0[1]),
        16,
        16,
        &mut pred_y0,
        16,
    );
    mc_chroma(
        &ref0.frame.u,
        ref0.frame.c_stride(),
        ref0.frame.coded_width / 2,
        ref0.frame.coded_height / 2,
        (mb_x * 8) as i32 * 8 + i32::from(mv0[0]),
        (mb_y * 8) as i32 * 8 + i32::from(mv0[1]),
        8,
        8,
        &mut pred_u0,
        8,
    );
    mc_chroma(
        &ref0.frame.v,
        ref0.frame.c_stride(),
        ref0.frame.coded_width / 2,
        ref0.frame.coded_height / 2,
        (mb_x * 8) as i32 * 8 + i32::from(mv0[0]),
        (mb_y * 8) as i32 * 8 + i32::from(mv0[1]),
        8,
        8,
        &mut pred_v0,
        8,
    );

    state.probe.motion(
        [mb_x * 16, mb_y * 16, 16, 16], (0, 0), mv0, &ref0.frame,
        [&pred_y0, &pred_u0, &pred_v0],
    );
    if slice_type == SliceType::B
        && let Some(&ref1_idx) = ref_l1.first()
        && let Some(ref1) = dpb.get(ref1_idx)
    {
        let mut pred_y1 = [0u8; 256];
        let mut pred_u1 = [0u8; 64];
        let mut pred_v1 = [0u8; 64];
        mc_luma(
            &ref1.frame.y,
            ref1.frame.y_stride(),
            ref1.frame.coded_width,
            ref1.frame.coded_height,
            px * 4,
            py * 4,
            16,
            16,
            &mut pred_y1,
            16,
        );
        mc_chroma(
            &ref1.frame.u,
            ref1.frame.c_stride(),
            ref1.frame.coded_width / 2,
            ref1.frame.coded_height / 2,
            (mb_x * 8) as i32 * 8,
            (mb_y * 8) as i32 * 8,
            8,
            8,
            &mut pred_u1,
            8,
        );
        mc_chroma(
            &ref1.frame.v,
            ref1.frame.c_stride(),
            ref1.frame.coded_width / 2,
            ref1.frame.coded_height / 2,
            (mb_x * 8) as i32 * 8,
            (mb_y * 8) as i32 * 8,
            8,
            8,
            &mut pred_v1,
            8,
        );
        let mut avg_y = [0u8; 256];
        let mut avg_u = [0u8; 64];
        let mut avg_v = [0u8; 64];
        avg_pred(&pred_y0, 16, &pred_y1, 16, 16, 16, &mut avg_y, 16);
        avg_pred(&pred_u0, 8, &pred_u1, 8, 8, 8, &mut avg_u, 8);
        avg_pred(&pred_v0, 8, &pred_v1, 8, 8, 8, &mut avg_v, 8);
        pred_y0 = avg_y;
        pred_u0 = avg_u;
        pred_v0 = avg_v;
    }

    let weighted_l0 = (slice_type == SliceType::P && pps.weighted_pred_flag).then_some((sh, 0));
    store_p_pred_planes(
        weighted_l0,
        (mb_x, mb_y),
        [0, 0, 16, 16],
        &pred_y0,
        &pred_u0,
        &pred_v0,
        frame,
    )?;

    for dy in 0..4 {
        for dx in 0..4 {
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            state.nz_luma[idx] = 0;
            state.cbf_luma_ac[idx] = false;
            state.mv_l0[idx] = mv0;
            state.mvd_l0[idx] = [0, 0];
            state.ref_idx_l0[idx] = 0;
            state.ref_poc_l0[idx] = Some(ref0.poc);
            state.deblock_info[idx] = BlockDeblockInfo {
                is_intra: false,
                has_nz_coeff: false,
                ref_poc: [Some(ref0.poc), None],
                mv: [mv0, [0, 0]],
            };
        }
    }
    for dy in 0..2 {
        for dx in 0..2 {
            let bc = state.bc_idx(mb_x * 2 + dx, mb_y * 2 + dy);
            state.nz_cb[bc] = 0;
            state.nz_cr[bc] = 0;
            state.cbf_cb_ac[bc] = false;
            state.cbf_cr_ac[bc] = false;
        }
    }
    Ok(())
}

/// Apply explicit L0 weighting when enabled, or copy predicted partition samples into `frame`.
fn store_p_pred_planes(
    weighted_l0: Option<(&SliceHeader, u32)>,
    mb_xy: (usize, usize),
    rect: [usize; 4],
    pred_y: &[u8],
    pred_u: &[u8],
    pred_v: &[u8],
    frame: &mut FrameBuf,
) -> Result<()> {
    let (mb_x, mb_y) = mb_xy;
    let [ox, oy, pw, ph] = rect;
    let (cw, ch, cox, coy) = (pw / 2, ph / 2, ox / 2, oy / 2);
    let y_stride = frame.y_stride();
    let c_stride = frame.c_stride();
    if let Some((sh, ref_idx)) = weighted_l0 {
        let pwt = sh.pred_weight_table.as_ref().ok_or(Error::InvalidValue {
            field: "pred_weight_table",
            value: 0,
            reason: "missing weight table for weighted P slice",
        })?;
        let &(wy, wu, wv) = pwt.l0.get(ref_idx as usize).ok_or(Error::InvalidValue {
            field: "ref_idx_l0",
            value: i64::from(ref_idx),
            reason: "ref_idx_l0 out of range for pred_weight_table",
        })?;
        let y_off = (mb_y * 16 + oy) * y_stride + mb_x * 16 + ox;
        apply_uni_weight(
            pred_y,
            pw,
            pw,
            ph,
            pwt.luma_log2_wd,
            wy,
            &mut frame.y[y_off..],
            y_stride,
        );
        let c_off = (mb_y * 8 + coy) * c_stride + mb_x * 8 + cox;
        apply_uni_weight(
            pred_u,
            cw,
            cw,
            ch,
            pwt.chroma_log2_wd,
            wu,
            &mut frame.u[c_off..],
            c_stride,
        );
        apply_uni_weight(
            pred_v,
            cw,
            cw,
            ch,
            pwt.chroma_log2_wd,
            wv,
            &mut frame.v[c_off..],
            c_stride,
        );
    } else {
        for row in 0..ph {
            let off = (mb_y * 16 + oy + row) * y_stride + mb_x * 16 + ox;
            frame.y[off..off + pw].copy_from_slice(&pred_y[row * pw..row * pw + pw]);
        }
        for row in 0..ch {
            let off = (mb_y * 8 + coy + row) * c_stride + mb_x * 8 + cox;
            frame.u[off..off + cw].copy_from_slice(&pred_u[row * cw..row * cw + cw]);
            frame.v[off..off + cw].copy_from_slice(&pred_v[row * cw..row * cw + cw]);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mc_p_partition(
    pps: &Pps,
    sh: &SliceHeader,
    dpb: &Dpb,
    ref_l0: &[usize],
    ref_idx: u32,
    mv: [i16; 2],
    mb_x: usize,
    mb_y: usize,
    ox: usize,
    oy: usize,
    pw: usize,
    ph: usize,
    frame: &mut FrameBuf,
    state: &mut PictureState,
) -> Result<()> {
    let dpb_idx = *ref_l0.get(ref_idx as usize).ok_or(Error::InvalidValue {
        field: "ref_idx_l0",
        value: i64::from(ref_idx),
        reason: "out of RefPicList0 bounds",
    })?;
    let ref_pic = dpb.get(dpb_idx).ok_or(Error::InvalidState {
        operation: "mc_p_partition",
        reason: "missing DPB reference",
    })?;
    if pw > 16 || ph > 16 {
        return Err(Error::InvalidState {
            operation: "mc_p_partition",
            reason: "partition dimensions exceed 16x16 macroblock",
        });
    }
    let mut py_buf = [0u8; 256];
    let py_slice = &mut py_buf[..pw * ph];
    mc_luma(
        &ref_pic.frame.y,
        ref_pic.frame.y_stride(),
        ref_pic.frame.coded_width,
        ref_pic.frame.coded_height,
        (mb_x * 16 + ox) as i32 * 4 + i32::from(mv[0]),
        (mb_y * 16 + oy) as i32 * 4 + i32::from(mv[1]),
        pw,
        ph,
        py_slice,
        pw,
    );

    let cw = pw / 2;
    let ch = ph / 2;
    let cox = ox / 2;
    let coy = oy / 2;
    let mut pu_buf = [0u8; 64];
    let mut pv_buf = [0u8; 64];
    let pu_slice = &mut pu_buf[..cw * ch];
    let pv_slice = &mut pv_buf[..cw * ch];
    mc_chroma(
        &ref_pic.frame.u,
        ref_pic.frame.c_stride(),
        ref_pic.frame.coded_width / 2,
        ref_pic.frame.coded_height / 2,
        (mb_x * 8 + cox) as i32 * 8 + i32::from(mv[0]),
        (mb_y * 8 + coy) as i32 * 8 + i32::from(mv[1]),
        cw,
        ch,
        pu_slice,
        cw,
    );
    mc_chroma(
        &ref_pic.frame.v,
        ref_pic.frame.c_stride(),
        ref_pic.frame.coded_width / 2,
        ref_pic.frame.coded_height / 2,
        (mb_x * 8 + cox) as i32 * 8 + i32::from(mv[0]),
        (mb_y * 8 + coy) as i32 * 8 + i32::from(mv[1]),
        cw,
        ch,
        pv_slice,
        cw,
    );

    state.probe.motion(
        [mb_x * 16 + ox, mb_y * 16 + oy, pw, ph], (0, ref_idx as usize), mv, &ref_pic.frame,
        [py_slice, pu_slice, pv_slice],
    );
    let weighted_l0 = pps.weighted_pred_flag.then_some((sh, ref_idx));
    store_p_pred_planes(
        weighted_l0,
        (mb_x, mb_y),
        [ox, oy, pw, ph],
        py_slice,
        pu_slice,
        pv_slice,
        frame,
    )?;

    for dy in (oy / 4)..((oy + ph) / 4) {
        for dx in (ox / 4)..((ox + pw) / 4) {
            let idx = state.b4_idx(mb_x * 4 + dx, mb_y * 4 + dy);
            state.mv_l0[idx] = mv;
            state.ref_idx_l0[idx] = ref_idx as i8;
            state.ref_poc_l0[idx] = Some(ref_pic.poc);
            state.deblock_info[idx] = BlockDeblockInfo {
                is_intra: false,
                has_nz_coeff: false,
                ref_poc: [Some(ref_pic.poc), None],
                mv: [mv, [0, 0]],
            };
        }
    }
    Ok(())
}
