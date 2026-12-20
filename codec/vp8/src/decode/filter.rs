//! VP8 deblocking (§15). Run the edge passes only after all predictors
//! have finished reading the unfiltered picture.
use super::{
    Component, DecodeError, Luma, Motion, Picture, Plane, Prediction, control::Filter,
    picture::Geometry,
};

#[derive(Clone, Copy)]
pub(super) struct Edges {
    pub level: u8,
    pub internal: bool,
}

impl Filter {
    pub fn level(self, segment: usize, prediction: Prediction) -> u8 {
        if !self.enabled {
            return 0;
        }
        let (reference, mode) = match prediction {
            Prediction::Intra { luma, .. } => (0, matches!(luma, Luma::Subblocks(_)).then_some(0)),
            Prediction::Inter { reference, motion } => {
                let index = match motion {
                    Motion::Zero => 1,
                    Motion::Split(..) => 3,
                    _ => 2,
                };
                (1 + reference as usize, Some(index))
            }
        };
        let level = i16::from(self.segment_levels[segment]) + i16::from(self.deltas[reference]);
        (level + mode.map_or(0, |i| i16::from(self.deltas[4 + i]))).clamp(0, 63) as u8
    }

    pub fn apply(
        self,
        picture: &mut Picture,
        size: Geometry,
        edges: &[Edges],
        key: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(), DecodeError> {
        for (index, &edge) in edges.iter().enumerate() {
            let pos = size.at(index);
            if pos.column == 0 && stop() {
                return Err(DecodeError::Cancelled);
            }
            if edge.level == 0 {
                continue;
            }
            let thresholds = Limits::new(edge.level, self.sharpness, key, self.simple);
            for component in Component::ALL {
                if self.simple && component != Component::Y {
                    continue;
                }
                let side = component.side();
                let plane = &mut picture.planes[component as usize];
                let origin = side * (pos.row * plane.stride + pos.column);
                // (spacing between taps, spacing between lanes, has prior edge)
                for (across, along, boundary) in [
                    (1, plane.stride, pos.column != 0),
                    (plane.stride, 1, pos.row != 0),
                ] {
                    if boundary {
                        thresholds.line(plane, origin, side, across, along, true);
                    }
                    if edge.internal {
                        for d in (4..side).step_by(4) {
                            thresholds.line(plane, origin + d * across, side, across, along, false);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

struct Limits {
    interior: i32,
    boundary: i32,
    variance: i32,
    simple: bool,
}

impl Limits {
    fn new(level: u8, sharpness: u8, key: bool, simple: bool) -> Self {
        let shift = u8::from(sharpness > 0) + u8::from(sharpness > 4);
        let ceiling = if sharpness == 0 { 63 } else { 9 - sharpness };
        let interior = i32::from((level >> shift).clamp(1, ceiling));
        let variance =
            i32::from(level >= 15) + i32::from(!key && level >= 20) + i32::from(level >= 40);
        Self {
            interior,
            boundary: 2 * i32::from(level) + interior,
            variance,
            simple,
        }
    }

    fn line(
        &self,
        plane: &mut Plane,
        edge: usize,
        lanes: usize,
        across: usize,
        along: usize,
        outer: bool,
    ) {
        let threshold = self.boundary + if outer { 4 } else { 0 };
        let signed = |n: i32| n.clamp(-128, 127);
        for i in 0..lanes {
            let second = edge + i * along;
            let first = second - across;
            let p = |n| i32::from(plane.data[first - n * across]);
            let q = |n| i32::from(plane.data[second + n * across]);
            let gap = q(0) - p(0);
            let sides = p(1) - q(1);
            if gap.abs() * 2 + sides.abs() / 2 > threshold {
                continue;
            }
            if !self.simple
                && (1..=3).any(|n| {
                    (p(n) - p(n - 1)).abs() > self.interior
                        || (q(n) - q(n - 1)).abs() > self.interior
                })
            {
                continue;
            }
            let narrow = self.simple
                || (p(1) - p(0)).abs() > self.variance
                || (q(1) - q(0)).abs() > self.variance;
            let strength = signed(3 * gap + if outer || narrow { signed(sides) } else { 0 });
            let mut adjust = |n: usize, left: i32, right: i32| {
                let a = first - n * across;
                let b = second + n * across;
                plane.data[a] = (i32::from(plane.data[a]) + left).clamp(0, 255) as u8;
                plane.data[b] = (i32::from(plane.data[b]) - right).clamp(0, 255) as u8;
            };
            if outer && !narrow {
                for (n, weight) in [27, 18, 9].into_iter().enumerate() {
                    let change = (weight * strength + 63) >> 7;
                    adjust(n, change, change);
                }
            } else {
                let change = signed(strength + 4) >> 3;
                adjust(0, signed(strength + 3) >> 3, change);
                if !narrow {
                    let half = (change + 1) >> 1;
                    adjust(1, half, half);
                }
            }
        }
    }
}
