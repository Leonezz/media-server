//! Reconstructed pictures and optional observations. The coded grid uses
//! 8×8 mode-info cells. Transforms and inter prediction can write into
//! the padded bottom/right of a superblock, outside the display rectangle.
use std::{num::NonZeroU32, ops::Range, sync::Arc};

use wire_codec::BitPos;

use crate::header::{Vp9ColorConfig, Vp9Profile};

use super::{
    Render,
    control::{Dequant, Header},
    prediction::Transform,
};

#[derive(Clone)]
pub struct FramePlane {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub data: Vec<u16>,
}

impl FramePlane {
    pub fn visible(&self) -> impl Iterator<Item = &[u16]> {
        self.data
            .chunks_exact(self.stride)
            .take(self.height)
            .map(|r| &r[..self.width])
    }
}

#[derive(Clone)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub color: Vp9ColorConfig,
    pub planes: [FramePlane; 3],
}

impl Frame {
    // Preserve the previous 128×68-superblock 4:2:0 surface budget,
    // charging the actual padded samples when either UV axis is full size.
    pub(super) fn fits(width: usize, height: usize, color: Vp9ColorConfig) -> bool {
        const MAX: usize = 128 * 68 * 64 * 64 * 3 / 2;
        let (sx, sy) = color.subsampling(1);
        let per_sb = 64 * 64 + 2 * ((64 >> sx) * (64 >> sy));
        width.div_ceil(64) * height.div_ceil(64) <= MAX / per_sb
    }

    pub(super) fn new(h: &Header) -> Self {
        let planes = std::array::from_fn(|p| {
            let (sx, sy) = h.color.subsampling(p);
            let width = h.width.div_ceil(1 << sx);
            let height = h.height.div_ceil(1 << sy);
            let stride = h.width.next_multiple_of(64) >> sx;
            let lines = h.height.next_multiple_of(64) >> sy;
            FramePlane {
                width,
                height,
                stride,
                data: vec![0; stride * lines],
            }
        });
        Self {
            width: h.width,
            height: h.height,
            color: h.color,
            planes,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Reference {
    pub profile: Vp9Profile,
    pub width: usize,
    pub height: usize,
    pub color: Vp9ColorConfig,
}

impl From<&Header> for Reference {
    fn from(h: &Header) -> Self {
        Self {
            profile: h.summary.profile,
            width: h.width,
            height: h.height,
            color: h.color,
        }
    }
}

impl Reference {
    // §7.2 ref_frame_idx constrains these four properties. Range is
    // display metadata and can change across a partial intra-only refresh.
    pub(super) fn compatible(&self, profile: Vp9Profile, color: Vp9ColorConfig) -> bool {
        self.profile == profile
            && self.color.bit_depth == color.bit_depth
            && self.color.color_space == color.color_space
            && self.color.subsampling_x == color.subsampling_x
            && self.color.subsampling_y == color.subsampling_y
    }

    pub(super) fn can_predict(&self, width: usize, height: usize) -> bool {
        self.width <= 2 * width
            && self.height <= 2 * height
            && width <= 16 * self.width
            && height <= 16 * self.height
    }
}

/// Created only when the caller asks for pixels. All predictors and
/// observations use this candidate until filtering and validation finish.
pub(super) struct Surface {
    pub frame: Frame,
    pub refs: [Option<Arc<Frame>>; 3],
    pub recording: Recording,
}

impl Surface {
    pub fn new(h: &Header, render: Render<'_>) -> Self {
        let frame = Frame::new(h);
        let recording = Recording::new(h, &frame, render.capture, render.unit_bytes);
        let refs = h.ref_frame_idx().map(|i| {
            if h.intra {
                None
            } else {
                render.frames[usize::from(i)].clone()
            }
        });
        Self {
            frame,
            refs,
            recording,
        }
    }
}

pub const BLOCK_8X8: u8 = 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mv {
    pub row: i32,
    pub col: i32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MiInfo {
    /// VP9 block size enum. Three entries per octave (square, tall, wide).
    pub size: u8,
    pub tx_size: u8,
    pub segment_id: u8,
    pub skip: bool,
    pub y_mode: u8,
    pub sub_modes: [u8; 4],
    pub uv_mode: u8,
    /// 0 for INTRA or an unused list, 1..=3 for LAST/GOLDEN/ALTREF.
    pub ref_frame: [u8; 2],
    pub interp_filter: u8,
    /// Signed eighth-pel displacement by reference list and 4×4 subblock.
    pub mv: [[Mv; 4]; 2],
    pub(super) segment_predicted: bool,
}

impl MiInfo {
    pub fn is_inter(&self) -> bool {
        self.ref_frame[0] != 0
    }

    /// §6.4.22 caps the square UV transform at the smaller dimension
    /// of the block after applying both subsampling exponents.
    pub fn plane_tx_size(&self, plane: usize, color: Vp9ColorConfig) -> u8 {
        if plane == 0 {
            return self.tx_size;
        }
        if self.size < BLOCK_8X8 {
            return 0;
        }
        let (w, h) = self.plane_size(plane, color);
        self.tx_size.min((w.min(h) / 4).ilog2() as u8)
    }

    pub(super) fn plane_size(&self, plane: usize, color: Vp9ColorConfig) -> (usize, usize) {
        let (sx, sy) = color.subsampling(plane);
        let (w, h) = self.dimensions();
        (w.max(8) >> sx, h.max(8) >> sy)
    }

    pub(super) fn dimensions(&self) -> (usize, usize) {
        let square = self.size / 3;
        let width = 4 << (square + u8::from(self.size % 3 == 2));
        let height = 4 << (square + u8::from(self.size % 3 == 1));
        (width, height)
    }

    pub(super) fn mi_size(&self) -> (usize, usize) {
        let (w, h) = self.dimensions();
        (w.div_ceil(8), h.div_ceil(8))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub x: usize,
    pub y: usize,
    pub mode: MiInfo,
    /// Partition type from 64×64 down to the leaf. 255 ends a short path.
    pub path: [u8; 4],
    pub(super) have_left: bool,
    pub(super) syntax: Option<(BitPos, NonZeroU32)>,
}

impl Block {
    /// Physical extent of this block scope in its own VP9 frame, in
    /// Wire Inspect coordinates. An arithmetic decision can consume no
    /// independent bits. It then has no location to navigate to.
    pub fn syntax_bits(&self) -> Option<Range<u64>> {
        let (pos, width) = self.syntax?;
        let start = pos.to_wire_bits();
        Some(start..start + u64::from(width.get()))
    }

    pub fn size(&self) -> (usize, usize) {
        self.mode.dimensions()
    }

    pub(super) fn subblock(x: usize, y: usize) -> usize {
        ((y & 4) >> 1) | ((x & 4) >> 2)
    }

    pub fn mode_at(&self, x: usize, y: usize) -> u8 {
        self.mode.sub_modes[Self::subblock(x, y)]
    }

    /// Active reference names (1..=3) and coded eighth-pel vectors at a
    /// luma position. Prediction can additionally clamp or scale a vector.
    pub fn motion_at(&self, x: usize, y: usize) -> impl Iterator<Item = (u8, Mv)> + '_ {
        let index = Self::subblock(x, y);
        self.mode
            .ref_frame
            .into_iter()
            .zip(&self.mode.mv)
            .take_while(|(reference, _)| *reference != 0)
            .map(move |(reference, mv)| (reference, mv[index]))
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Capture {
    #[default]
    Off,
    Map,
    Samples,
    /// Observe the transform containing this native component coordinate.
    Point {
        plane: usize,
        x: usize,
        y: usize,
    },
}

/// Failure to record sample history does not invalidate the reconstructed picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SampleError {
    #[error("Sample history was not requested")]
    NotRequested,
    #[error("Sample ({x}, {y}) is outside plane {plane}")]
    OutsidePicture { plane: usize, x: usize, y: usize },
    #[error("Sample recording exceeded its budget or could not be allocated")]
    Budget,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Cell {
    pub level: i32,
    pub dequantized: i32,
    pub residual: i32,
    pub prediction: u16,
    pub inter: [u16; 2],
}

pub struct Samples {
    pub before: Frame,
    cells: Cells,
    pub(super) references: [Option<Arc<Frame>>; 3],
}

// The full observer and point observer receive identical writes from the
// entropy, predictor and transform paths. Only the storage layout differs.
enum Cells {
    Full([Vec<Cell>; 3]),
    Point {
        plane: usize,
        x: usize,
        y: usize,
        selected: Option<Transform>,
        data: Vec<Cell>,
    },
}

pub(super) struct TransformCells<'a> {
    data: &'a mut [Cell],
    stride: usize,
    side: usize,
}

impl TransformCells<'_> {
    pub fn at(&mut self, index: usize) -> &mut Cell {
        &mut self.data[index / self.side * self.stride + index % self.side]
    }
}

impl Samples {
    /// Padded coordinates are allowed within the observed transform.
    pub fn cell(&self, plane: usize, x: usize, y: usize) -> Option<&Cell> {
        match &self.cells {
            Cells::Full(planes) => {
                let stride = self.before.planes.get(plane)?.stride;
                if x >= stride {
                    return None;
                }
                planes[plane].get(y.checked_mul(stride)?.checked_add(x)?)
            }
            Cells::Point {
                selected: Some(tx),
                data,
                ..
            } if tx.contains(plane, x, y) => data.get((y - tx.y) * tx.side() + x - tx.x),
            Cells::Point { .. } => None,
        }
    }
}

pub struct Inspection {
    pub blocks: Vec<Block>,
    pub ref_frame_idx: [u8; 3],
    pub segmented: bool,
    pub quantizers: [u8; 8],
    pub dequant: Dequant,
    pub filter_level: u8,
    pub lossless: bool,
    pub samples: Result<Samples, SampleError>,
    width: usize,
    height: usize,
    owners: Vec<u32>,
}

impl Inspection {
    /// The requested sample recording could not fit or be allocated.
    /// Block-only requests never report a limit.
    pub fn samples_limited(&self) -> bool {
        matches!(self.samples, Err(SampleError::Budget))
    }

    pub fn block(&self, x: usize, y: usize) -> Option<(usize, &Block)> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let index = self.owners[(y / 8) * self.width.div_ceil(8) + x / 8] as usize;
        Some((index, &self.blocks[index]))
    }
}

pub(super) struct Recording {
    map: Option<Inspection>,
    unit_bytes: usize,
    tile_start: usize,
    cells: Result<Cells, SampleError>,
}

impl Recording {
    pub fn new(h: &Header, frame: &Frame, capture: Capture, unit_bytes: usize) -> Self {
        let count = h.width.div_ceil(8) * h.height.div_ceil(8);
        let cells = Self::capture_cells(frame, capture);
        let map = (capture != Capture::Off).then(|| Inspection {
            blocks: Vec::new(),
            ref_frame_idx: h.ref_frame_idx(),
            segmented: h.segmentation.enabled,
            quantizers: h.quantizers,
            dequant: h.dequant,
            filter_level: h.filter.level,
            lossless: h.lossless,
            samples: Err(SampleError::NotRequested),
            width: h.width,
            height: h.height,
            owners: vec![0; count],
        });
        Self {
            map,
            cells,
            unit_bytes,
            tile_start: 0,
        }
    }

    /// Called immediately before the cursor takes the tile, after any
    /// size prefix. This is independent of header length and tile order.
    pub fn start_tile(&mut self, remaining: usize) {
        self.tile_start = self.unit_bytes - remaining;
    }

    fn block_span(tile_start: usize, bits: Range<usize>) -> Option<(BitPos, NonZeroU32)> {
        let width = NonZeroU32::new(u32::try_from(bits.len()).ok()?)?;
        let byte = u32::try_from(tile_start.checked_add(bits.start / 8)?).ok()?;
        Some((BitPos::new(byte, (bits.start % 8) as u8), width))
    }

    pub fn transform(&mut self, tx: Transform, stride: usize) -> Option<TransformCells<'_>> {
        let side = tx.side();
        match self.cells.as_mut().ok()? {
            Cells::Full(planes) => Some(TransformCells {
                data: &mut planes[tx.plane][tx.y * stride + tx.x..],
                stride,
                side,
            }),
            Cells::Point {
                plane,
                x,
                y,
                selected,
                data,
            } => {
                if !tx.contains(*plane, *x, *y) {
                    return None;
                }
                if selected.is_none() {
                    *selected = Some(tx);
                    data.resize(side * side, Cell::default());
                }
                Some(TransformCells {
                    data,
                    stride: side,
                    side,
                })
            }
        }
    }

    fn capture_cells(frame: &Frame, capture: Capture) -> Result<Cells, SampleError> {
        match capture {
            Capture::Off | Capture::Map => return Err(SampleError::NotRequested),
            Capture::Point { plane, x, y } => {
                if !frame
                    .planes
                    .get(plane)
                    .is_some_and(|p| x < p.width && y < p.height)
                {
                    return Err(SampleError::OutsidePicture { plane, x, y });
                }
                // Reserve for one maximum transform, before reconstruction.
                let mut data = Vec::new();
                data.try_reserve_exact(32 * 32)
                    .map_err(|_| SampleError::Budget)?;
                return Ok(Cells::Point {
                    plane,
                    x,
                    y,
                    selected: None,
                    data,
                });
            }
            Capture::Samples => {}
        }
        // The original 4096×2304 4:2:0 sample budget includes UV.
        const MAX: usize = 4096 * 2304 * 3 / 2;
        if frame.planes.iter().map(|p| p.data.len()).sum::<usize>() > MAX {
            return Err(SampleError::Budget);
        }
        let mut cells = [const { Vec::new() }; 3];
        for (dst, plane) in cells.iter_mut().zip(&frame.planes) {
            dst.try_reserve_exact(plane.data.len())
                .map_err(|_| SampleError::Budget)?;
            dst.resize(plane.data.len(), Cell::default());
        }
        Ok(Cells::Full(cells))
    }

    pub fn record(&mut self, mut block: Block, bits: Range<usize>) {
        let Some(map) = &mut self.map else { return };
        block.syntax = Self::block_span(self.tile_start, bits);
        let cols = map.width.div_ceil(8);
        let rows = map.height.div_ceil(8);
        let (w, h) = block.mode.mi_size();
        let (x, y) = (block.x / 8, block.y / 8);
        let index = map.blocks.len() as u32;
        map.blocks.push(block);
        for row in y..(y + h).min(rows) {
            let first = row * cols + x;
            map.owners[first..first + w.min(cols - x)].fill(index);
        }
    }

    pub fn finish(self, frame: &Frame, references: [Option<Arc<Frame>>; 3]) -> Option<Inspection> {
        let mut map = self.map?;
        map.samples = self.cells.map(|cells| Samples {
            before: frame.clone(),
            cells,
            references,
        });
        Some(map)
    }
}
