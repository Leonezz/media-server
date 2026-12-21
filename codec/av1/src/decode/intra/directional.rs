//! AV1 §§7.11.2.4, 7.11.2.7–12. Project into the top or left edge at
//! 1/64 sample precision. A half-sample edge changes both the index and
//! the phase, including at the shared top-left sample.

use super::{
    Neighbors, PredictionDetail, Read, round2,
    tables::{DERIVATIVE, INTRA_EDGE_KERNEL},
};

pub fn edge_filter_strength(w: usize, h: usize, kind: u8, delta: i32) -> usize {
    let d = delta.unsigned_abs();
    match (kind, w + h) {
        (0, 0..=8) => usize::from(d >= 56),
        (0, 9..=16) => usize::from(d >= 40),
        (0, 17..=24) => [8, 16, 32].into_iter().filter(|&x| d >= x).count(),
        (0, 25..=32) => 1 + usize::from(d >= 4) + usize::from(d >= 32),
        (0, _) => 3,
        (_, 0..=8) => usize::from(d >= 40) + usize::from(d >= 64),
        (_, 9..=16) => usize::from(d >= 20) + usize::from(d >= 48),
        (_, 17..=24) => 3 * usize::from(d >= 4),
        _ => 3,
    }
}

pub fn use_upsample(w: usize, h: usize, kind: u8, delta: i32) -> bool {
    (1..40).contains(&delta.unsigned_abs()) && w + h <= if kind == 0 { 16 } else { 8 }
}

pub struct Direction {
    angle: i32,
    dx: i32,
    dy: i32,
    above: u32,
    left: u32,
    end: i32,
}

impl Direction {
    pub fn new(angle: i32, above: u32, left: u32, w: usize, h: usize) -> Self {
        let slope = |a: i32| DERIVATIVE.get(a as usize).copied().unwrap_or(0);
        let (dx, dy) = match angle {
            ..=90 => (slope(angle), 0),
            91..=179 => (slope(180 - angle), slope(angle - 90)),
            180 => (0, 0),
            181..=269 => (0, slope(270 - angle)),
            _ => (0, 0),
        };
        Self {
            angle,
            dx,
            dy,
            above,
            left,
            end: (w + h - 1) as i32,
        }
    }

    /// Which edge, first sample index on that edge, and the second
    /// sample's weight out of 32.
    pub fn project(&self, row: i32, col: i32) -> (bool, i32, i32) {
        let position = |top: bool, index: i32, up: u32| {
            let at = index << up;
            let last = self.end << up;
            if at >> 6 >= last {
                (top, last, 0)
            } else {
                (top, at >> 6, (at >> 1) & 31)
            }
        };
        if self.angle <= 90 {
            return position(true, 64 * col + (row + 1) * self.dx, self.above);
        }
        if self.angle < 180 {
            let x = 64 * col - (row + 1) * self.dx;
            if x >= -64 {
                return position(true, x, self.above);
            }
            return position(false, 64 * row - (col + 1) * self.dy, self.left);
        }
        position(false, 64 * row + (col + 1) * self.dy, self.left)
    }
}

struct Edge {
    top: bool,
    up: u32,
    strength: usize,
    end: i32,
    span: i32,
    corner_filter: bool,
}

impl Edge {
    fn new(n: &Neighbors<'_>, angle: i32, top: bool) -> Self {
        let (w, h) = (n.r.w, n.r.h);
        let (base, extra, available, length, axis) = if top {
            (
                w,
                if angle < 90 { h } else { 0 },
                n.edges.above,
                n.extent[0],
                90,
            )
        } else {
            (
                h,
                if angle > 180 { w } else { 0 },
                n.edges.left,
                n.extent[1],
                180,
            )
        };
        let strength = if n.edges.enabled && available && !matches!(angle, 90 | 180) {
            edge_filter_strength(w, h, n.edges.filter_type, angle - axis)
        } else {
            0
        };
        let up =
            u32::from(n.edges.enabled && use_upsample(w, h, n.edges.filter_type, angle - axis));
        Self {
            top,
            up,
            strength,
            end: (base.min(length) + extra) as i32,
            span: (base + extra) as i32,
            corner_filter: n.edges.enabled && (91..180).contains(&angle) && w + h >= 24,
        }
    }

    // A single projected position may need both a filtered corner and
    // half-sample interpolation. Observe only nonzero taps along that path.
    fn tap(&self, n: &Neighbors<'_>, k: i32, emit: &mut impl FnMut(Read)) -> i32 {
        let mut edge = |index| {
            if index == -1 && self.corner_filter {
                let left = n.edge(false, 0, emit);
                let corner = n.edge(true, -1, emit);
                let top = n.edge(true, 0, emit);
                round2(5 * (left + top) + 6 * corner, 4)
            } else {
                n.edge(self.top, index, emit)
            }
        };
        let mut filtered = |index: i32| {
            if self.strength == 0 || index < 0 || index >= self.end {
                return edge(index);
            }
            let mut sum = 0;
            for (i, &weight) in INTRA_EDGE_KERNEL[self.strength - 1].iter().enumerate() {
                if weight != 0 {
                    sum += weight * edge((index + i as i32 - 2).clamp(-1, self.end - 1));
                }
            }
            round2(sum, 4)
        };
        if self.up == 0 || k & 1 == 0 {
            return filtered(k >> self.up);
        }
        let mut sum = 0;
        for (i, weight) in [-1, 9, 9, -1].into_iter().enumerate() {
            sum += weight * filtered(((k >> 1) - 1 + i as i32).clamp(-1, self.span - 1));
        }
        round2(sum, 4).clamp(0, n.max)
    }

    fn prepare(&self, n: &Neighbors<'_>) -> [i32; 260] {
        // Two entries before index zero accommodate the upsampled corner.
        let mut values = [0; 260];
        for k in -(1 << self.up)..=((self.span - 1) << self.up) {
            values[(k + 2) as usize] = self.tap(n, k, &mut |_| {});
        }
        values
    }
}

fn interpolate(base: i32, phase: i32, mut at: impl FnMut(i32) -> i32) -> i32 {
    let first = at(base);
    if phase == 0 {
        first
    } else {
        round2(first * (32 - phase) + at(base + 1) * phase, 5)
    }
}

pub(super) fn predict(n: &Neighbors<'_>, angle: i32, out: &mut [i32]) {
    let above = Edge::new(n, angle, true);
    let left = Edge::new(n, angle, false);
    let d = Direction::new(angle, above.up, left.up, n.r.w, n.r.h);
    let (a, l) = (above.prepare(n), left.prepare(n));
    for (i, v) in out.iter_mut().enumerate() {
        let (top, base, phase) = d.project((i / n.r.w) as i32, (i % n.r.w) as i32);
        let src = if top { &a } else { &l };
        *v = interpolate(base, phase, |k| src[(k + 2) as usize]);
    }
}

pub(super) fn inspect(
    n: &Neighbors<'_>,
    angle: i32,
    x: usize,
    y: usize,
    emit: &mut impl FnMut(Read),
) -> (i32, PredictionDetail) {
    let above = Edge::new(n, angle, true);
    let left = Edge::new(n, angle, false);
    let d = Direction::new(angle, above.up, left.up, n.r.w, n.r.h);
    let (top, base, phase) = d.project(y as i32, x as i32);
    let edge = if top { above } else { left };
    let value = interpolate(base, phase, |k| edge.tap(n, k, emit));
    (value, PredictionDetail::Directional { angle, top, phase })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crossing_the_corner_selects_the_other_edge() {
        let d = Direction::new(135, 0, 0, 8, 8);
        assert_eq!(d.project(0, 0), (true, -1, 0));
        assert_eq!(d.project(1, 0), (false, 0, 0));
        assert_eq!(d.project(0, 1), (true, 0, 0));
        assert_eq!(Direction::new(45, 0, 0, 8, 8).project(7, 7), (true, 15, 0));
    }
}
