//! Coded sample grids and slice/tile availability, H.265 §§6.4 and 6.5.

use std::sync::Arc;

use super::{DecodeError, Result};
use crate::{
    params::HevcChromaFormatIdc,
    slice::{SlicePps, SliceSps},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

impl Rect {
    pub(super) fn square(x: usize, y: usize, n: usize) -> Self {
        Self {
            x,
            y,
            width: n,
            height: n,
        }
    }

    pub fn contains(self, (x, y): (usize, usize)) -> bool {
        x.wrapping_sub(self.x) < self.width && y.wrapping_sub(self.y) < self.height
    }
}

/// Log2 sample spacing in luma coordinates. A 4:2:2 grid has different
/// spacing on its two axes, including for interpolation and filtering.
#[derive(Clone, Copy)]
pub(super) struct Grid {
    pub x: usize,
    pub y: usize,
}

impl Grid {
    pub fn point(self, (x, y): (usize, usize)) -> (usize, usize) {
        (x >> self.x, y >> self.y)
    }

    pub fn component(self, r: Rect) -> Rect {
        Rect {
            x: r.x >> self.x,
            y: r.y >> self.y,
            width: r.width >> self.x,
            height: r.height >> self.y,
        }
    }

    pub fn luma(self, r: Rect) -> Rect {
        Rect {
            x: r.x << self.x,
            y: r.y << self.y,
            width: r.width << self.x,
            height: r.height << self.y,
        }
    }
}

/// Planes in coded raster order, at the original sample depth.
#[derive(Debug, PartialEq, Eq)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub crop: Rect,
    pub bit_depth: u8,
    pub chroma_format: HevcChromaFormatIdc,
    /// CICP matrix_coeffs and range signalled by the active SPS VUI.
    pub matrix_coeffs: Option<u8>,
    pub full_range: bool,
    pub planes: [Vec<u16>; 3],
}

impl Image {
    pub fn has_chroma(&self) -> bool {
        self.chroma_format != HevcChromaFormatIdc::Monochrome
    }

    pub fn component_count(&self) -> usize {
        if self.has_chroma() { 3 } else { 1 }
    }

    pub fn stride(&self, c: usize) -> usize {
        self.width >> self.grid(c).x
    }

    pub fn component_crop(&self, c: usize) -> Rect {
        self.grid(c).component(self.crop)
    }

    pub(super) fn grid(&self, c: usize) -> Grid {
        let (w, h) = self.chroma_format.sub_width_height_c(false);
        Grid {
            x: usize::from(c != 0 && w == 2),
            y: usize::from(c != 0 && h == 2),
        }
    }

    pub(super) fn new(sps: &SliceSps, retained: usize) -> Result<Self> {
        let s = &sps.sps;
        let bit_depth = s.bit_depth_luma.get();
        let width = s.pic_width_in_luma_samples.get() as usize;
        let height = s.pic_height_in_luma_samples.get() as usize;
        let unit = 1usize << sps.min_cb_log2;
        if !width.is_multiple_of(unit) || !height.is_multiple_of(unit) || sps.ctb_log2 < 4 {
            return Err(DecodeError::Invalid("coding block geometry"));
        }
        let (cw, ch) = (s.cropped_width() as usize, s.cropped_height() as usize);
        if cw == 0 || ch == 0 {
            return Err(DecodeError::Invalid("conformance window"));
        }
        let pixels = width
            .checked_mul(height)
            .filter(|&v| v <= super::MAX_LUMA_SAMPLES && width <= 16_888 && height <= 16_888)
            .ok_or(DecodeError::Limit("coded dimensions"))?;
        let chroma_format = s.chroma_format_idc;
        let (sub_w, sub_h) = chroma_format.sub_width_height_c(false);
        let (x, y) = s.conformance_window.map_or((0, 0), |w| {
            (
                (w.left_offset * sub_w) as usize,
                (w.top_offset * sub_h) as usize,
            )
        });
        let chroma_pixels = if chroma_format == HevcChromaFormatIdc::Monochrome {
            0
        } else {
            pixels / (sub_w * sub_h) as usize
        };
        // Keep the original six-picture 4:2:0 storage ceiling even when
        // references now carry two full-resolution chroma planes.
        if retained > 16
            || pixels * retained > 6 * super::MAX_LUMA_SAMPLES
            || (pixels + 2 * chroma_pixels) * retained > 9 * super::MAX_LUMA_SAMPLES
        {
            return Err(DecodeError::Limit("reference sample storage"));
        }
        let crop = Rect {
            x,
            y,
            width: cw,
            height: ch,
        };
        Ok(Self {
            width,
            height,
            crop,
            bit_depth,
            chroma_format,
            matrix_coeffs: sps.vui.matrix_coeffs,
            full_range: sps.vui.video_full_range_flag,
            planes: [
                vec![0; pixels],
                vec![0; chroma_pixels],
                vec![0; chroma_pixels],
            ],
        })
    }

    pub(super) fn max(&self) -> i32 {
        (1 << self.bit_depth) - 1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Motion {
    pub index: u8,
    pub mv: [i16; 2],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Inter,
    Skip,
    Intra(u8),
    Pcm,
}

impl Mode {
    pub fn intra(self) -> bool {
        matches!(self, Self::Intra(_) | Self::Pcm)
    }
}

/// One 4×4 luma cell, including boundary strengths on its left and top.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cell {
    pub motion: [Option<Motion>; 2],
    pub mode: Mode,
    pub cu_log2: u8,
    pub tu_log2: u8,
    pub qp: i8,
    pub cbf: bool,
    pub bypass: bool,
    pub strength: [u8; 2],
    pub(super) pu_edges: u8,
    pub(super) ready: u8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sao {
    #[default]
    Off,
    Band {
        start: u8,
        offsets: [i16; 4],
    },
    Edge {
        class: u8,
        offsets: [i16; 4],
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaoMerge {
    Left(usize),
    Above(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ctu {
    pub tile: u16,
    pub segment: usize,
    pub slice_qp: i8,
    pub sao_enabled: [bool; 2],
    pub sao: [Sao; 3],
    pub merge: Option<SaoMerge>,
    pub deblock: Option<[i8; 2]>,
    pub loop_across_slices: bool,
    pub(super) independent: usize,
    pub(super) tile_left: usize,
    pub(super) first_in_tile: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BlockMap {
    pub width: usize,
    pub height: usize,
    pub crop: Rect,
    pub ctb_log2: u8,
    pub cols: usize,
    pub ctus: Vec<Ctu>,
    pub(super) cells: Vec<Cell>,
}

fn tile_boundaries(total: usize, count: usize, explicit: &[u64]) -> Result<Vec<usize>> {
    if count > total || count == 0 || (!explicit.is_empty() && explicit.len() + 1 != count) {
        return Err(DecodeError::Invalid("tile count"));
    }
    let mut b = vec![0];
    let mut prev = 0;
    for i in 1..count {
        prev = if explicit.is_empty() {
            i * total / count
        } else {
            let len =
                usize::try_from(explicit[i - 1]).map_err(|_| DecodeError::Invalid("tile size"))?;
            if len == 0 || len >= total - prev {
                return Err(DecodeError::Invalid("tile size"));
            }
            prev + len
        };
        b.push(prev);
    }
    b.push(total);
    Ok(b)
}

impl BlockMap {
    pub(super) fn new(image: &Image, sps: &SliceSps, pps: &SlicePps) -> Result<(Self, Vec<usize>)> {
        let (width, height) = (image.width, image.height);
        let size = 1 << sps.ctb_log2;
        let cols = width.div_ceil(size);
        let rows = height.div_ceil(size);
        let xs = tile_boundaries(
            cols,
            pps.num_tile_columns_minus1 as usize + 1,
            &pps.column_widths,
        )?;
        let ys = tile_boundaries(
            rows,
            pps.num_tile_rows_minus1 as usize + 1,
            &pps.row_heights,
        )?;
        let mut order = Vec::with_capacity(rows * cols);
        let mut ctus = vec![Ctu::default(); rows * cols];
        for (ty, yr) in ys.windows(2).enumerate() {
            for (tx, xr) in xs.windows(2).enumerate() {
                let tile = u16::try_from(ty * (xs.len() - 1) + tx)
                    .map_err(|_| DecodeError::Limit("tiles"))?;
                for y in yr[0]..yr[1] {
                    for x in xr[0]..xr[1] {
                        let addr = y * cols + x;
                        ctus[addr] = Ctu {
                            tile,
                            tile_left: xr[0],
                            first_in_tile: x == xr[0] && y == yr[0],
                            independent: usize::MAX,
                            ..Ctu::default()
                        };
                        order.push(addr);
                    }
                }
            }
        }
        Ok((
            Self {
                width,
                height,
                crop: image.crop,
                ctb_log2: sps.ctb_log2,
                cols,
                ctus,
                cells: vec![Cell::default(); width * height / 16],
            },
            order,
        ))
    }

    pub fn at(&self, x: usize, y: usize) -> Option<(&Ctu, &Cell)> {
        (x < self.width && y < self.height)
            .then(|| (&self.ctus[self.address(x, y)], self.cell(x, y)))
    }

    pub fn address(&self, x: usize, y: usize) -> usize {
        (y >> self.ctb_log2) * self.cols + (x >> self.ctb_log2)
    }

    pub(super) fn cell(&self, x: usize, y: usize) -> &Cell {
        &self.cells[(y >> 2) * (self.width >> 2) + (x >> 2)]
    }

    pub(super) fn cell_mut(&mut self, x: usize, y: usize) -> &mut Cell {
        &mut self.cells[(y >> 2) * (self.width >> 2) + (x >> 2)]
    }

    pub(super) fn fill(&mut self, area: Rect, mut f: impl FnMut(&mut Cell)) {
        for y in (area.y..area.y + area.height).step_by(4) {
            for x in (area.x..area.x + area.width).step_by(4) {
                f(self.cell_mut(x, y));
            }
        }
    }

    pub(super) fn prediction(&mut self, area: Rect, mode: Mode, motion: [Option<Motion>; 2]) {
        for y in (area.y..area.y + area.height).step_by(4) {
            for x in (area.x..area.x + area.width).step_by(4) {
                let cell = self.cell_mut(x, y);
                cell.mode = mode;
                cell.motion = motion;
                cell.pu_edges = u8::from(x == area.x) | (u8::from(y == area.y) << 1);
            }
        }
    }
}

// Only one collocated motion field per 16×16 luma region survives in the
// DPB. Never retain a full observed map or any selected-point evidence.
#[derive(Clone, Copy, Debug)]
pub(super) struct Collocated {
    pub motion: Motion,
    pub poc: i64,
    pub long_term: bool,
}

pub(super) struct Stored {
    pub id: u32,
    pub poc: i64,
    pub image: Arc<Image>,
    pub motion: Vec<[Option<Collocated>; 2]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_cover_the_final_implicit_column_exactly() {
        assert_eq!(tile_boundaries(9, 4, &[]).unwrap(), [0, 2, 4, 6, 9]);
        assert_eq!(tile_boundaries(9, 3, &[3, 2]).unwrap(), [0, 3, 5, 9]);
        assert!(tile_boundaries(9, 3, &[5, 4]).is_err());
        assert!(tile_boundaries(9, 3, &[u64::MAX, 4]).is_err());
    }
}
