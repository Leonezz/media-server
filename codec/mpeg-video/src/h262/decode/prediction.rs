//! H.262 §§7.6.3.7–7.6.8. Interpolate once at half-sample precision
//! before averaging the directions. A scratch macroblock also permits
//! reads from the other field of the current frame without aliasing writes.
use super::{
    motion::{Motion, Projection, Source},
    references::References,
};
use crate::raster::{Address, Grid, MB, MacroblockMut, Plane, Samples, Scan};
use crate::{VideoError, VideoResult};

pub(super) fn predict(
    target: &mut MacroblockMut<'_>,
    refs: References<'_>,
    motion: Motion,
) -> VideoResult<()> {
    let address = target.address();
    let (first, other) = match motion {
        Motion::Intra => return Ok(()),
        Motion::Single(first) => (first, None),
        Motion::Average(first, other) => (first, Some(other)),
    };
    for component in [Plane::Luma, Plane::Cb, Plane::Cr] {
        let image = target.image();
        let size = image.grid(component).macroblock_size();
        let mut pixels = [[0; MB]; MB];
        let read = |source| Ok::<_, VideoError>(refs.resolve(image, source)?.grid(component));
        project(&mut pixels, size, address, first, read, false)?;
        if let Some(other) = other {
            project(&mut pixels, size, address, other, read, true)?;
        }
        target.predict_plane(component, &pixels);
    }
    Ok(())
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
    (width, height): (usize, usize),
    address: Address,
    projection: Projection,
    read: impl Fn(Source) -> VideoResult<&'a Grid>,
    average: bool,
) -> VideoResult<()> {
    let mut render = |source: Source, region: Region| {
        let grid = read(source)?;
        let x = address.column * width;
        let y = (address.row * height + region.first) / region.step;
        let prediction = Window::new(grid, source, x, y, width, region.height)?;
        for i in 0..region.height {
            let row = &mut pixels[region.first + i * region.step];
            prediction.read(i, &mut row[..width], average);
        }
        Ok::<_, VideoError>(())
    };
    let half = height / 2;
    match projection {
        Projection::Whole(source) => render(
            source,
            Region {
                first: 0,
                step: 1,
                height,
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
        let (mb_width, mb_height) = grid.macroblock_size();
        let (stride, lines) = grid.coded_size();
        // The chroma displacement uses / (truncate towards zero), then
        // the integer part uses DIV (towards negative infinity).
        let dx = source.displacement.x / ((MB / mb_width) as i32);
        let dy = source.displacement.y / ((MB / mb_height) as i32);
        let x = x as i32 + dx.div_euclid(2);
        let y = y as i32 + dy.div_euclid(2);
        let half_x = dx % 2 != 0;
        let half_y = dy % 2 != 0;
        let lines = match source.scan {
            Scan::Frame => lines,
            Scan::Field(_) => lines / 2,
        };
        // Bound the full interpolation footprint, including neighbours,
        // against the coded grid. Never clamp to the displayable rectangle.
        if x < 0
            || y < 0
            || x as usize + width + usize::from(half_x) > stride
            || y as usize + height + usize::from(half_y) > lines
        {
            return Err(VideoError::MotionBounds { x, y });
        }
        let (row, step) = source.scan.position(y as usize, 1);
        Ok(Self {
            data: &grid.samples()[row * stride + x as usize..],
            stride: step * stride,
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
