//! Padded interleaved MCU grids and the cropped per-component sample
//! rectangles. Single-component scans visit only non-dummy data units.
use crate::{FrameComponent, JpegImage};

use super::{DecodeResult, error::bounded};
use codec_dct::SIDE;

pub(super) const MAX_COMPONENTS: usize = 4;
const MAX_PIXELS: usize = 8192 * 4320;
const MAX_PADDED_SAMPLES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub(super) struct Grid {
    pub cols: usize,
    pub rows: usize,
}

impl Grid {
    pub fn len(self) -> usize {
        self.cols * self.rows
    }

    pub fn position(self, n: usize) -> (usize, usize) {
        (n % self.cols, n / self.cols)
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Layout {
    pub width: usize,
    pub height: usize,
    pub padded: Grid,
    pub factors: Grid,
}

impl Layout {
    pub fn non_interleaved(self) -> Grid {
        Grid {
            cols: self.width.div_ceil(SIDE),
            rows: self.height.div_ceil(SIDE),
        }
    }
}

pub(super) struct Geometry {
    pub mcus: Grid,
    pub components: Vec<Layout>,
}

impl Geometry {
    pub fn prepare(image: &JpegImage) -> DecodeResult<Self> {
        let components = &image.frame().components;
        bounded("components", components.len(), MAX_COMPONENTS)?;
        let (w, h) = image.dimensions();
        let (w, h) = (usize::from(w), usize::from(h));
        // T.81 bounds each dimension to 16 bits and each factor to four.
        bounded("image pixels", w * h, MAX_PIXELS)?;
        let max = |get: fn(&FrameComponent) -> u8| {
            usize::from(components.iter().map(get).max().unwrap_or(1))
        };
        let max_h = max(|c| c.horizontal.get());
        let max_v = max(|c| c.vertical.get());
        let mcus = Grid {
            cols: w.div_ceil(max_h * SIDE),
            rows: h.div_ceil(max_v * SIDE),
        };
        let mut total = 0;
        let mut planes = Vec::with_capacity(components.len());
        for component in components {
            let cols = usize::from(component.horizontal.get());
            let rows = usize::from(component.vertical.get());
            let padded = Grid {
                cols: mcus.cols * cols,
                rows: mcus.rows * rows,
            };
            total += padded.len() * SIDE * SIDE;
            bounded("padded samples", total, MAX_PADDED_SAMPLES)?;
            planes.push(Layout {
                width: (w * cols).div_ceil(max_h),
                height: (h * rows).div_ceil(max_v),
                padded,
                factors: Grid { cols, rows },
            });
        }
        Ok(Self {
            mcus,
            components: planes,
        })
    }
}
