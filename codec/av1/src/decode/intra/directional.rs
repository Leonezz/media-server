//! AV1 §§7.11.2.4, 7.11.2.7–12. Project into the top or left edge at
//! 1/64 sample precision. A half-sample edge changes both the index and
//! the phase, including at the shared top-left sample.

use super::{
    Neighbors, round2,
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
    // Two entries before index 0 allow the corner at -1 or -2.
    values: [i32; 260],
    up: u32,
}

impl Edge {
    fn new(n: &Neighbors, angle: i32, top: bool, corner: i32) -> Self {
        let (base, extra, available, length, axis, src) = if top {
            (
                n.w,
                if angle < 90 { n.h } else { 0 },
                n.edges.above,
                n.extent[0],
                90,
                &n.above,
            )
        } else {
            (
                n.h,
                if angle > 180 { n.w } else { 0 },
                n.edges.left,
                n.extent[1],
                180,
                &n.left,
            )
        };
        let mut line = [0i32; 129];
        let span = base + extra;
        line[0] = corner;
        line[1..=span].copy_from_slice(&src[..span]);
        let strength = if n.edges.enabled && available && !matches!(angle, 90 | 180) {
            edge_filter_strength(n.w, n.h, n.edges.filter_type, angle - axis)
        } else {
            0
        };
        if strength > 0 {
            let end = base.min(length) + extra;
            let raw = line;
            for (i, v) in line[1..=end].iter_mut().enumerate() {
                let sum = INTRA_EDGE_KERNEL[strength - 1]
                    .iter()
                    .enumerate()
                    .map(|(j, &k)| k * raw[(i + j).saturating_sub(1).min(end)])
                    .sum();
                *v = round2(sum, 4);
            }
        }
        let up =
            u32::from(n.edges.enabled && use_upsample(n.w, n.h, n.edges.filter_type, angle - axis));
        let mut values = [0; 260];
        if up == 0 {
            values[1..span + 2].copy_from_slice(&line[..=span]);
        } else {
            values[0] = corner;
            for i in 0..span {
                let value = 9 * (line[i] + line[i + 1])
                    - line[i.saturating_sub(1)]
                    - line[(i + 2).min(span)];
                values[2 * i + 1] = round2(value, 4).clamp(0, n.max);
                values[2 * i + 2] = line[i + 1];
            }
        }
        Self { values, up }
    }

    fn interpolate(&self, base: i32, phase: i32) -> i32 {
        let first = (base + 2) as usize;
        round2(
            self.values[first] * (32 - phase) + self.values[first + 1] * phase,
            5,
        )
    }
}

pub(super) fn predict(n: &Neighbors, angle: i32, out: &mut [i32]) {
    let corner = if n.edges.enabled && (91..180).contains(&angle) && n.w + n.h >= 24 {
        round2(5 * (n.left[0] + n.above[0]) + 6 * n.corner, 4)
    } else {
        n.corner
    };
    let above = Edge::new(n, angle, true, corner);
    let left = Edge::new(n, angle, false, corner);
    let direction = Direction::new(angle, above.up, left.up, n.w, n.h);
    for (i, v) in out.iter_mut().enumerate() {
        let (top, base, phase) = direction.project((i / n.w) as i32, (i % n.w) as i32);
        let src = if top { &above } else { &left };
        *v = src.interpolate(base, phase);
    }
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
