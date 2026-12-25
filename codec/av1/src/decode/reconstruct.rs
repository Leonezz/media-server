//! Reconstruct coding blocks in bitstream order. An inter predictor covers
//! the complete block before any residual is added. An intra predictor can
//! depend on the preceding transform, including reconstructed luma for CfL.

use std::sync::Arc;

use super::{
    Frame,
    frame::Area,
    inspect::{Capture, Recording, SampleError},
    inter, intra,
    quant::Quantizer,
    tiles::{Leaf, Tile, TileError, Transform},
    transform,
};
use crate::{headers::FrameHeader, seq::Av1SequenceHeader};

pub(super) struct Reconstructed {
    pub frame: Frame,
    pub recording: Result<Recording, SampleError>,
    pub used: u8,
}

pub(super) struct Context<'a> {
    pub seq: &'a Av1SequenceHeader,
    pub header: &'a FrameHeader,
    pub references: &'a [Option<Arc<Frame>>; 8],
    pub result: Reconstructed,
}

/// Raster lookup for already reconstructed neighbours. The syntax reader
/// has its own entropy contexts, which need not live through reconstruction.
pub(super) struct Neighbors<'a> {
    tile: &'a Tile,
    width: usize,
    blocks: Vec<u32>,
}

impl<'a> Neighbors<'a> {
    fn new(tile: &'a Tile) -> Self {
        let width = tile.bounds.mi_col_end - tile.bounds.mi_col_start;
        let height = tile.bounds.mi_row_end - tile.bounds.mi_row_start;
        Self {
            tile,
            width,
            blocks: vec![u32::MAX; width * height],
        }
    }

    pub fn get(&self, x: usize, y: usize) -> Option<&'a Leaf> {
        let grid = &self.tile.bounds;
        if x >= grid.mi_col_end || y >= grid.mi_row_end {
            return None;
        }
        let col = x.checked_sub(grid.mi_col_start)?;
        let row = y.checked_sub(grid.mi_row_start)?;
        self.tile
            .blocks
            .get(self.blocks[row * self.width + col] as usize)
    }

    fn commit(&mut self, index: usize, b: &Leaf) {
        let grid = &self.tile.bounds;
        let left = usize::from(b.x) / 4 - grid.mi_col_start;
        let top = usize::from(b.y) / 4 - grid.mi_row_start;
        let right = (left + usize::from(b.width) / 4).min(self.width);
        let bottom = (top + usize::from(b.height) / 4).min(grid.mi_row_end - grid.mi_row_start);
        for row in top..bottom {
            self.blocks[row * self.width + left..row * self.width + right].fill(index as u32);
        }
    }
}

pub(super) fn picture(
    seq: &Av1SequenceHeader,
    header: &FrameHeader,
    tiles: &[Tile],
    references: &[Option<Arc<Frame>>; 8],
    capture: Capture,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<Reconstructed, TileError> {
    let frame = Frame::new(header.width, header.height, seq.color_config)?;
    let recording = Recording::new(&frame, header, tiles, capture);
    let mut ctx = Context {
        seq,
        header,
        references,
        result: Reconstructed {
            frame,
            recording,
            used: 0,
        },
    };
    let mut predictor = [0i32; 64 * 64];
    let mut coeffs = [0i32; 64 * 64];
    for tile in tiles {
        let mut neighbors = Neighbors::new(tile);
        for (index, block) in tile.blocks.iter().enumerate() {
            if cancelled() {
                return Err(TileError::Cancelled);
            }
            if let Ok(rec) = &mut ctx.result.recording {
                rec.begin();
            }
            if block.inter {
                inter::predict(&mut ctx, &neighbors, block)?;
            }
            for tx in &tile.transforms[block.transforms.clone()] {
                let len = usize::from(tx.width) * usize::from(tx.height);
                ctx.add_transform(
                    block,
                    tx,
                    &tile.levels[tx.levels.clone()],
                    &mut predictor[..len],
                    &mut coeffs[..len],
                )?;
            }
            neighbors.commit(index, block);
        }
    }
    Ok(ctx.result)
}

impl Context<'_> {
    fn add_transform(
        &mut self,
        b: &Leaf,
        tx: &Transform,
        levels: &[i32],
        predictor: &mut [i32],
        residual: &mut [i32],
    ) -> Result<(), TileError> {
        let area = Area::transform(tx, self.seq.color_config);
        let Area {
            plane, x, y, w, h, ..
        } = area;
        let picture = &mut self.result.frame;
        let depth = picture.bit_depth;
        let mut capture = self
            .result
            .recording
            .as_mut()
            .ok()
            .filter(|rec| rec.observes(area));
        if !b.inter {
            intra::predict(picture, b, tx, predictor, capture.as_deref_mut())?;
        }
        let surface = &mut picture.planes[plane];
        if b.inter && levels.is_empty() && capture.is_none() {
            return Ok(());
        }
        if let Some(kind) = tx.kind {
            let q = Quantizer::new(&self.header.quant, plane, b.qindex, depth, b.lossless);
            q.expand(levels, residual, w, h, kind);
            if let Some(rec) = &mut capture {
                let tw = w.min(32);
                for (i, &level) in levels.iter().enumerate() {
                    let (u, v) = (i % tw, i / tw);
                    if let Some(cell) = rec.cell_mut(plane, surface.stride, x + u, y + v) {
                        cell.level = level;
                        cell.dequantized = residual[v * w + u];
                    }
                }
            }
            transform::inverse(residual, tx.size, kind, b.lossless, depth);
        } else {
            residual.fill(0);
        }
        let max = (1 << depth) - 1;
        for row in 0..h {
            let offset = (y + row) * surface.stride + x;
            for col in 0..w {
                let i = row * w + col;
                let index = offset + col;
                let pred = if b.inter {
                    i32::from(surface.data[index])
                } else {
                    predictor[i]
                };
                surface.data[index] = (pred + residual[i]).clamp(0, max) as u16;
                if let Some(rec) = &mut capture
                    && let Some(cell) = rec.cell_mut(plane, surface.stride, x + col, y + row)
                {
                    cell.prediction = pred as u16;
                    cell.residual = residual[i];
                }
            }
        }
        Ok(())
    }
}
