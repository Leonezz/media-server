//! Loop restoration (§7.17). Process one unit/stripe intersection at a time.
//! The two lines beyond a stripe are supplied by the pre-CDEF surface.

use super::{Frame, FrameHeader, Plane, Tile, TileError, check_cancelled, clip, rounded};
use crate::{decode::tiles::Restoration, headers::SGR_EPSILON};

struct Stripe<'a> {
    before: &'a Plane,
    after: &'a Plane,
    top: i32,
    bottom: i32,
    depth: u8,
}

impl Stripe<'_> {
    #[inline]
    fn sample(&self, x: i32, y: i32) -> i32 {
        let y = y.clamp(0, self.after.height as i32 - 1);
        let sample = if y < self.top {
            self.before.clamped(x, y.max(self.top - 2))
        } else if y >= self.bottom {
            self.before.clamped(x, y.min(self.bottom + 1))
        } else {
            self.after.clamped(x, y)
        };
        i32::from(sample)
    }
}

#[derive(Clone, Copy)]
struct Region {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

fn wiener_kernel([a, b, c]: [i16; 3]) -> [i32; 7] {
    let (a, b, c) = (i32::from(a), i32::from(b), i32::from(c));
    [a, b, c, 128 - 2 * (a + b + c), c, b, a]
}

fn wiener(stripe: &Stripe<'_>, rect: Region, unit: &Restoration, dst: &mut Plane) {
    let Region { x, y, w, h } = rect;
    let [horizontal, vertical] = unit.wiener.map(wiener_kernel);
    let first_shift = if stripe.depth == 12 { 5 } else { 3 };
    let offset = 1 << (stripe.depth + 6 - first_shift);
    let mut rows = vec![0; w * (h + 6)];
    for (row, line) in rows.chunks_exact_mut(w).enumerate() {
        let sy = (y + row) as i32 - 3;
        for (col, value) in line.iter_mut().enumerate() {
            let sum = horizontal
                .iter()
                .enumerate()
                .map(|(k, tap)| tap * stripe.sample((x + col + k) as i32 - 3, sy))
                .sum();
            *value = rounded(sum, first_shift).clamp(-offset, 3 * offset - 1);
        }
    }
    for row in 0..h {
        for col in 0..w {
            let sum = vertical
                .iter()
                .enumerate()
                .map(|(k, tap)| tap * rows[(row + k) * w + col])
                .sum();
            dst.set(
                x + col,
                y + row,
                clip(rounded(sum, 14 - first_shift), stripe.depth),
            );
        }
    }
}

/// A box around a sample generates a local affine function, then a
/// neighborhood of those functions is applied at the target pixel.
#[derive(Clone, Copy, Default)]
struct Model {
    slope: i32,
    bias: i32,
}

struct BoxFilter {
    radius: i32,
    area: i32,
    scale: i64,
    reciprocal: i32,
    shift: u8,
}

impl BoxFilter {
    fn new(radius: i32, epsilon: u16, depth: u8) -> Self {
        let area = (2 * radius + 1).pow(2);
        let den = area * area * i32::from(epsilon);
        Self {
            radius,
            area,
            scale: i64::from(((1 << 20) + den / 2) / den),
            reciprocal: ((1 << 12) + area / 2) / area,
            shift: depth - 8,
        }
    }

    fn model(&self, stripe: &Stripe<'_>, x: i32, y: i32) -> Model {
        let mut sum = 0;
        let mut squares = 0;
        for sy in y - self.radius..=y + self.radius {
            for sx in x - self.radius..=x + self.radius {
                let value = stripe.sample(sx, sy);
                sum += value;
                squares += value * value;
            }
        }
        let mean = rounded(sum, self.shift);
        let variance = (rounded(squares, 2 * self.shift) * self.area - mean * mean).max(0);
        let z = ((i64::from(variance) * self.scale + (1 << 19)) >> 20) as i32;
        let slope = match z {
            0 => 1,
            255.. => 256,
            _ => (z * 256 + z / 2) / (z + 1),
        };
        // At 12 bits the Q12 product can exceed i32 even in a flat
        // neighborhood. Round before reducing to the stored Q8 bias.
        let product = i64::from((256 - slope) * sum) * i64::from(self.reciprocal);
        let bias = ((product + (1 << 11)) >> 12) as i32;
        Model { slope, bias }
    }

    fn project(&self, stripe: &Stripe<'_>, rect: Region, weight: i32, values: &mut [i32]) {
        let Region { x, y, w, h } = rect;
        let stride = w + 2;
        let mut models = vec![Model::default(); stride * (h + 2)];
        let coarse = self.radius == 2;
        for (row, line) in models.chunks_exact_mut(stride).enumerate() {
            // Row zero represents local y=-1. Only odd y positions are
            // used in the radius-two pass.
            if coarse && row % 2 != 0 {
                continue;
            }
            for (col, model) in line.iter_mut().enumerate() {
                *model = self.model(stripe, (x + col) as i32 - 1, (y + row) as i32 - 1);
            }
        }
        for row in 0..h {
            let shift = if coarse && row % 2 != 0 { 8 } else { 9 };
            for col in 0..w {
                let mut slope = 0;
                let mut bias = 0;
                for dy in 0..3 {
                    if coarse && (row + dy) % 2 != 0 {
                        continue;
                    }
                    for dx in 0..3 {
                        let k = if coarse {
                            5 + i32::from(dx == 1)
                        } else {
                            3 + i32::from(dx == 1 || dy == 1)
                        };
                        let m = models[(row + dy) * stride + col + dx];
                        slope += k * m.slope;
                        bias += k * m.bias;
                    }
                }
                let input = i32::from(stripe.after.at(x + col, y + row));
                let result = rounded(slope * input + bias, shift);
                values[row * w + col] += weight * (result - (input << 4));
            }
        }
    }
}

fn self_guided(
    stripe: &Stripe<'_>,
    rect: Region,
    unit: &Restoration,
    dst: &mut Plane,
) -> Result<(), TileError> {
    let Region { x, y, w, h } = rect;
    let [w0, w1] = unit.sgr_xqd.map(i32::from);
    let eps = SGR_EPSILON
        .get(usize::from(unit.sgr_set))
        .ok_or(TileError::Invalid("self-guided filter set"))?;
    let mut values = vec![0; w * h];
    for (i, weight) in [w0, 128 - w0 - w1].into_iter().enumerate() {
        if eps[i] != 0 && weight != 0 {
            let filter = BoxFilter::new(2 - i as i32, eps[i], stripe.depth);
            filter.project(stripe, rect, weight, &mut values);
        }
    }
    for (row, line) in values.chunks_exact(w).enumerate() {
        for (col, &delta) in line.iter().enumerate() {
            let input = i32::from(stripe.after.at(x + col, y + row));
            dst.set(
                x + col,
                y + row,
                clip(input + rounded(delta, 11), stripe.depth),
            );
        }
    }
    Ok(())
}

pub(super) fn run(
    header: &FrameHeader,
    tiles: &[Tile],
    before: &Frame,
    after: &Frame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Frame, TileError> {
    let mut out = after.clone();
    let layout = &header.restoration;
    for unit in tiles
        .iter()
        .flat_map(|t| &t.restoration)
        .filter(|unit| unit.kind != 0)
    {
        let plane = usize::from(unit.plane);
        if plane >= after.planes.len() {
            return Err(TileError::Invalid("loop restoration plane"));
        }
        let src = &after.planes[plane];
        let dst = &mut out.planes[plane];
        let (_, sy) = after.color.subsampling(plane);
        let size = layout.unit_size[plane];
        let col = usize::from(unit.col);
        let row = usize::from(unit.row);
        let cols = layout.unit_count(plane, src.width);
        let rows = layout.unit_count(plane, src.height);
        if col >= cols || row >= rows {
            return Err(TileError::Invalid("loop restoration unit position"));
        }
        let offset = 8 >> sy;
        let stripe_h = 64 >> sy;
        let x = size * col;
        let end_x = if col + 1 == cols { src.width } else { x + size };
        let mut y = (size * row).saturating_sub(offset);
        let end_y = if row + 1 == rows {
            src.height
        } else {
            (row + 1) * size - offset
        };
        while y < end_y {
            check_cancelled(cancelled)?;
            let top = ((y + offset) / stripe_h * stripe_h) as i32 - offset as i32;
            let bottom = top + stripe_h as i32;
            let stripe = Stripe {
                before: &before.planes[plane],
                after: src,
                top,
                bottom,
                depth: after.bit_depth,
            };
            let rect = Region {
                x,
                y,
                w: end_x - x,
                h: end_y.min(bottom as usize) - y,
            };
            match unit.kind {
                1 => wiener(&stripe, rect, unit, dst),
                2 => self_guided(&stripe, rect, unit, dst)?,
                _ => return Err(TileError::Invalid("loop restoration type")),
            }
            y += rect.h;
        }
    }
    Ok(out)
}
