//! Observe the actual kernel arguments, including the edge-extended scratch
//! buffer. Verify the signed intermediate before weighting or bi-prediction.

use analyzer_core::model::PictureGeometry;
use analyzer_playback::dependencies::{InputKind, ReadRole, SampleRead};
use rusty_h265::{
    accel::{
        deblock::luma_edge_scalar,
        mc::{CHROMA_FILTER, LUMA_FILTER},
    },
    decoder::{CurrentPicture, FilterScratch},
    filters::apply_in_loop_filters,
    frame::Picture,
    tables::{BETA_TABLE, CHROMA_QP_420, TC_TABLE},
};

use crate::{dependencies::InputCapture, prediction::rect};

pub(super) struct Interpolation<'a> {
    pub reference: &'a Picture,
    pub list: usize,
    pub slot: usize,
    pub motion: [i16; 2],
    pub block: (usize, usize, usize),
    pub origin: (i32, i32),
    pub phase: (usize, usize),
    pub src: &'a [u16],
    pub stride: usize,
    pub pred: &'a [i16],
}

impl Interpolation<'_> {
    pub fn observe(&self, inputs: &mut InputCapture, c: usize) {
        let Some(&Some(frame)) = inputs.slots[self.list].get(self.slot) else {
            return inputs.fail(c, "Unresolved HEVC reference");
        };
        let Some((x, y)) = inputs.selected(c) else {
            return;
        };
        let (xb, yb, width) = self.block;
        let (u, v) = (x as usize - xb, y as usize - yb);
        let (fx, fy) = self.phase;
        let filter = |f: usize| -> &[i16] {
            if c == 0 {
                &LUMA_FILTER[f]
            } else {
                &CHROMA_FILTER[f]
            }
        };
        let plane = &self.reference.planes[c];
        let depth = self.reference.bit_depth_luma;
        let m = if c == 0 { 3 } else { 1 };
        let mut reads = Vec::new();
        let mut sum = 0;
        // Zero coefficients do not contribute, regardless of SIMD load width.
        // Each row is truncated before applying the vertical coefficients.
        for (j, &cy) in filter(fy).iter().enumerate().filter(|&(_, &k)| k != 0) {
            let mut row = 0;
            for (i, &cx) in filter(fx).iter().enumerate().filter(|&(_, &k)| k != 0) {
                let value = self.src[(v + j) * self.stride + u + i];
                let rx = self.origin.0 + (u + i) as i32 - m;
                let ry = self.origin.1 + (v + j) as i32 - m;
                let sx = rx.clamp(0, plane.width as i32 - 1);
                let sy = ry.clamp(0, plane.height as i32 - 1);
                if value != plane.get(sx as usize, sy as usize) {
                    return inputs.fail(c, "HEVC padded sample disagrees with the reference");
                }
                let mut read =
                    SampleRead::new((sx as u32, sy as u32), value, ReadRole::Fir([cx, cy]));
                read.extended_from = ((sx, sy) != (rx, ry)).then_some((rx, ry));
                reads.push(read);
                row += i32::from(cx) * i32::from(value);
            }
            sum += (row >> (depth - 8)) * i32::from(cy);
        }
        let interpolated = i32::from(self.pred[v * width + u]);
        if sum >> 6 != interpolated {
            return inputs.fail(c, "HEVC filter taps disagree with the interpolation kernel");
        }
        let (left, top, w, h) = self.reference.crop;
        let geometry = PictureGeometry {
            crop: rect(left, top, w, h),
            coded_width: self.reference.width() as u32,
            coded_height: self.reference.height() as u32,
        };
        inputs.record(
            c,
            InputKind::Inter {
                list: self.list,
                slot: self.slot,
                frame,
                geometry,
                motion_qpel: self.motion,
                phase: [fx as u8, fy as u8],
                denominator: if c == 0 { 4 } else { 8 },
                interpolated,
                fractional_bits: 14 - depth,
            },
            reads,
        );
    }
}

/// Observe the picture between vertical and horizontal passes. One all-zero
/// strength grid masks the inactive direction. Restore both grids before
/// inspecting cancellation or allowing the block map to consume them.
pub(super) fn deblock(
    cur: &mut CurrentPicture,
    scratch: &mut FilterScratch,
    inputs: &mut InputCapture,
) {
    let mut off = vec![0; cur.state.bs_h.len()];
    for vertical in [true, false] {
        for c in 0..3 {
            edge(cur, inputs, c, vertical);
        }
        let inactive = |cur: &mut CurrentPicture, empty: &mut Vec<u8>| {
            let grid = if vertical {
                &mut cur.state.bs_h
            } else {
                &mut cur.state.bs_v
            };
            std::mem::swap(grid, empty);
        };
        inactive(cur, &mut off);
        apply_in_loop_filters(cur, scratch);
        inactive(cur, &mut off);
        for (c, pl) in cur.pic.planes.iter().enumerate() {
            let Some((u, v)) = inputs.selected(c) else {
                continue;
            };
            inputs.check_edge(c, vertical, pl.get(u as usize, v as usize));
        }
    }
}

// The backend dispatches one edge per eight component samples. The luma
// decision uses both ends of a four-line segment. A chroma lane is independent.
fn edge(cur: &CurrentPicture, inputs: &mut InputCapture, c: usize, vertical: bool) {
    let Some((x, y)) = inputs.selected(c) else {
        return;
    };
    let luma = c == 0;
    let s = usize::from(!luma);
    let (across, along) = if vertical { (x, y) } else { (y, x) };
    let edge = (across as usize + 4) / 8 * 8;
    let reach = if luma { 3 } else { 1 };
    if edge == 0 || !(edge - reach..edge + reach).contains(&(across as usize)) {
        return;
    }
    let lines = 4 >> s;
    let base = along as usize / lines * lines;
    let xy = |a, b| if vertical { (a, b) } else { (b, a) };
    let (ex, ey) = xy(edge, base);
    let pl = &cur.pic.planes[c];
    if ex >= pl.width || ey >= pl.height {
        return;
    }
    let st = &cur.state;
    let q = st.idx4(ex << s, ey << s);
    let p = q - if vertical { 1 } else { st.w4 };
    let strength = if vertical { st.bs_v[q] } else { st.bs_h[q] };
    if strength == 0 || (!luma && strength != 2) {
        return;
    }
    let no_p = st.cell[p].filter_bypass != 0;
    let no_q = st.cell[q].filter_bypass != 0;
    if if (across as usize) < edge { no_p } else { no_q } {
        return;
    }
    let flags = st.ctb_filter[st.ctb_of(ex << s, ey << s)];
    let qp = (i32::from(st.cell[p].qp_y) + i32::from(st.cell[q].qp_y) + 1) >> 1;
    let depth = cur.pic.bit_depth_luma;
    let max = (1 << depth) - 1;
    let scale = |v: u8| i32::from(v) << (depth - 8);
    let tc = |qp: i32| {
        let i = qp + 2 * (i32::from(strength) - 1) + 2 * i32::from(flags.tc_offset_div2);
        scale(TC_TABLE[i.clamp(0, 53) as usize])
    };
    let mut reads = Vec::new();
    let mut segment = [0u16; 32];
    let radius = if luma { 4 } else { 2 };
    let first = if luma { base } else { along as usize };
    let count = if luma { 4 } else { 1 };
    for line in first..first + count {
        for i in edge - radius..edge + radius {
            let (u, v) = xy(i, line);
            let val = pl.get(u, v);
            segment[reads.len()] = val;
            reads.push(SampleRead::new((u as u32, v as u32), val, ReadRole::Kernel));
        }
    }
    let before = pl.get(x as usize, y as usize);
    let after = if luma {
        let i = (qp + 2 * i32::from(flags.beta_offset_div2)).clamp(0, 51);
        // Transpose horizontal segments into the same compact vertical buffer.
        luma_edge_scalar(
            &mut segment,
            8,
            4,
            0,
            0,
            scale(BETA_TABLE[i as usize]),
            tc(qp),
            no_p,
            no_q,
            max,
        );
        segment[(along as usize - base) * 8 + across as usize + 4 - edge]
    } else {
        let off = if c == 1 {
            cur.pps.cb_qp_offset
        } else {
            cur.pps.cr_qp_offset
        };
        let qpc = match qp + off {
            i if i < 0 => i,
            i if i > 57 => i - 6,
            i => i32::from(CHROMA_QP_420[i as usize]),
        };
        let [p1, p0, q0, q1] = [segment[0], segment[1], segment[2], segment[3]].map(i32::from);
        let limit = tc(qpc);
        let delta = ((4 * (q0 - p0) + p1 - q1 + 4) >> 3).clamp(-limit, limit);
        (if (across as usize) < edge {
            p0 + delta
        } else {
            q0 - delta
        })
        .clamp(0, max) as u16
    };
    inputs.record(
        c,
        InputKind::Deblock {
            vertical,
            edge: (ex as u32, ey as u32),
            strength,
            order: u64::from(!vertical),
            before,
            after,
        },
        reads,
    );
}

/// SAO reads the unmodified deblocked plane, including neighbors in other
/// CTUs only when the later slice permits it. Classification can yield zero.
pub(super) fn sao(cur: &CurrentPicture, inputs: &mut InputCapture) {
    let st = &cur.state;
    for (c, pl) in cur.pic.planes.iter().enumerate() {
        let Some((x, y)) = inputs.selected(c) else {
            continue;
        };
        let s = usize::from(c != 0);
        let (xl, yl) = ((x as usize) << s, (y as usize) << s);
        let ct = st.ctb_of(xl, yl);
        let params = st.sao[ct][c];
        if params.type_idx == 0 || st.cell[st.idx4(xl, yl)].filter_bypass != 0 {
            continue;
        }
        let depth = cur.pic.bit_depth_luma;
        let before = pl.get(x as usize, y as usize);
        let mut reads = vec![SampleRead::new((x, y), before, ReadRole::Center)];
        let mut edge_class = None;
        let offset = if params.type_idx == 1 {
            let band = before >> (depth - 5);
            let index = (band + 32 - u16::from(params.aux)) % 32;
            params.offset.get(index as usize).copied().unwrap_or(0)
        } else {
            edge_class = Some(params.aux);
            let (dx, dy) = match params.aux {
                0 => (1, 0),
                1 => (0, 1),
                2 => (1, 1),
                _ => (-1, 1),
            };
            let neighbor = |sign: i32| {
                let a = x.checked_add_signed(dx * sign)?;
                let b = y.checked_add_signed(dy * sign)?;
                if a as usize >= pl.width || b as usize >= pl.height {
                    return None;
                }
                let n = st.ctb_of((a as usize) << s, (b as usize) << s);
                if ct != n {
                    if st.slice_addr[n] < 0
                        || (st.tile_id[n] != st.tile_id[ct]
                            && !cur.pps.loop_filter_across_tiles_enabled)
                    {
                        return None;
                    }
                    let order = |i| {
                        st.zs[st.idx4((i % st.ctb_w) << st.log2_ctb, (i / st.ctb_w) << st.log2_ctb)]
                    };
                    let later = if order(n) < order(ct) { ct } else { n };
                    if st.slice_addr[n] != st.slice_addr[ct]
                        && !st.ctb_filter[later].lf_across_slices
                    {
                        return None;
                    }
                }
                Some(SampleRead::new(
                    (a, b),
                    pl.get(a as usize, b as usize),
                    ReadRole::SaoNeighbor,
                ))
            };
            let (Some(a), Some(b)) = (neighbor(-1), neighbor(1)) else {
                continue;
            };
            reads.extend([a, b]);
            let sign = |v: u16| (i32::from(before) - i32::from(v)).signum();
            let [a0, a1, a2, a3] = params.offset;
            [a0, a1, 0, a2, a3][(2 + sign(a.value) + sign(b.value)) as usize]
        };
        let after = (i32::from(before) + i32::from(offset)).clamp(0, (1 << depth) - 1) as u16;
        inputs.record(
            c,
            InputKind::Sao {
                edge_class,
                offset,
                before,
                after,
            },
            reads,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameId;
    use rusty_h265::accel::mc::{Out, interp_chroma, interp_luma};

    #[test]
    fn every_hevc_phase_matches_the_signed_prediction_at_native_depth() {
        let geometry = PictureGeometry {
            crop: rect(0, 0, 32, 32),
            coded_width: 32,
            coded_height: 32,
        };
        for depth in [8, 10, 12] {
            let mut picture = Picture::new(32, 32, 1, depth, depth);
            for c in 0..3 {
                let plane = &mut picture.planes[c];
                for (i, v) in plane.data.iter_mut().enumerate() {
                    *v = ((i * 173 + i * i * 27) % (1 << depth)) as u16;
                }
                let stride = plane.stride;
                let (m, scale) = if c == 0 { (3, 4) } else { (1, 8) };
                let interp = if c == 0 { interp_luma } else { interp_chroma };
                for fx in 0..scale {
                    for fy in 0..scale {
                        let src = &picture.planes[c].data;
                        let mut pred = [0; 64];
                        let mut tmp = vec![0; 1024];
                        interp(
                            src,
                            stride,
                            fx,
                            fy,
                            8,
                            8,
                            depth,
                            &mut pred,
                            &mut tmp,
                            Out::Pred,
                        );
                        let point = if c == 0 { (3, 4) } else { (6, 8) };
                        let mut inputs = InputCapture::new(
                            point,
                            geometry,
                            &[vec![Some(FrameId(1))], vec![]],
                            depth,
                            analyzer_playback::PlaneLayout::Yuv420,
                        );
                        Interpolation {
                            reference: &picture,
                            list: 0,
                            slot: 0,
                            motion: [fx as i16 + m * scale as i16, fy as i16 + m * scale as i16],
                            block: (0, 0, 8),
                            origin: (m.into(), m.into()),
                            phase: (fx, fy),
                            src,
                            stride,
                            pred: &pred,
                        }
                        .observe(&mut inputs, c);
                        assert_eq!(
                            inputs.plane(c).issue,
                            None,
                            "plane {c}, depth {depth}, phase ({fx}, {fy})"
                        );
                        assert_eq!(inputs.plane(c).groups.len(), 1);
                        if fx + fy == 0 {
                            assert_eq!(inputs.plane(c).groups[0].reads.len(), 1);
                        }
                    }
                }
            }
        }
    }
}
