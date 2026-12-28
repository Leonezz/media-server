//! H.262 §§7.6.3.7–7.6.8. Interpolate once at half-sample precision
//! before averaging the directions. A scratch macroblock also permits
//! reads from the other field of the current frame without aliasing writes.
use super::super::{
    motion::{Motion, Projection, Source},
    references::References,
};
use super::{Address, Grid, Image, Layout, MB, Scan};
use crate::{VideoError, VideoResult};

type Samples = [[u8; MB]; MB];

impl Image {
    pub(in crate::h262::decode) fn predict(
        &mut self,
        address: Address,
        refs: References<'_>,
        motion: Motion,
    ) -> VideoResult<()> {
        let (first, other) = match motion {
            Motion::Intra => return Ok(()),
            Motion::Single(first) => (first, None),
            Motion::Average(first, other) => (first, Some(other)),
        };
        for component in 0..self.0.len() {
            let l = self.0[component].layout;
            let mut pixels = [[0; MB]; MB];
            let read = |source| Ok::<_, VideoError>(&refs.resolve(self, source)?.0[component]);
            project(&mut pixels, l, address, first, read, false)?;
            if let Some(other) = other {
                project(&mut pixels, l, address, other, read, true)?;
            }
            let x = address.column * l.mb_width;
            for (i, row) in pixels[..l.mb_height].iter().enumerate() {
                let (y, _) = address.scan.position(address.row * l.mb_height + i, 1);
                let offset = y * l.stride + x;
                self.0[component].data[offset..offset + l.mb_width]
                    .copy_from_slice(&row[..l.mb_width]);
            }
        }
        Ok(())
    }
}

/// A frame's two field predictions write alternating rows. In a field
/// picture the 16×8 predictions instead cover consecutive half blocks.
struct Region {
    first: usize,
    step: usize,
    height: usize,
}

fn project<'a>(
    pixels: &mut Samples,
    l: Layout,
    address: Address,
    projection: Projection,
    read: impl Fn(Source) -> VideoResult<&'a Grid>,
    average: bool,
) -> VideoResult<()> {
    let mut render = |source: Source, region: Region| {
        let grid = read(source)?;
        let x = address.column * l.mb_width;
        let y = (address.row * l.mb_height + region.first) / region.step;
        let prediction = Window::new(grid, source, x, y, l.mb_width, region.height)?;
        for i in 0..region.height {
            let row = &mut pixels[region.first + i * region.step];
            prediction.read(i, &mut row[..l.mb_width], average);
        }
        Ok::<_, VideoError>(())
    };
    let half = l.mb_height / 2;
    match projection {
        Projection::Whole(source) => render(
            source,
            Region {
                first: 0,
                step: 1,
                height: l.mb_height,
            },
        ),
        Projection::Fields([top, bottom]) => {
            render(
                top,
                Region {
                    first: 0,
                    step: 2,
                    height: half,
                },
            )?;
            render(
                bottom,
                Region {
                    first: 1,
                    step: 2,
                    height: half,
                },
            )
        }
        Projection::Split([upper, lower]) => {
            render(
                upper,
                Region {
                    first: 0,
                    step: 1,
                    height: half,
                },
            )?;
            render(
                lower,
                Region {
                    first: half,
                    step: 1,
                    height: half,
                },
            )
        }
    }
}

struct Window<'a> {
    data: &'a [u8],
    stride: usize,
    half_x: bool,
    half_y: bool,
}

impl<'a> Window<'a> {
    fn new(
        grid: &'a Grid,
        source: Source,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
    ) -> VideoResult<Self> {
        let l = grid.layout;
        // The chroma displacement uses / (truncate towards zero), then
        // the integer part uses DIV (towards negative infinity).
        let dx = source.displacement.x / ((MB / l.mb_width) as i32);
        let dy = source.displacement.y / ((MB / l.mb_height) as i32);
        let x = x as i32 + dx.div_euclid(2);
        let y = y as i32 + dy.div_euclid(2);
        let half_x = dx % 2 != 0;
        let half_y = dy % 2 != 0;
        let lines = match source.scan {
            Scan::Frame => l.lines,
            Scan::Field(_) => l.lines / 2,
        };
        // Bound the full interpolation footprint, including neighbours,
        // against the coded grid. Never clamp to the displayable rectangle.
        if x < 0
            || y < 0
            || x as usize + width + usize::from(half_x) > l.stride
            || y as usize + height + usize::from(half_y) > lines
        {
            return Err(VideoError::MotionBounds { x, y });
        }
        let (row, step) = source.scan.position(y as usize, 1);
        Ok(Self {
            data: &grid.data[row * l.stride + x as usize..],
            stride: step * l.stride,
            half_x,
            half_y,
        })
    }

    fn read(&self, y: usize, row: &mut [u8], average: bool) {
        let start = y * self.stride;
        let upper = &self.data[start..];
        let lower = if self.half_y {
            &upper[self.stride..]
        } else {
            upper
        };
        for (x, output) in row.iter_mut().enumerate() {
            let v = match (self.half_x, self.half_y) {
                (false, false) => upper[x],
                (true, false) => mean(upper[x], upper[x + 1]),
                (false, true) => mean(upper[x], lower[x]),
                (true, true) => {
                    ((u16::from(upper[x])
                        + u16::from(upper[x + 1])
                        + u16::from(lower[x])
                        + u16::from(lower[x + 1])
                        + 2)
                        / 4) as u8
                }
            };
            *output = if average { mean(*output, v) } else { v };
        }
    }
}

fn mean(left: u8, right: u8) -> u8 {
    (u16::from(left) + u16::from(right)).div_ceil(2) as u8
}
