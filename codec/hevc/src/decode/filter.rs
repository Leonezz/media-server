//! In-loop filtering (§8.7). Both orientations modify the same picture.
//! SAO then reads the completed deblocked plane, never a previous SAO write.

use super::{
    Cell, Ctu, DecodeError, Frame, Motion, Result, Sao,
    coding::chroma_qp,
    trace::{Inputs, Sample, Stage},
};

// Table 8-12, entries below 16 and 18 respectively are zero.
fn beta(q: i32) -> i32 {
    match q.clamp(0, 51) {
        0..=15 => 0,
        q @ 16..=28 => q - 10,
        q => 2 * q - 38,
    }
}

fn tc(q: i32) -> i32 {
    const VALUES: [i32; 36] = [
        1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 9, 10, 11,
        13, 14, 16, 18, 20, 22, 24,
    ];
    if q < 18 {
        0
    } else {
        VALUES[(q.min(53) - 18) as usize]
    }
}

#[derive(Clone, Copy)]
struct Boundary {
    x: usize,
    y: usize,
    vertical: bool,
    strength: u8,
    qp: i32,
    beta_offset: i32,
    tc_offset: i32,
    bypass: [bool; 2],
}

impl Frame<'_, '_> {
    pub(super) fn apply_filters(&mut self) -> Result<()> {
        self.check()?;
        if let Some(w) = &mut self.watch {
            w.observer.stage(Stage::BeforeDeblocking, &self.image);
        }
        if self.map.ctus.iter().any(|v| v.deblock.is_some()) {
            self.deblock(true)?;
            self.deblock(false)?;
        }
        self.check()?;
        if let Some(w) = &mut self.watch {
            w.observer.stage(Stage::Deblocked, &self.image);
        }
        for plane in 0..self.image.component_count() {
            if self.map.ctus.iter().any(|v| v.sao[plane] != Sao::Off) {
                self.sao(plane)?;
            }
        }
        if let Some(w) = &mut self.watch {
            w.observer.stage(Stage::AfterSao, &self.image);
        }
        Ok(())
    }

    fn deblock(&mut self, vertical: bool) -> Result<()> {
        let (width, height) = (self.map.width, self.map.height);
        let (extent, lanes) = if vertical {
            (width, height)
        } else {
            (height, width)
        };
        // Parallel edges have disjoint input footprints. A sample can be
        // written once by each orientation; horizontal reads vertical output.
        let order = u64::from(!vertical);
        let grid = self.image.grid(1);
        let (across, along) = if vertical {
            (grid.x, grid.y)
        } else {
            (grid.y, grid.x)
        };
        for edge in (8..extent).step_by(8) {
            self.check()?;
            for lane in (0..lanes).step_by(4) {
                let (x, y) = if vertical { (edge, lane) } else { (lane, edge) };
                let Some(boundary) = self.boundary(x, y, vertical) else {
                    continue;
                };
                self.map.cell_mut(x, y).strength[usize::from(!vertical)] = boundary.strength;
                self.filter_segment(0, boundary, order);
                if self.image.has_chroma()
                    && boundary.strength == 2
                    && edge.is_multiple_of(8 << across)
                    && lane.is_multiple_of(4 << along)
                {
                    self.filter_segment(1, boundary, order);
                    self.filter_segment(2, boundary, order);
                }
            }
        }
        Ok(())
    }

    fn boundary(&self, x: usize, y: usize, vertical: bool) -> Option<Boundary> {
        let (px, py) = if vertical { (x - 1, y) } else { (x, y - 1) };
        let a = &self.map.ctus[self.map.address(px, py)];
        let b = &self.map.ctus[self.map.address(x, y)];
        let [beta_offset, tc_offset] = b.deblock?;
        if (a.tile != b.tile && !self.pps.loop_filter_across_tiles_enabled_flag)
            || (a.independent != b.independent && !b.loop_across_slices)
        {
            return None;
        }
        let p = self.map.cell(px, py);
        let q = self.map.cell(x, y);
        let edge = if vertical { x } else { y };
        let transform = edge.is_multiple_of(1 << q.cu_log2)
            || (q.tu_log2 != 0 && edge.is_multiple_of(1 << q.tu_log2));
        if !transform && (q.pu_edges & if vertical { 1 } else { 2 }) == 0 {
            return None;
        }
        let strength = if p.mode.intra() || q.mode.intra() {
            2
        } else if (transform && (p.cbf || q.cbf)) || self.motion_differs(a, p, b, q) {
            1
        } else {
            return None;
        };
        Some(Boundary {
            x,
            y,
            vertical,
            strength,
            qp: (i32::from(p.qp) + i32::from(q.qp) + 1) >> 1,
            beta_offset: 2 * i32::from(beta_offset),
            tc_offset: 2 * i32::from(tc_offset),
            // Palette samples skip deblocking on their own side only.
            // SAO still uses the actual transquant bypass flag (§8.7).
            bypass: [p, q].map(|cell| cell.bypass || cell.mode == super::Mode::Palette),
        })
    }

    fn motion_differs(&self, a: &Ctu, p: &Cell, b: &Ctu, q: &Cell) -> bool {
        let close = |i: usize, j: usize| match (p.motion[i], q.motion[j]) {
            (None, None) => true,
            (Some(Motion { index: u, mv: l }), Some(Motion { index: v, mv: r })) => {
                let lhs = self.picture.slices[a.segment].lists[i][usize::from(u)];
                let rhs = self.picture.slices[b.segment].lists[j][usize::from(v)];
                lhs == rhs && l[0].abs_diff(r[0]) < 4 && l[1].abs_diff(r[1]) < 4
            }
            _ => false,
        };
        // When both lists point to the same picture either pairing suffices.
        !((close(0, 0) && close(1, 1)) || (close(0, 1) && close(1, 0)))
    }

    fn filter_segment(&mut self, c: usize, b: Boundary, order: u64) {
        let grid = self.image.grid(c);
        let (x, y) = grid.point((b.x, b.y));
        let stride = self.image.stride(c);
        let step = if b.vertical { 1 } else { stride };
        let along = if b.vertical { stride } else { 1 };
        let base = y * stride + x;
        let scale = 1 << (self.image.bit_depth - 8);
        let max = self.image.max();
        let qp = if c == 0 {
            b.qp
        } else {
            let offset = if c == 1 {
                self.pps.pps_cb_qp_offset
            } else {
                self.pps.pps_cr_qp_offset
            };
            chroma_qp(b.qp + offset as i32, self.image.chroma_format)
        };
        let beta = beta(qp + b.beta_offset) * scale;
        let tc = tc(qp + 2 * (i32::from(b.strength) - 1) + b.tc_offset) * scale;
        let plane = &mut self.image.planes[c];
        let mut lines = [[0i32; 8]; 4];
        let columns = if c == 0 { 0..8 } else { 2..6 };
        for (i, line) in lines.iter_mut().enumerate() {
            for j in columns.clone() {
                line[j] = i32::from(plane[base + i * along + j * step - 4 * step]);
            }
        }
        let before = lines;
        if c == 0 {
            filter_luma(&mut lines, beta, tc, max);
        } else {
            for [_, _, p1, p0, q0, q1, _, _] in &mut lines {
                let delta = (((4 * (*q0 - *p0) + *p1 - *q1) + 4) >> 3).clamp(-tc, tc);
                *p0 = (*p0 + delta).clamp(0, max);
                *q0 = (*q0 - delta).clamp(0, max);
            }
        }
        let modified = if c == 0 { 1..7 } else { 3..5 };
        for (i, line) in lines.iter().enumerate() {
            for j in modified.clone() {
                if !b.bypass[usize::from(j >= 4)] {
                    plane[base + i * along + j * step - 4 * step] = line[j] as u16;
                }
            }
        }
        if let Some(w) = &mut self.watch {
            let (sx, sy) = grid.point(w.point);
            let (i, j) = if b.vertical {
                (sy.wrapping_sub(y), (sx + 4).wrapping_sub(x))
            } else {
                (sx.wrapping_sub(x), (sy + 4).wrapping_sub(y))
            };
            if i < 4 && modified.contains(&j) && !b.bypass[usize::from(j >= 4)] {
                let mut samples = [Sample::default(); 32];
                let mut count = 0;
                for (lane, values) in before.iter().enumerate() {
                    for col in columns.clone() {
                        let index = base + lane * along + col * step - 4 * step;
                        samples[count] = Sample {
                            at: (index % stride, index / stride),
                            value: values[col] as u16,
                        };
                        count += 1;
                    }
                }
                w.observer.inputs(
                    c,
                    Inputs::Deblock {
                        vertical: b.vertical,
                        edge: (x, y),
                        order,
                        strength: b.strength,
                        before: before[i][j] as u16,
                        after: plane[sy * stride + sx],
                        samples: &samples[..count],
                    },
                );
            }
        }
    }

    fn sao(&mut self, c: usize) -> Result<()> {
        let stride = self.image.stride(c);
        let max = self.image.max();
        let grid = self.image.grid(c);
        let depth = self.image.bit_depth;
        let height = self.image.height >> grid.y;
        let size = 1usize << self.sps.ctb_log2;
        let (ctb_w, ctb_h) = grid.point((size, size));
        let mut output = self.image.planes[c].clone();
        let get = |x: usize, y: usize| Sample {
            at: (x, y),
            value: self.image.planes[c][y * stride + x],
        };
        for (addr, ctu) in self.map.ctus.iter().enumerate() {
            if (self.cancelled)() {
                return Err(DecodeError::Cancelled);
            }
            let mode = ctu.sao[c];
            if mode == Sao::Off {
                continue;
            }
            let x0 = addr % self.map.cols * ctb_w;
            let y0 = addr / self.map.cols * ctb_h;
            let neighbor = |x: isize, y: isize| {
                if x as usize >= stride || y as usize >= height {
                    return None;
                }
                let (x, y) = (x as usize, y as usize);
                let other = &self.map.ctus[self.map.address(x << grid.x, y << grid.y)];
                if ctu.tile != other.tile && !self.pps.loop_filter_across_tiles_enabled_flag {
                    return None;
                }
                if ctu.independent != other.independent {
                    let later = if ctu.independent > other.independent {
                        ctu
                    } else {
                        other
                    };
                    if !later.loop_across_slices {
                        return None;
                    }
                }
                Some(get(x, y))
            };
            for y in y0..(y0 + ctb_h).min(height) {
                for x in x0..(x0 + ctb_w).min(stride) {
                    if self.map.cell(x << grid.x, y << grid.y).bypass {
                        continue;
                    }
                    let center = get(x, y);
                    let v = i32::from(center.value);
                    let mut nearby = [Sample::default(); 2];
                    let (edge_class, offset) = match mode {
                        Sao::Off => continue,
                        Sao::Band { start, offsets } => {
                            let band = ((v >> (depth - 5)) - i32::from(start)) & 31;
                            (None, offsets.get(band as usize).copied().unwrap_or(0))
                        }
                        Sao::Edge { class, offsets } => {
                            let (dx, dy) =
                                [(-1, 0), (0, -1), (-1, -1), (1, -1)][usize::from(class)];
                            let (xx, yy) = (x as isize, y as isize);
                            let Some(a) = neighbor(xx + dx, yy + dy) else {
                                continue;
                            };
                            let Some(b) = neighbor(xx - dx, yy - dy) else {
                                continue;
                            };
                            nearby = [a, b];
                            let score = (v - i32::from(a.value)).signum()
                                + (v - i32::from(b.value)).signum();
                            let delta = match score {
                                -2 => offsets[0],
                                -1 => offsets[1],
                                1 => offsets[2],
                                2 => offsets[3],
                                _ => 0,
                            };
                            (Some(class), delta)
                        }
                    };
                    let after = (v + i32::from(offset)).clamp(0, max) as u16;
                    output[y * stride + x] = after;
                    if let Some(w) = &mut self.watch
                        && grid.point(w.point) == (x, y)
                    {
                        w.observer.inputs(
                            c,
                            Inputs::Sao {
                                edge_class,
                                offset,
                                center,
                                after,
                                neighbors: if edge_class.is_some() { &nearby } else { &[] },
                            },
                        );
                    }
                }
            }
        }
        self.image.planes[c] = output;
        Ok(())
    }
}

fn filter_luma(lines: &mut [[i32; 8]; 4], beta: i32, tc: i32, max: i32) {
    let curvature = |[_, p2, p1, p0, q0, q1, q2, _]: [i32; 8]| {
        [(p2 - 2 * p1 + p0).abs(), (q2 - 2 * q1 + q0).abs()]
    };
    let [p0, q0] = curvature(lines[0]);
    let [p3, q3] = curvature(lines[3]);
    let (dp, dq) = (p0 + p3, q0 + q3);
    if dp + dq >= beta {
        return;
    }
    let strong = |[p3, _, _, p0, q0, _, _, q3]: [i32; 8], d: i32| {
        2 * d < beta >> 2
            && (p3 - p0).abs() + (q0 - q3).abs() < beta >> 3
            && (p0 - q0).abs() < (5 * tc + 1) >> 1
    };
    let wide = strong(lines[0], p0 + q0) && strong(lines[3], p3 + q3);
    let threshold = (beta + (beta >> 1)) >> 3;
    for line in lines {
        let [p3, p2, p1, p0, q0, q1, q2, q3] = *line;
        if wide {
            let clip = |v: i32, t: i32| t.clamp(v - 2 * tc, v + 2 * tc);
            line[1] = clip(p2, (2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3);
            line[2] = clip(p1, (p2 + p1 + p0 + q0 + 2) >> 2);
            line[3] = clip(p0, (p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3);
            line[4] = clip(q0, (p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3);
            line[5] = clip(q1, (p0 + q0 + q1 + q2 + 2) >> 2);
            line[6] = clip(q2, (p0 + q0 + q1 + 3 * q2 + 2 * q3 + 4) >> 3);
        } else {
            let delta = (9 * (q0 - p0) - 3 * (q1 - p1) + 8) >> 4;
            if delta.abs() >= 10 * tc {
                continue;
            }
            let d = delta.clamp(-tc, tc);
            line[3] = (p0 + d).clamp(0, max);
            line[4] = (q0 - d).clamp(0, max);
            let half = tc >> 1;
            if dp < threshold {
                let d1 = ((((p2 + p0 + 1) >> 1) - p1 + d) >> 1).clamp(-half, half);
                line[2] = (p1 + d1).clamp(0, max);
            }
            if dq < threshold {
                let d1 = ((((q2 + q0 + 1) >> 1) - q1 - d) >> 1).clamp(-half, half);
                line[5] = (q1 + d1).clamp(0, max);
            }
        }
    }
}
