//! Optional observations of the actual reconstruction. The decoder only
//! keeps the requested picture. Playback and prerequisite pictures retain
//! neither the transform map nor the sample surfaces.

use std::{ops::Range, sync::Arc};

use crate::{
    headers::FrameHeader,
    seq::{Av1ColorConfig, Av1SequenceHeader},
};

use super::{
    Frame,
    filters::{Stages, Upscale},
    frame::Area,
    inter::Prediction,
    tiles::{Cdef, Leaf, Restoration, Tile, Transform},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Capture {
    #[default]
    Off,
    Blocks,
    Samples,
    /// One transform at the selected component's output coordinates,
    /// before any display conversion but after horizontal super-resolution.
    Point {
        plane: usize,
        x: u32,
        y: u32,
    },
}

/// Failure to record sample history does not invalidate the reconstructed picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SampleError {
    #[error("Sample history was not requested")]
    NotRequested,
    #[error("Sample ({x}, {y}) is outside output plane {plane}")]
    OutsidePicture { plane: usize, x: u32, y: u32 },
    #[error("No transform covers the requested sample")]
    MissingTransform,
    #[error("Sample recording exceeded its budget or could not be allocated")]
    Budget,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Cell {
    pub level: i32,
    pub dequantized: i32,
    pub residual: i32,
    pub prediction: u16,
    /// Filter outputs before rounding to the native sample depth.
    pub(super) inter: [i32; 2],
    pub(super) weight: u8,
    pub(super) palette_index: u8,
    pub(super) palette_value: u16,
}

#[derive(Debug)]
pub struct Samples {
    pub before: Frame,
    pub stages: Stages,
    pub(super) references: [Option<Arc<Frame>>; 8],
    pub(super) reconstruction: Recording,
}

impl Samples {
    /// Padded coordinates in the coded plane. A point observation owns
    /// only its transform, even if the rest of the picture was decoded.
    pub fn cell(&self, plane: usize, x: usize, y: usize) -> Option<&Cell> {
        let p = self.before.planes.get(plane)?;
        if x >= p.stride || y >= p.data.len() / p.stride {
            return None;
        }
        let i = self.reconstruction.index(plane, p.stride, x, y)?;
        self.reconstruction.cells[plane].get(i)
    }
}

#[derive(Debug)]
pub(super) struct Recording {
    cells: Box<[Vec<Cell>]>,
    focus: Option<Area>,
    predictions: Vec<Prediction>,
    prediction_limit: usize,
    blocks: Vec<Range<usize>>,
}

impl Recording {
    // The detail budget is separate from the reference-picture limit.
    // Preserve normal decoding and block geometry when samples do not fit.
    const LIMIT: usize = 256 * 1024 * 1024;

    fn prediction_budget(
        frame: &Frame,
        output_width: usize,
        count: usize,
        focus: Option<Area>,
        limit: usize,
    ) -> Option<usize> {
        // Charge cells and the pre-filter, deblocked and CDEF surfaces at
        // coded size. The final resampling stage uses the wider output grid.
        let coded = frame.planes.iter().map(|p| p.data.len()).sum::<usize>();
        let output = frame.padded_samples(output_width)?;
        let cells = focus.map_or(coded, |a| a.w * a.h);
        let base = cells
            .checked_mul(size_of::<Cell>())?
            .checked_add(coded.checked_mul(3 * size_of::<u16>())?)?
            .checked_add(output.checked_mul(size_of::<u16>())?)?
            .checked_add(count.checked_mul(size_of::<Range<usize>>())?)?;
        Some(limit.checked_sub(base)? / size_of::<Prediction>())
    }

    pub(super) fn new(
        frame: &Frame,
        header: &FrameHeader,
        tiles: &[Tile],
        capture: Capture,
    ) -> Result<Self, SampleError> {
        let focus = match capture {
            Capture::Off | Capture::Blocks => return Err(SampleError::NotRequested),
            Capture::Samples => None,
            Capture::Point { plane, x, y } => {
                let outside = SampleError::OutsidePicture { plane, x, y };
                let src = frame.planes.get(plane).ok_or(outside)?;
                let (sx, _) = frame.color.subsampling(plane);
                if x as usize >= header.upscaled_width.div_ceil(1 << sx) || y as usize >= src.height
                {
                    return Err(outside);
                }
                let x = Upscale::new(header, sx as u32).coded(x) as usize;
                let y = y as usize;
                let area = tiles
                    .iter()
                    .flat_map(|t| &t.transforms)
                    .filter(|tx| usize::from(tx.plane) == plane)
                    .map(|tx| Area::transform(tx, frame.color))
                    .find(|a| a.contains(plane, x, y))
                    .ok_or(SampleError::MissingTransform)?;
                Some(area)
            }
        };
        let count = tiles.iter().map(|tile| tile.blocks.len()).sum::<usize>();
        let prediction_limit =
            Self::prediction_budget(frame, header.upscaled_width, count, focus, Self::LIMIT)
                .ok_or(SampleError::Budget)?;
        let mut cells = vec![Vec::new(); frame.planes.len()].into_boxed_slice();
        for (i, (buffer, plane)) in cells.iter_mut().zip(&frame.planes).enumerate() {
            let len = match focus {
                Some(a) if a.plane == i => a.w * a.h,
                Some(_) => continue,
                None => plane.data.len(),
            };
            buffer
                .try_reserve_exact(len)
                .map_err(|_| SampleError::Budget)?;
            buffer.resize(len, Cell::default());
        }
        let mut blocks = Vec::new();
        blocks
            .try_reserve_exact(count)
            .map_err(|_| SampleError::Budget)?;
        Ok(Self {
            cells,
            focus,
            predictions: Vec::new(),
            prediction_limit,
            blocks,
        })
    }

    #[inline]
    fn index(&self, plane: usize, stride: usize, x: usize, y: usize) -> Option<usize> {
        if let Some(a) = self.focus {
            if !a.contains(plane, x, y) {
                return None;
            }
            return Some((y - a.y) * a.w + x - a.x);
        }
        Some(y * stride + x)
    }

    #[inline]
    pub(super) fn cell_mut(
        &mut self,
        plane: usize,
        stride: usize,
        x: usize,
        y: usize,
    ) -> Option<&mut Cell> {
        let index = self.index(plane, stride, x, y)?;
        Some(&mut self.cells[plane][index])
    }

    pub(super) fn observes(&self, area: Area) -> bool {
        self.focus.is_none_or(|focus| focus.intersects(area))
    }

    pub(super) fn begin(&mut self) {
        let n = self.predictions.len();
        self.blocks.push(n..n);
    }

    pub(super) fn observe(&mut self, prediction: Prediction) -> Result<(), SampleError> {
        if !self.observes(prediction.area) {
            return Ok(());
        }
        let block = self
            .blocks
            .last_mut()
            .ok_or(SampleError::MissingTransform)?;
        let len = self.predictions.len();
        if len >= self.prediction_limit {
            return Err(SampleError::Budget);
        }
        if len == self.predictions.capacity() {
            let additional = len.max(256).min(self.prediction_limit - len);
            self.predictions
                .try_reserve_exact(additional)
                .map_err(|_| SampleError::Budget)?;
        }
        self.predictions.push(prediction);
        block.end += 1;
        Ok(())
    }

    pub(super) fn predictions(&self, block: usize) -> Option<&[Prediction]> {
        self.predictions.get(self.blocks.get(block)?.clone())
    }
}

#[derive(Debug, Clone, Copy)]
struct Location {
    tile: u16,
    block: u32,
    transform: u32,
}

impl Location {
    const NONE: Self = Self {
        tile: u16::MAX,
        block: 0,
        transform: 0,
    };
}

#[derive(Debug)]
pub struct Inspection {
    pub superblock: usize,
    pub tiles: Vec<Tile>,
    pub samples: Result<Samples, SampleError>,
    color: Av1ColorConfig,
    sizes: [(usize, usize); 3],
    map: [Vec<Location>; 3],
    offsets: Vec<usize>,
    cdef: Vec<Cdef>,
    restoration: Vec<Restoration>,
}

impl Inspection {
    pub(super) fn new(
        seq: &Av1SequenceHeader,
        width: usize,
        height: usize,
        tiles: Vec<Tile>,
        samples: Result<Samples, SampleError>,
    ) -> Self {
        let color = seq.color_config;
        let sizes = std::array::from_fn(|p| {
            if p >= color.plane_count() {
                return (0, 0);
            }
            let (sx, sy) = color.subsampling(p);
            (width.div_ceil(1 << sx), height.div_ceil(1 << sy))
        });
        let strides = sizes.map(|(w, _)| w.div_ceil(4));
        let rows = sizes.map(|(_, h)| h.div_ceil(4));
        let mut map: [Vec<Location>; 3] =
            std::array::from_fn(|p| vec![Location::NONE; strides[p] * rows[p]]);
        let mut offsets = Vec::with_capacity(tiles.len());
        let mut count = 0;
        let mut cdef = Vec::new();
        let mut restoration = Vec::new();
        for (t, tile) in tiles.iter().enumerate() {
            offsets.push(count);
            cdef.extend_from_slice(&tile.cdef);
            restoration.extend_from_slice(&tile.restoration);
            for (b, block) in tile.blocks.iter().enumerate() {
                count += 1;
                for index in block.transforms.clone() {
                    let tx = &tile.transforms[index];
                    let p = usize::from(tx.plane);
                    let left = usize::from(tx.x) / 4;
                    let top = usize::from(tx.y) / 4;
                    let right = (left + usize::from(tx.width) / 4).min(strides[p]);
                    let bottom = (top + usize::from(tx.height) / 4).min(rows[p]);
                    if left >= right {
                        continue;
                    }
                    let location = Location {
                        tile: t as u16,
                        block: b as u32,
                        transform: index as u32,
                    };
                    for row in top..bottom {
                        let base = row * strides[p];
                        map[p][base + left..base + right].fill(location);
                    }
                }
            }
        }
        cdef.sort_unstable_by_key(|c| (c.y, c.x));
        restoration.sort_unstable_by_key(|r| (r.plane, r.row, r.col));
        Self {
            superblock: if seq.tools.use_128x128_superblock {
                128
            } else {
                64
            },
            tiles,
            samples,
            color,
            sizes,
            map,
            offsets,
            cdef,
            restoration,
        }
    }

    /// The decoder reconstructed the picture, but the requested sample
    /// recording exceeded its budget or could not be allocated. Block-only
    /// requests never report a limit.
    pub fn samples_limited(&self) -> bool {
        matches!(self.samples, Err(SampleError::Budget))
    }

    pub fn block_count(&self) -> usize {
        self.tiles.iter().map(|t| t.blocks.len()).sum()
    }

    /// Wire Inspect block scope in the complete OBU owning this block.
    /// The index is the frame-wide ordinal returned by [Self::at]. Arithmetic
    /// decisions without their own physical bits have no independent span.
    pub fn block_bits(&self, index: usize) -> Option<Range<u64>> {
        let t = self
            .offsets
            .partition_point(|&start| start <= index)
            .checked_sub(1)?;
        let tile = self.tiles.get(t)?;
        let (pos, width) = tile.blocks.get(index - self.offsets[t])?.syntax?;
        let bytes = &tile.bounds.range;
        let limit = u64::from(u32::try_from(bytes.end).ok()?) * 8;
        let start = u64::from(u32::try_from(bytes.start).ok()?) * 8 + pos.to_wire_bits();
        let end = start + u64::from(width.get());
        (end <= limit).then_some(start..end)
    }

    /// Resolve plane coordinates to a frame-wide block ordinal, its mode
    /// record, and the exact transform covering the sample.
    pub fn at(&self, plane: usize, x: usize, y: usize) -> Option<(usize, &Leaf, &Transform)> {
        let &(width, height) = self.sizes.get(plane)?;
        if x >= width || y >= height {
            return None;
        }
        let stride = width.div_ceil(4);
        let index = (y / 4).checked_mul(stride)?.checked_add(x / 4)?;
        let hit = *self.map[plane].get(index)?;
        let slot = usize::from(hit.tile);
        let tile = self.tiles.get(slot)?;
        let i = hit.block as usize;
        Some((
            self.offsets[slot] + i,
            tile.blocks.get(i)?,
            tile.transforms.get(hit.transform as usize)?,
        ))
    }

    pub fn cdef_index(&self, plane: usize, x: usize, y: usize) -> Option<u8> {
        let &(width, height) = self.sizes.get(plane)?;
        if x >= width || y >= height {
            return None;
        }
        let (sx, sy) = self.color.subsampling(plane);
        let key = (((y << sy) & !63) as u16, ((x << sx) & !63) as u16);
        self.cdef
            .binary_search_by_key(&key, |c| (c.y, c.x))
            .ok()
            .map(|idx| self.cdef[idx].index)
    }

    /// The last unit in each direction absorbs a short remainder. Restoration
    /// stripes begin eight luma rows above the corresponding grid boundary.
    pub fn restoration_at(
        &self,
        header: &crate::headers::FrameHeader,
        plane: usize,
        x: usize,
        y: usize,
    ) -> Option<&Restoration> {
        let layout = &header.restoration;
        if plane >= self.color.plane_count() {
            return None;
        }
        let (sx, sy) = self.color.subsampling(plane);
        let size = *layout.unit_size.get(plane)?;
        let width = header.upscaled_width.div_ceil(1 << sx);
        let height = header.height.div_ceil(1 << sy);
        if size == 0 || x >= width || y >= height || layout.frame_restoration_type[plane] == 0 {
            return None;
        }
        let row = ((y + (8 >> sy)) / size).min(layout.unit_count(plane, height) - 1);
        let col = (x / size).min(layout.unit_count(plane, width) - 1);
        let key = (plane as u8, row as u16, col as u16);
        let idx = self
            .restoration
            .binary_search_by_key(&key, |r| (r.plane, r.row, r.col))
            .ok()?;
        self.restoration.get(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_recordings_are_distinct_from_unrequested_samples() {
        let seq = crate::headers::tests::sequence();
        for error in [
            SampleError::NotRequested,
            SampleError::Budget,
            SampleError::MissingTransform,
        ] {
            let inspected = Inspection::new(&seq, 66, 50, Vec::new(), Err(error));
            assert_eq!(inspected.samples_limited(), error == SampleError::Budget);
            assert_eq!(inspected.samples.unwrap_err(), error);
        }
    }

    #[test]
    fn samples_and_wider_output_leave_only_the_remaining_budget_for_predictions() {
        let frame = Frame::new(97, 65, Av1ColorConfig::default()).unwrap();
        let coded = 128 * 128 * 3 / 2;
        let scaled = 256 * 128 * 3 / 2;
        let samples = coded * (size_of::<Cell>() + 3 * size_of::<u16>())
            + scaled * size_of::<u16>()
            + 3 * size_of::<Range<usize>>();
        assert_eq!(frame.padded_samples(97), Some(coded));
        assert_eq!(frame.padded_samples(194), Some(scaled));
        assert_eq!(
            Recording::prediction_budget(&frame, 194, 3, None, samples - 1),
            None
        );
        assert_eq!(
            Recording::prediction_budget(&frame, 194, 3, None, samples),
            Some(0)
        );
        assert_eq!(
            Recording::prediction_budget(&frame, 194, 3, None, samples + size_of::<Prediction>()),
            Some(1)
        );
        assert_eq!(
            Recording::prediction_budget(&frame, usize::MAX, 3, None, usize::MAX),
            None
        );
    }
}
