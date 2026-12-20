//! Expand just one point of the intra predictor. Only retained observations
//! can identify unavailable neighbors, tile edges and recursive filter inputs.
use super::{predict::Probe, transform};
use analyzer_playback::{
    dependencies::{ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::Component,
    regions::{EvidenceError, PredictorInputs},
};
use codec_av1::decode::intra::{
    D67_PRED, DC_PRED, Direction, H_PRED, II_DC_PRED, II_H_PRED, II_V_PRED, INTRA_EDGE_KERNEL,
    INTRA_FILTER_TAPS, MODE_TO_ANGLE, SMOOTH_H_PRED, SMOOTH_PRED, SMOOTH_V_PRED, UV_CFL_PRED,
    V_PRED, edge_filter_strength, round2, round2_signed, sm_weights, use_upsample,
};
use codec_av1::decode::tiles::Edges;

fn inputs(component: Component) -> PredictorInputs {
    PredictorInputs {
        component,
        picture: None,
        prediction: None,
        motion: None,
        note: None,
        reads: Vec::new(),
        defaults: Vec::new(),
        source_patch: None,
    }
}

struct Neighbors<'a> {
    probe: &'a Probe<'a>,
    rect: BlockRect,
    edges: Edges,
    last: [i32; 2],
    out: PredictorInputs,
}

impl Probe<'_> {
    pub(super) fn intra(&self, expected: u16) -> Result<Vec<PredictorInputs>, EvidenceError> {
        let b = self.leaf;
        let sub = usize::from(self.plane != 0);
        let mut edges = self.tx.edges;
        let (mode, rect) = if let Some(ii) = b.interintra {
            let mode = match ii {
                II_DC_PRED => DC_PRED,
                II_V_PRED => V_PRED,
                II_H_PRED => H_PRED,
                _ => SMOOTH_PRED,
            };
            [edges.left, edges.above] = b.available[sub];
            (
                mode,
                BlockRect {
                    x: (u32::from(b.x) >> (2 + sub)) * 4,
                    y: (u32::from(b.y) >> (2 + sub)) * 4,
                    width: (u32::from(b.width) >> sub).max(4),
                    height: (u32::from(b.height) >> sub).max(4),
                },
            )
        } else {
            (b.modes[sub], transform(self.tx))
        };
        let h = &self.map.header;
        let mut n = Neighbors {
            probe: self,
            rect,
            edges,
            last: [h.mi_cols, h.mi_rows].map(|v| ((v * 4) >> sub) as i32 - 1),
            out: inputs(Component::ALL[self.plane]),
        };
        let (x, y) = self.point;
        let (j, i) = ((x - rect.x) as i32, (y - rect.y) as i32);
        let mut extra = None;
        let value = if !b.inter && b.palette[sub] != 0 {
            let idx = self.cell.palette_index;
            if idx >= b.palette[sub] {
                return Err(EvidenceError::Unverified);
            }
            let entry = self.cell.palette_value;
            n.out.note = Some(format!("Palette[{idx}] = {entry}"));
            i32::from(entry)
        } else if self.plane == 0
            && let Some(idx) = b.filter_intra
        {
            n.recursive(i, j, idx)
        } else if mode == UV_CFL_PRED && self.plane != 0 {
            let dc = n.dc();
            n.out.note = Some(format!("DC = {dc}"));
            let (value, luma) = n.cfl(dc);
            extra = Some(luma);
            value
        } else {
            match mode {
                DC_PRED => n.dc(),
                V_PRED..=D67_PRED => {
                    let delta = if b.inter {
                        0
                    } else {
                        i32::from(b.angles[sub]) * 3
                    };
                    n.directional(i, j, MODE_TO_ANGLE[mode as usize] + delta)
                }
                SMOOTH_PRED | SMOOTH_H_PRED | SMOOTH_V_PRED => n.smooth(i, j, mode),
                _ => n.paeth(i, j),
            }
        };
        if value != i32::from(expected) {
            return Err(EvidenceError::Unverified);
        }
        let mut data = vec![n.out];
        data.extend(extra);
        Ok(data)
    }
}

impl Neighbors<'_> {
    fn fallback(&mut self, role: ReadRole, offset: i32) -> i32 {
        let v = (1 << (self.probe.s.before.bit_depth - 1)) + offset;
        if !self.out.defaults.contains(&(role, v as u16)) {
            self.out.defaults.push((role, v as u16));
        }
        v
    }

    // k=-1 is the shared corner. Keep the requested coordinate when a
    // directional projection extends past the available top or left edge.
    fn edge(&mut self, top: bool, k: i32) -> i32 {
        let e = self.edges;
        let (x, y) = (self.rect.x as i32, self.rect.y as i32);
        let (w, h) = (self.rect.width as i32, self.rect.height as i32);
        let want = if top { (x + k, y - 1) } else { (x - 1, y + k) };
        let (role, (a, b)) = if k < 0 && e.above && e.left {
            (ReadRole::Corner, (x - 1, y - 1))
        } else if e.above && (top || !e.left) {
            let limit = self.last[0].min(x + if e.top_right { 2 * w } else { w } - 1);
            (
                ReadRole::Top,
                ((x + if top { k.max(0) } else { 0 }).min(limit), y - 1),
            )
        } else if e.left {
            let limit = self.last[1].min(y + if e.bottom_left { 2 * h } else { h } - 1);
            (
                ReadRole::Left,
                (x - 1, (y + if top { 0 } else { k.max(0) }).min(limit)),
            )
        } else if k < 0 {
            return self.fallback(ReadRole::Corner, 0);
        } else if top {
            return self.fallback(ReadRole::Top, -1);
        } else {
            return self.fallback(ReadRole::Left, 1);
        };
        let value = self.probe.s.before.planes[self.probe.plane].at(a as usize, b as usize);
        let mut read = SampleRead::new((a as u32, b as u32), value, role);
        read.extended_from = ((a, b) != want).then_some(want);
        if !self.out.reads.contains(&read) {
            self.out.reads.push(read);
        }
        i32::from(value)
    }

    fn dc(&mut self) -> i32 {
        let mut count = 0;
        let mut sum = 0;
        for (top, available, n) in [
            (true, self.edges.above, self.rect.width),
            (false, self.edges.left, self.rect.height),
        ] {
            if available {
                count += n as i32;
                for k in 0..n {
                    sum += self.edge(top, k as i32);
                }
            }
        }
        if count == 0 {
            self.fallback(ReadRole::Center, 0)
        } else {
            (sum + count / 2) / count
        }
    }

    fn paeth(&mut self, i: i32, j: i32) -> i32 {
        let (l, t, c) = (self.edge(false, i), self.edge(true, j), self.edge(true, -1));
        let base = l + t - c;
        [l, t, c]
            .into_iter()
            .min_by_key(|v| (base - v).abs())
            .unwrap()
    }

    fn smooth(&mut self, i: i32, j: i32, mode: u8) -> i32 {
        let (w, h) = (self.rect.width, self.rect.height);
        let mut sum = 0;
        if mode != SMOOTH_H_PRED {
            let v = sm_weights(h.ilog2())[i as usize];
            sum += v * self.edge(true, j) + (256 - v) * self.edge(false, h as i32 - 1);
        }
        if mode != SMOOTH_V_PRED {
            let v = sm_weights(w.ilog2())[j as usize];
            sum += v * self.edge(false, i) + (256 - v) * self.edge(true, w as i32 - 1);
        }
        round2(sum, if mode == SMOOTH_PRED { 9 } else { 8 })
    }

    fn recursive(&mut self, i: i32, j: i32, mode: u8) -> i32 {
        let row = i & !1;
        let col = j & !3;
        let taps = &INTRA_FILTER_TAPS[mode as usize][(i % 2 * 4 + j % 4) as usize];
        let mut sum = 0;
        for (k, &weight) in taps.iter().enumerate() {
            if weight == 0 {
                continue;
            }
            let (a, b) = if k < 5 {
                (col + k as i32 - 1, row - 1)
            } else {
                (col - 1, row + k as i32 - 5)
            };
            let v = if b < 0 {
                self.edge(true, a)
            } else if a < 0 {
                self.edge(false, b)
            } else {
                let at = (self.rect.x + a as u32, self.rect.y + b as u32);
                let plane = self.probe.plane;
                let stride = self.probe.s.before.planes[plane].stride;
                let prior = self.probe.s.reconstruction.cells[plane]
                    [at.1 as usize * stride + at.0 as usize]
                    .prediction;
                self.out
                    .reads
                    .push(SampleRead::new(at, prior, ReadRole::Kernel));
                i32::from(prior)
            };
            sum += weight * v;
        }
        self.out.note = Some(format!("Filter Intra · 4×2 · {:?}", taps));
        round2_signed(sum, 4).clamp(0, self.probe.max())
    }

    fn cfl(&self, dc: i32) -> (i32, PredictorInputs) {
        let mut luma = inputs(Component::Y);
        let alpha = i32::from(self.probe.leaf.cfl[self.probe.plane - 1]);
        let plane = &self.probe.s.before.planes[0];
        let [mx, my] = self.edges.max_luma.map(|v| v.saturating_sub(2));
        let (mut total, mut selected) = (0, 0);
        let r = self.rect;
        luma.reads.reserve_exact((r.width * r.height * 4) as usize);
        for y in r.y..r.y + r.height {
            for x in r.x..r.x + r.width {
                let active = self.probe.point == (x, y);
                let mut sum = 0;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let a = (x * 2).min(mx) + dx;
                        let b = (y * 2).min(my) + dy;
                        let v = plane.at(a as usize, b as usize);
                        sum += 2 * i32::from(v);
                        let role = if active {
                            ReadRole::Center
                        } else {
                            ReadRole::Kernel
                        };
                        let mut read = SampleRead::new((a, b), v, role);
                        let want = (x * 2 + dx, y * 2 + dy);
                        read.extended_from =
                            (want != (a, b)).then_some((want.0 as i32, want.1 as i32));
                        luma.reads.push(read);
                    }
                }
                total += sum;
                if active {
                    selected = sum;
                }
            }
        }
        let mean = round2(total, r.width.ilog2() + r.height.ilog2());
        let delta = round2_signed(alpha * (selected - mean), 6);
        // Show the four direct taps first, then the samples used for the mean.
        let (x, y) = self.probe.point;
        luma.reads
            .rotate_left((((y - r.y) * r.width + x - r.x) * 4) as usize);
        luma.note = Some(format!(
            "CfL · Y · α={alpha} · Q3={selected} · μ={mean} · Δ={delta}"
        ));
        ((dc + delta).clamp(0, self.probe.max()), luma)
    }

    fn directional(&mut self, i: i32, j: i32, angle: i32) -> i32 {
        let (w, h) = (self.rect.width as usize, self.rect.height as usize);
        let up = |a| {
            u32::from(self.edges.enabled && use_upsample(w, h, self.edges.filter_type, angle - a))
        };
        let (ax, ay) = (up(90), up(180));
        let d = Direction::new(angle, ax, ay, w, h);
        let (top, base, shift) = d.project(i, j);
        let up = if top { ax } else { ay };
        let edge = if top { "↑" } else { "←" };
        self.out.note = Some(format!(
            "{angle}° · {edge} · ({}, {shift}) / 32",
            32 - shift
        ));
        let a = self.tap(top, base, angle, up);
        if shift == 0 {
            return a;
        }
        let b = self.tap(top, base + 1, angle, up);
        round2(a * (32 - shift) + b * shift, 5)
    }

    fn tap(&mut self, top: bool, k: i32, angle: i32, up: u32) -> i32 {
        let (w, h) = (self.rect.width as i32, self.rect.height as i32);
        let (n, extra, limit, available, axis) = if top {
            (
                w,
                if angle < 90 { h } else { 0 },
                self.last[0] - self.rect.x as i32 + 1,
                self.edges.above,
                90,
            )
        } else {
            (
                h,
                if angle > 180 { w } else { 0 },
                self.last[1] - self.rect.y as i32 + 1,
                self.edges.left,
                180,
            )
        };
        let strength = if available && self.edges.enabled && !matches!(angle, 90 | 180) {
            edge_filter_strength(w as usize, h as usize, self.edges.filter_type, angle - axis)
        } else {
            0
        };
        let end = limit.max(0).min(n) + extra;
        let mut filtered = |idx: i32| {
            if idx < 0 || idx >= end || strength == 0 {
                return self.corner_or_edge(top, idx, angle);
            }
            let mut sum = 0;
            for (i, &weight) in INTRA_EDGE_KERNEL[strength - 1].iter().enumerate() {
                if weight != 0 {
                    sum += weight
                        * self.corner_or_edge(top, (idx + i as i32 - 2).clamp(-1, end - 1), angle);
                }
            }
            round2(sum, 4)
        };
        if up == 0 || k & 1 == 0 {
            return filtered(k >> up);
        }
        let mut sum = 0;
        for (i, weight) in [-1, 9, 9, -1].into_iter().enumerate() {
            sum += weight * filtered(((k >> 1) - 1 + i as i32).clamp(-1, n + extra - 1));
        }
        round2(sum, 4).clamp(0, self.probe.max())
    }

    fn corner_or_edge(&mut self, top: bool, k: i32, angle: i32) -> i32 {
        if k == -1
            && self.edges.enabled
            && (91..180).contains(&angle)
            && self.rect.width + self.rect.height >= 24
        {
            round2(
                5 * self.edge(false, 0) + 6 * self.edge(true, -1) + 5 * self.edge(true, 0),
                4,
            )
        } else {
            self.edge(top, k)
        }
    }
}
