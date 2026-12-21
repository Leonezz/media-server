// Dispatch adapted from h264r-decoder 0.1.0 (ml-rust), src/mb/deblock.rs,
// Apache-2.0. See ../../vendor/h264r-decoder/{LICENSE,NOTICE}.
//! Preserve the backend's macroblock, direction, edge and lane order. The
//! next macroblock can still modify this sample on its left or top edge.

use analyzer_playback::dependencies::{InputKind, ReadRole, SampleRead};
use h264r_common::{
    deblock::{
        compute_bs, deblock_chroma_edge_h, deblock_chroma_edge_v, deblock_luma_edge_h,
        deblock_luma_edge_v,
    },
    frame::FrameBuf,
    params::Pps,
    tables::scan::chroma_qp,
};
use h264r_decoder::{mb::PictureState, slice::SliceHeader};

use crate::dependencies::InputCapture;

pub(super) fn observe(
    frame: &mut FrameBuf,
    state: &PictureState,
    pps: &Pps,
    sh: &SliceHeader,
    inputs: &mut InputCapture,
) {
    if sh.disable_deblocking_filter_idc == 1 {
        return;
    }
    let (ys, cs) = (frame.y_stride(), frame.c_stride());
    for mb in 0..state.mb_w * state.mb_h {
        let (mx, my) = (mb % state.mb_w, mb / state.mb_w);
        let q = state.mb_qp[mb];
        for vertical in [true, false] {
            let (across, delta) = if vertical { (mx, 1) } else { (my, state.mb_w) };
            for e in 0..4 {
                if (e == 0 && across == 0) || (e % 2 != 0 && state.mb_transform_8x8[mb]) {
                    continue;
                }
                let p = if e == 0 { state.mb_qp[mb - delta] } else { q };
                let chroma = |off| (chroma_qp(p, off) + chroma_qp(q, off)).div_ceil(2);
                let qp = [
                    (p + q).div_ceil(2),
                    chroma(pps.chroma_qp_index_offset),
                    chroma(pps.second_chroma_qp_index_offset),
                ];
                for lane in 0..4 {
                    let (bx, by) = if vertical {
                        (mx * 4 + e, my * 4 + lane)
                    } else {
                        (mx * 4 + lane, my * 4 + e)
                    };
                    let i = by * state.mb_w * 4 + bx;
                    let prev = i - if vertical { 1 } else { state.mb_w * 4 };
                    let strength =
                        compute_bs(&state.deblock_info[prev], &state.deblock_info[i], e == 0);
                    if strength == 0 {
                        continue;
                    }
                    let order = (mb * 32 + usize::from(!vertical) * 16 + e * 4 + lane) as u64;
                    let planes = [&mut frame.y, &mut frame.u, &mut frame.v];
                    for (c, plane) in
                        planes
                            .into_iter()
                            .enumerate()
                            .take(if e % 2 == 0 { 3 } else { 1 })
                    {
                        let (n, stride) = if c == 0 { (4, ys) } else { (2, cs) };
                        let (x, y) = (bx * n, by * n);
                        let Some((u, v)) = inputs.selected(c) else {
                            continue;
                        };
                        let (u, v) = (u as usize, v as usize);
                        let (position, edge, line) = if vertical {
                            (u, x, v.wrapping_sub(y))
                        } else {
                            (v, y, u.wrapping_sub(x))
                        };
                        let reach = if c != 0 {
                            1
                        } else if strength == 4 {
                            3
                        } else {
                            2
                        };
                        let hit = line < n && position >= edge - reach && position < edge + reach;
                        let snapshot = hit.then(|| {
                            let reads = (edge - n..edge + n)
                                .map(|a| {
                                    let (i, j) = if vertical { (a, v) } else { (u, a) };
                                    // Weak luma filtering loads p3/q3 but only
                                    // strength 4 can use them in a kernel.
                                    let role = if c == 0
                                        && strength < 4
                                        && (a == edge - n || a == edge + n - 1)
                                    {
                                        ReadRole::LoadedOnly
                                    } else {
                                        ReadRole::Kernel
                                    };
                                    SampleRead::new(
                                        (i as u32, j as u32),
                                        plane[j * stride + i].into(),
                                        role,
                                    )
                                })
                                .collect();
                            (u16::from(plane[v * stride + u]), reads)
                        });
                        let filter = match (vertical, c == 0) {
                            (true, true) => deblock_luma_edge_v,
                            (false, true) => deblock_luma_edge_h,
                            (true, false) => deblock_chroma_edge_v,
                            (false, false) => deblock_chroma_edge_h,
                        };
                        filter(
                            plane,
                            stride,
                            x,
                            y,
                            strength,
                            qp[c],
                            sh.slice_alpha_c0_offset,
                            sh.slice_beta_offset,
                        );
                        if let Some((before, reads)) = snapshot {
                            inputs.record(
                                c,
                                InputKind::Deblock {
                                    order,
                                    vertical,
                                    strength,
                                    edge: (x as u32, y as u32),
                                    before,
                                    after: plane[v * stride + u].into(),
                                },
                                reads,
                            );
                        }
                    }
                }
            }
        }
    }
}
