//! §§12 and 18. A selected sample reuses the reconstruction kernel
//! with a tap observer. Normal decoding supplies an empty function.
use super::{Component, Direction, Intra, Luma, Motion, Plane, Prediction, Vector, picture::Tile};
use crate::frame::Vp8Version;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tap {
    Top,
    Left,
    Corner,
    Center,
    Filter([i16; 2]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Read {
    pub kind: Tap,
    pub position: Option<(u32, u32)>,
    pub extended_from: Option<(i32, i32)>,
    pub value: u8,
}

impl Plane {
    fn fetch(&self, x: i32, y: i32, role: Tap, emit: &mut impl FnMut(Read)) -> i32 {
        let a = x.clamp(0, self.stride as i32 - 1);
        let b = y.clamp(0, self.lines as i32 - 1);
        let value = self.get(a as usize, b as usize);
        emit(Read {
            kind: role,
            position: Some((a as u32, b as u32)),
            extended_from: ((a, b) != (x, y)).then_some((x, y)),
            value,
        });
        i32::from(value)
    }
}

fn missing(kind: Tap, value: u8) -> Read {
    Read {
        kind,
        position: None,
        extended_from: None,
        value,
    }
}

/// Coordinates on the prediction boundary. Origin is the corner, positive
/// offsets run right, negative offsets run down. A 4×4 at the right edge
/// gets above-right pixels from the row above the entire macroblock.
struct Edge<'a> {
    src: &'a Plane,
    x: i32,
    y: i32,
    side: i32,
}

impl Edge<'_> {
    fn sample(&self, offset: i32, emit: &mut impl FnMut(Read)) -> i32 {
        let (x, y, kind) = if offset < 0 {
            (self.x - 1, self.y - offset - 1, Tap::Left)
        } else if offset == 0 {
            (self.x - 1, self.y - 1, Tap::Corner)
        } else {
            let above = self.side == 4 && self.x % 16 == 12 && offset > 4;
            (
                self.x + offset - 1,
                if above {
                    self.y / 16 * 16 - 1
                } else {
                    self.y - 1
                },
                Tap::Top,
            )
        };
        if y < 0 || x < 0 {
            let value = if y < 0 { 127 } else { 129 };
            emit(missing(kind, value));
            return i32::from(value);
        }
        self.src.fetch(x, y, kind, emit)
    }

    fn dc(&self, emit: &mut impl FnMut(Read)) -> u8 {
        let mut total = 0;
        let mut count = 0;
        for (available, step) in [(self.y > 0, 1), (self.x > 0, -1)] {
            if available || self.side == 4 {
                for i in 1..=self.side {
                    total += self.sample(i * step, emit);
                }
                count += self.side;
            }
        }
        if count == 0 {
            emit(missing(Tap::Center, 128));
            128
        } else {
            ((total + count / 2) / count) as u8
        }
    }
}

// §12.3. Either half-way between two boundary samples or centered on
// three taps. Rotation exchanges left and top for the horizontal modes.
fn direction(mode: Direction, x: i32, y: i32, mut tap: impl FnMut(i32) -> i32) -> u8 {
    use Direction::*;
    let (center, step, half) = match mode {
        Vertical => (x + 1, 1, false),
        Horizontal => (-y - 1, -1, false),
        LeftDown => (x + y + 2, 1, false),
        RightDown => (x - y, 1, false),
        VerticalRight | HorizontalDown => {
            let (axis, step) = if mode == VerticalRight {
                (2 * x - y, 1)
            } else {
                (2 * y - x, -1)
            };
            let half = axis >= 0 && axis % 2 == 0;
            let start = if axis < 0 { axis } else { axis / 2 };
            ((start + 1) * step, step, half)
        }
        VerticalLeft if x == 3 && y >= 2 => (4 + y, 1, false),
        VerticalLeft | HorizontalUp => {
            let (axis, step) = if mode == VerticalLeft {
                (2 * x + y, 1)
            } else {
                (2 * y + x, -1)
            };
            ((axis / 2 + 2) * step, step, axis % 2 == 0)
        }
        _ => unreachable!("DC and true motion have dedicated predictors"),
    };
    let mut get = |i: i32| tap(i.clamp(-4, 8));
    let a = get(center - step);
    let b = get(center);
    if half {
        ((a + b + 1) >> 1) as u8
    } else {
        ((a + 2 * b + get(center + step) + 2) >> 2) as u8
    }
}

fn intra(
    src: &Plane,
    t: Tile,
    luma: Luma,
    chroma: Intra,
    selected: Option<usize>,
    emit: &mut impl FnMut(Read),
) -> [u8; 16] {
    let (side, mode) = match (t.component, luma) {
        (Component::Y, Luma::Subblocks(modes)) => (4, modes[t.local()]),
        (c, _) => {
            let whole = match (c, luma) {
                (Component::Y, Luma::Whole(m)) => m,
                _ => chroma,
            };
            (
                c.side(),
                match whole {
                    Intra::Dc => Direction::Dc,
                    Intra::TrueMotion => Direction::TrueMotion,
                    Intra::Vertical => Direction::Vertical,
                    Intra::Horizontal => Direction::Horizontal,
                },
            )
        }
    };
    let edge = Edge {
        src,
        x: (t.x / side * side) as i32,
        y: (t.y / side * side) as i32,
        side: side as i32,
    };
    if mode == Direction::Dc {
        return [edge.dc(emit); 16];
    }
    std::array::from_fn(|i| {
        let mut observe = |read| {
            if selected == Some(i) {
                emit(read)
            }
        };
        let x = (t.x % side + i % 4) as i32;
        let y = (t.y % side + i / 4) as i32;
        let mut at = |offset| edge.sample(offset, &mut observe);
        match mode {
            Direction::TrueMotion => (at(x + 1) + at(-y - 1) - at(0)).clamp(0, 255) as u8,
            Direction::Vertical if side != 4 => at(x + 1) as u8,
            Direction::Horizontal if side != 4 => at(-y - 1) as u8,
            _ => direction(mode, x, y, at),
        }
    })
}

fn taps(version: Vp8Version, fraction: i32) -> [i16; 6] {
    if version != Vp8Version::BicubicNormalLoop {
        let phase = (fraction * 16) as i16;
        return [0, 0, 128 - phase, phase, 0, 0];
    }
    // §18.3. Phases above half a pixel are the reflected kernels.
    let mut weights = match fraction.min(8 - fraction) {
        0 => [0, 0, 128, 0, 0, 0],
        1 => [0, -6, 123, 12, -1, 0],
        2 => [2, -11, 108, 36, -8, 1],
        3 => [0, -9, 93, 50, -6, 0],
        _ => [3, -16, 77, 77, -16, 3],
    };
    if fraction > 4 {
        weights.reverse();
    }
    weights
}

pub(super) struct Estimate {
    pub pixels: [u8; 16],
    pub integer: Option<[u8; 16]>,
}

pub(super) fn motion(
    prediction: Prediction,
    t: Tile,
    version: Vp8Version,
    dimensions: (usize, usize),
) -> Option<Vector> {
    let Prediction::Inter { motion, .. } = prediction else {
        return None;
    };
    let vector = if t.component == Component::Y {
        motion.luma(t.local())
    } else {
        motion.chroma(t.local(), version == Vp8Version::NoSubpixelNoLoop)
    };
    if !matches!(motion, Motion::New(_)) {
        return Some(vector);
    }
    // §§18.1–18.3. Apply the secondary adjustment only to sampling.
    // Beyond the complete filter footprint every tap hits the same
    // replicated edge. Nearer fractional phases can still reach pixels
    // inside the picture, even with a whole macroblock outside it.
    let side = t.component.side();
    let units = if t.component == Component::Y { 4 } else { 8 };
    let adjust = |value: i32, coordinate: usize, extent: usize| {
        let origin = coordinate / side * side;
        let edge = value.clamp(
            -units * ((origin + side) as i32),
            units * ((extent - origin) as i32),
        );
        if (value - edge).abs() >= 3 * units {
            edge
        } else {
            value
        }
    };
    Some(Vector {
        x: adjust(vector.x, t.x, dimensions.0),
        y: adjust(vector.y, t.y, dimensions.1),
    })
}

pub(super) fn predict(
    src: &Plane,
    t: Tile,
    prediction: Prediction,
    version: Vp8Version,
    selected: Option<usize>,
    mut emit: impl FnMut(Read),
) -> Estimate {
    if let Prediction::Intra { luma, chroma } = prediction {
        return Estimate {
            pixels: intra(src, t, luma, chroma, selected, &mut emit),
            integer: None,
        };
    }
    let v = motion(prediction, t, version, (src.stride, src.lines)).expect("inter motion");
    let scale = if t.component == Component::Y { 2 } else { 1 };
    let (dx, dy) = (v.x * scale, v.y * scale);
    let (ox, oy) = (t.x as i32 + (dx >> 3), t.y as i32 + (dy >> 3));
    let horizontal = taps(version, dx & 7);
    let vertical = taps(version, dy & 7);
    let mut integer = selected.map(|_| [0; 16]);
    let round = |value: i32| ((value + 64) >> 7).clamp(0, 255);
    let pixels = std::array::from_fn(|i| {
        let x = ox + (i % 4) as i32;
        let y = oy + (i / 4) as i32;
        let mut report = |tap| {
            if selected == Some(i) {
                emit(tap)
            }
        };
        if let Some(patch) = &mut integer {
            patch[i] = src.fetch(x, y, Tap::Center, &mut |_| {}) as u8;
        }
        if (dx | dy) & 7 == 0 {
            return src.fetch(x, y, Tap::Filter([128, 128]), &mut report) as u8;
        }
        let mut total = 0;
        for (j, &wy) in vertical.iter().enumerate().filter(|(_, v)| **v != 0) {
            let mut row = 0;
            for (k, &wx) in horizontal.iter().enumerate().filter(|(_, v)| **v != 0) {
                row += i32::from(wx)
                    * src.fetch(
                        x + k as i32 - 2,
                        y + j as i32 - 2,
                        Tap::Filter([wx, wy]),
                        &mut report,
                    );
            }
            total += i32::from(wy) * round(row);
        }
        round(total) as u8
    });
    Estimate { pixels, integer }
}
