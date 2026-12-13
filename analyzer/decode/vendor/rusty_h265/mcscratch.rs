// Adapted from rusty_h265 1.0.0 (Mata Network), src/mcscratch.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE.
//! Motion-compensation scratch and the weighted-prediction write-out.
//!
//! The interpolation kernels live in `rusty_h265-accel`; what stays here is
//! the geometry around them — reusable scratch so no prediction unit
//! allocates, an edge-extended footprint for blocks whose filter support
//! leaves the picture (§8.5.3.3.2), and explicit weighted prediction
//! (§8.5.3.3.4.3), which is rare enough not to want a kernel.

use rusty_h265::frame::Plane;
use rusty_h265::accel as rusty_h265_accel;
use rusty_h265::slice::WeightEntry;

/// Largest luma prediction block, and the filter margin around it.
const MAX_PB: usize = 64;
const MAX_MARGIN: usize = 7;

/// Buffers reused by every prediction unit in a slice.
///
/// Before this existed, each prediction unit allocated three `Vec`s per plane
/// plus an interpolation temporary — in the function that is 61 % of decode.
pub(crate) struct McScratch {
    /// The 14-bit intermediate for each reference list.
    pub pred: [Vec<i16>; 2],
    /// The horizontal pass's output, consumed by the vertical pass.
    pub tmp: Vec<i16>,
    /// Edge-extended footprint, for blocks that reach outside the picture.
    pub pad: Vec<u16>,
}

impl McScratch {
    pub fn new() -> Self {
        Self {
            pred: [vec![0; MAX_PB * MAX_PB], vec![0; MAX_PB * MAX_PB]],
            tmp: vec![0; MAX_PB * (MAX_PB + MAX_MARGIN)],
            pad: vec![0; (MAX_PB + MAX_MARGIN) * (MAX_PB + MAX_MARGIN) + rusty_h265_accel::pixel::PAD_SLACK],
        }
    }
}

/// The Cb and Cr filter footprints of one prediction unit, as
/// `accel::mc::interp_chroma2` takes them: slices of the reference planes at
/// `inner` when the footprint is inside the picture, and otherwise
/// edge-extended copies in the two halves of `pad`. The chroma planes share
/// their geometry, so one interior answer serves both.
pub(crate) fn chroma_pair_src<'a>(planes: &'a [Plane; 3], inner: Option<usize>, x0: i32, y0: i32, fw: usize, fh: usize, pad: &'a mut [u16]) -> [(&'a [u16], usize); 2] {
    match inner {
        Some(o) => [(&planes[1].data[o..], planes[1].stride), (&planes[2].data[o..], planes[2].stride)],
        None => {
            if rusty_h265_accel::census::ALWAYS {
                rusty_h265_accel::census::bump(&rusty_h265_accel::census::MC_EDGE_PAD, 2);
            }
            let (a, b) = pad.split_at_mut(fw * fh + rusty_h265_accel::pixel::PAD_SLACK);
            let (p1, p2) = (&planes[1], &planes[2]);
            debug_assert!(p1.stride == p2.stride && p1.width == p2.width && p1.height == p2.height);
            rusty_h265_accel::pixel::pad_footprint2(a, b, &p1.data, &p2.data, p1.stride, p1.width, p1.height, x0, y0, fw, fh);
            [(&*a, fw), (&*b, fw)]
        }
    }
}

/// Copies the `fw × fh` footprint at (`x0`, `y0`) out of `plane` into `pad`
/// (see [`McScratch::pad`]). A free function over the buffer rather than a
/// method, so a caller holding the scratch's other fields by `&mut` can call
/// it.
pub(crate) fn pad_footprint(pad: &mut [u16], plane: &Plane, x0: i32, y0: i32, fw: usize, fh: usize) {
    // `pad` is built at the largest footprint HEVC can ask for -- a 64x64
    // prediction block plus the 7-tap margin, which is exactly
    // `(64 + 7) * (64 + 7)` -- so this can only ever be a no-op. It is a
    // `debug_assert` rather than a runtime resize so the release path does
    // not carry a compare and a call to `Vec::resize` it can never take.
    // `scratch_holds_the_largest_block` is the test that keeps it true.
    debug_assert!(pad.len() >= fw * fh + rusty_h265_accel::pixel::PAD_SLACK, "pad footprint {fw}x{fh} exceeds the scratch");
    rusty_h265_accel::pixel::pad_footprint(pad, &plane.data, plane.stride, plane.width, plane.height, x0, y0, fw, fh);
}

/// §8.5.3.3.4.3 explicit weighted prediction, uni or bi.
#[allow(clippy::too_many_arguments)]
pub(crate) fn weighted_write(
    dst: &mut [u16],
    dst_stride: usize,
    pred: &[Vec<i16>; 2],
    used: [bool; 2],
    e0: Option<&WeightEntry>,
    e1: Option<&WeightEntry>,
    denom: u32,
    c: usize,
    w: usize,
    h: usize,
    bit_depth: u8,
) {
    let max = (1i32 << bit_depth) - 1;
    let shift1 = 14i32 - bit_depth as i32;
    let log2wd = denom as i32 + shift1;
    let wt = |e: Option<&WeightEntry>| -> (i32, i32) {
        match e {
            Some(e) if c == 0 => (e.luma_weight, e.luma_offset),
            Some(e) => (e.chroma_weight[c - 1], e.chroma_offset[c - 1]),
            None => (1 << denom, 0),
        }
    };
    match (used[0], used[1]) {
        (true, true) => {
            let (w0, o0) = wt(e0);
            let (w1, o1) = wt(e1);
            rusty_h265::accel::pixel::weighted_bi(dst, dst_stride, &pred[0], &pred[1], w, h, w0, w1, (o0 + o1 + 1) << log2wd, log2wd, max);
        }
        (used0, _) => {
            let l = usize::from(!used0);
            let (wv, ov) = wt(if used0 { e0 } else { e1 });
            rusty_h265::accel::pixel::weighted_uni(dst, dst_stride, &pred[l], w, h, wv, ov, log2wd, max);
        }
    }
}
