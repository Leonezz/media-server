//! ISO/IEC 14496-2 §§7.6.2, 7.6.4–5 and 7.7. Rectangular VOPs
//! replicate the edge of the complete reconstructed macroblock grid.
//! ISO/IEC 14496-2:2004/Cor.1 §7.6.4 clips each tap in frame order,
//! even if the nearest outer row belongs to the opposite field.
mod quarter;

use super::motion::{LumaPrecision, Motion, Vector};
use crate::raster::{Address, Grid, Image, MB, MacroblockMut, Plane, Rounding, Samples, Scan};
use codec_dct::SIDE;

struct Reference<'a> {
    data: &'a [u8],
    stride: usize,
    height: i32,
    first: i32,
    step: i32,
}

impl<'a> Reference<'a> {
    fn new(grid: &'a Grid, scan: Scan) -> Self {
        let (stride, lines) = grid.coded_size();
        let (first, step) = scan.position(0, 1);
        Self {
            data: grid.samples(),
            stride,
            height: lines as i32,
            first: first as i32,
            step: step as i32,
        }
    }

    fn at(&self, x: i32, y: i32) -> u8 {
        let col = x.clamp(0, self.stride as i32 - 1) as usize;
        let row = (self.first + self.step * y).clamp(0, self.height - 1) as usize;
        self.data[row * self.stride + col]
    }

    fn half(&self, x: usize, y: usize, v: Vector, round: Rounding) -> u8 {
        let x = x as i32 + v.x.div_euclid(2);
        let y = y as i32 + v.y.div_euclid(2);
        let a = self.at(x, y);
        match (v.x & 1, v.y & 1) {
            (0, 0) => a,
            (1, 0) => round.mean(a, self.at(x + 1, y)),
            (0, 1) => round.mean(a, self.at(x, y + 1)),
            _ => round.diagonal(
                a,
                self.at(x + 1, y),
                self.at(x, y + 1),
                self.at(x + 1, y + 1),
            ),
        }
    }
}

/// One motion vector addresses a whole block. In quarter-sample mode
/// these boundaries also determine where each filter mirrors its input.
#[derive(Clone, Copy)]
struct Filter {
    precision: LumaPrecision,
    rounding: Rounding,
}

impl Filter {
    fn block(
        self,
        source: &Reference<'_>,
        (x, y): (usize, usize),
        (w, h): (usize, usize),
        vector: Vector,
        mut put: impl FnMut(usize, usize, u8),
    ) {
        let half = match self.precision {
            LumaPrecision::Half => vector,
            LumaPrecision::Quarter
                if vector.x % quarter::PER_PIXEL == 0 && vector.y % quarter::PER_PIXEL == 0 =>
            {
                // Whole samples, including skipped blocks, need no filter.
                Vector {
                    x: vector.x / 2,
                    y: vector.y / 2,
                }
            }
            LumaPrecision::Quarter => {
                return quarter::predict(source, (x, y), (w, h), vector, self.rounding, put);
            }
        };
        for j in 0..h {
            for k in 0..w {
                put(k, j, source.half(x + k, y + j, half, self.rounding));
            }
        }
    }
}

pub(super) enum Prediction<'a> {
    Single(&'a Image, Motion, Rounding),
    Interpolated {
        past: &'a Image,
        forward: Motion,
        future: &'a Image,
        backward: Motion,
    },
}

impl Prediction<'_> {
    pub(super) fn apply(self, target: &mut MacroblockMut<'_>, precision: LumaPrecision) {
        let at = target.address();
        let (first, second, rounding) = match self {
            Self::Single(image, motion, rounding) => {
                (Source::new(image, motion, precision), None, rounding)
            }
            Self::Interpolated {
                past,
                forward,
                future,
                backward,
            } => (
                Source::new(past, forward, precision),
                Some(Source::new(future, backward, precision)),
                Rounding::Up,
            ),
        };
        for plane in [Plane::Luma, Plane::Cb, Plane::Cr] {
            let mut pixels = first.plane(at, plane, precision, rounding);
            if let Some(second) = &second {
                // Average only the two completed predictions. Texture
                // residuals are applied once, after this step.
                let other = second.plane(at, plane, precision, rounding);
                let (w, h) = first.image.grid(plane).macroblock_size();
                for y in 0..h {
                    for x in 0..w {
                        pixels[y][x] = Rounding::Up.mean(pixels[y][x], other[y][x]);
                    }
                }
            }
            target.predict_plane(plane, &pixels);
        }
    }
}

struct Source<'a> {
    image: &'a Image,
    luma: Motion,
    chroma: Motion,
}

impl<'a> Source<'a> {
    fn new(image: &'a Image, luma: Motion, precision: LumaPrecision) -> Self {
        Self {
            image,
            luma,
            chroma: luma.chroma(precision),
        }
    }

    fn plane(
        &self,
        at: Address,
        plane: Plane,
        precision: LumaPrecision,
        rounding: Rounding,
    ) -> Samples {
        let (motion, precision) = match plane {
            Plane::Luma => (self.luma, precision),
            Plane::Cb | Plane::Cr => (self.chroma, LumaPrecision::Half),
        };
        let filter = Filter {
            precision,
            rounding,
        };
        let grid = self.image.grid(plane);
        let (w, h) = grid.macroblock_size();
        let x = at.column * w;
        let y = at.row * h;
        let mut pixels: Samples = [[0; MB]; MB];
        match motion {
            Motion::Fields {
                references,
                vectors,
            } => {
                for (i, parity) in references.into_iter().enumerate() {
                    let source = Reference::new(grid, Scan::Field(parity));
                    filter.block(&source, (x, y / 2), (w, h / 2), vectors[i], |k, j, v| {
                        pixels[2 * j + i][k] = v
                    });
                }
            }
            Motion::Frame(v) => {
                let source = Reference::new(grid, Scan::Frame);
                filter.block(&source, (x, y), (w, h), v, |k, j, v| pixels[j][k] = v);
            }
            Motion::Four(vectors) => {
                let source = Reference::new(grid, Scan::Frame);
                for (i, vector) in vectors.into_iter().enumerate() {
                    let (dx, dy) = ((i % 2) * SIDE, (i / 2) * SIDE);
                    filter.block(
                        &source,
                        (x + dx, y + dy),
                        (SIDE, SIDE),
                        vector,
                        |k, j, v| pixels[dy + j][dx + k] = v,
                    );
                }
            }
        }
        pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::{FrameLayout, Parity, RowAlignment, Sampling};

    #[test]
    fn half_sample_rounds_once_and_clips_in_frame_coordinates() {
        let mut image = FrameLayout::try_new((13, 13), RowAlignment::Macroblock, Sampling::Yuv420)
            .unwrap()
            .allocate();
        let raster: Samples = std::array::from_fn(|y| std::array::from_fn(|x| (MB * y + x) as u8));
        image
            .macroblock(Address {
                scan: Scan::Frame,
                row: 0,
                column: 0,
            })
            .unwrap()
            .predict_plane(Plane::Luma, &raster);
        let grid = image.grid(Plane::Luma);
        let f = Reference::new(grid, Scan::Frame);
        for (round, dx, diag) in [(Rounding::Up, 1, 9), (Rounding::Down, 0, 8)] {
            assert_eq!(f.half(0, 0, Vector { x: 1, y: 0 }, round), dx);
            assert_eq!(f.half(1, 1, Vector { x: -1, y: -1 }, round), diag);
            assert_eq!(f.half(12, 12, Vector { x: 44, y: 19 }, round), 255);
        }
        // A bottom-field half-step above y=0 interpolates between
        // physical rows -1 and 1, independently clipped to 0 and 1.
        let bottom = Reference::new(grid, Scan::Field(Parity::Bottom));
        assert_eq!(bottom.half(0, 0, Vector { x: 0, y: -1 }, Rounding::Up), 8);
        let top = Reference::new(grid, Scan::Field(Parity::Top));
        assert_eq!(top.half(0, 7, Vector { x: 0, y: 1 }, Rounding::Up), 232);
    }
}
