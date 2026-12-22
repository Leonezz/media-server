//! Optional observations of the actual reconstruction. The decoder only
//! keeps the requested picture. Playback and prerequisite pictures retain
//! neither the transform map nor the sample surfaces.

use std::{ops::Range, sync::Arc};

use crate::seq::{Av1ColorConfig, Av1SequenceHeader};

use super::{
    Frame,
    filters::Stages,
    inter::Prediction,
    tiles::{Cdef, Leaf, Restoration, Tile, Transform},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Capture {
    #[default]
    Off,
    Blocks,
    Samples,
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
    pub reconstruction: Recording,
}

#[derive(Debug)]
pub struct Recording {
    pub cells: Box<[Vec<Cell>]>,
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
        limit: usize,
    ) -> Option<usize> {
        // Charge cells and the pre-filter, deblocked and CDEF surfaces at
        // coded size. The final resampling stage uses the wider output grid.
        let coded = frame.planes.iter().map(|p| p.data.len()).sum::<usize>();
        let output = frame.padded_samples(output_width)?;
        let base = coded
            .checked_mul(size_of::<Cell>() + 3 * size_of::<u16>())?
            .checked_add(output.checked_mul(size_of::<u16>())?)?
            .checked_add(count.checked_mul(size_of::<Range<usize>>())?)?;
        Some(limit.checked_sub(base)? / size_of::<Prediction>())
    }

    pub(super) fn new(frame: &Frame, output_width: usize, tiles: &[Tile]) -> Option<Self> {
        let count = tiles.iter().map(|tile| tile.blocks.len()).sum::<usize>();
        let prediction_limit = Self::prediction_budget(frame, output_width, count, Self::LIMIT)?;
        let mut cells = vec![Vec::new(); frame.planes.len()].into_boxed_slice();
        for (buffer, plane) in cells.iter_mut().zip(&frame.planes) {
            buffer.try_reserve_exact(plane.data.len()).ok()?;
            buffer.resize(plane.data.len(), Cell::default());
        }
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(count).ok()?;
        Some(Self {
            cells,
            predictions: Vec::new(),
            prediction_limit,
            blocks,
        })
    }

    pub(super) fn begin(&mut self) {
        let n = self.predictions.len();
        self.blocks.push(n..n);
    }

    pub(super) fn observe(&mut self, prediction: Prediction) -> bool {
        // The observer must never make an otherwise valid picture fail.
        let Some(block) = self.blocks.last_mut() else {
            return false;
        };
        let len = self.predictions.len();
        if len >= self.prediction_limit {
            return false;
        }
        if len == self.predictions.capacity() {
            let additional = len.max(256).min(self.prediction_limit - len);
            if self.predictions.try_reserve_exact(additional).is_err() {
                return false;
            }
        }
        self.predictions.push(prediction);
        block.end += 1;
        true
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
    pub samples: Option<Samples>,
    samples_limited: bool,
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
        capture: Capture,
        samples: Option<Samples>,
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
            samples_limited: capture == Capture::Samples && samples.is_none(),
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
        self.samples_limited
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
        for request in [Capture::Blocks, Capture::Samples] {
            let inspected = Inspection::new(&seq, 66, 50, Vec::new(), request, None);
            assert_eq!(inspected.samples_limited(), request == Capture::Samples);
            assert!(inspected.samples.is_none());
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
            Recording::prediction_budget(&frame, 194, 3, samples - 1),
            None
        );
        assert_eq!(
            Recording::prediction_budget(&frame, 194, 3, samples),
            Some(0)
        );
        assert_eq!(
            Recording::prediction_budget(&frame, 194, 3, samples + size_of::<Prediction>()),
            Some(1)
        );
        assert_eq!(
            Recording::prediction_budget(&frame, usize::MAX, 3, usize::MAX),
            None
        );
    }
}
