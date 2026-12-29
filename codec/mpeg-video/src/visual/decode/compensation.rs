//! ISO/IEC 14496-2 §§7.6.2, 7.6.4–5 and 7.7. Rectangular VOPs
//! replicate the edge of the complete reconstructed macroblock grid.
//! ISO/IEC 14496-2:2004/Cor.1 §7.6.4 clips each tap in frame order,
//! even if the nearest outer row belongs to the opposite field.
use super::motion::{Motion, Vector};
use crate::raster::{Grid, Image, MB, MacroblockMut, Parity, Plane, Rounding, Samples, Scan};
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

pub(super) fn predict(
    target: &mut MacroblockMut<'_>,
    image: &Image,
    motion: Motion,
    round: Rounding,
) {
    let at = target.address();
    for plane in [Plane::Luma, Plane::Cb, Plane::Cr] {
        let grid = image.grid(plane);
        let (w, h) = grid.macroblock_size();
        let x = at.column * w;
        let y = at.row * h;
        let mut pixels: Samples = [[0; MB]; MB];
        let scale = |v: Vector| if plane == Plane::Luma { v } else { v.chroma() };
        let frame = |pixels: &mut Samples, vectors: [Vector; 4]| {
            let source = Reference::new(grid, Scan::Frame);
            for (j, row) in pixels[..h].iter_mut().enumerate() {
                for (k, p) in row[..w].iter_mut().enumerate() {
                    let v = vectors[(j / SIDE) * 2 + k / SIDE];
                    *p = source.half(x + k, y + j, v, round);
                }
            }
        };
        match motion {
            Motion::Fields {
                references,
                vectors,
            } => {
                let fields = [
                    references.forward_top_field_reference,
                    references.forward_bottom_field_reference,
                ];
                for (i, bottom) in fields.into_iter().enumerate() {
                    let parity = if bottom { Parity::Bottom } else { Parity::Top };
                    let source = Reference::new(grid, Scan::Field(parity));
                    let vector = scale(vectors[i]);
                    for (j, row) in pixels[..h].iter_mut().skip(i).step_by(2).enumerate() {
                        for (k, p) in row[..w].iter_mut().enumerate() {
                            *p = source.half(x + k, y / 2 + j, vector, round);
                        }
                    }
                }
            }
            Motion::Frame(v) => frame(&mut pixels, [scale(v); 4]),
            Motion::Four(v) if plane == Plane::Luma => frame(&mut pixels, v),
            Motion::Four(v) => frame(&mut pixels, [Vector::chroma_four(v); 4]),
        }
        target.predict_plane(plane, &pixels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raster::{Address, FrameLayout, RowAlignment, Sampling};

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
