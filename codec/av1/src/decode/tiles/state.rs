//! Tile-local spatial state. One compact index per 4x4 points to the
//! corresponding leaf. Right and bottom overhangs are clipped on write.
use wire_codec::{ArithmeticTrace, ScopeSpec};

use crate::{
    headers::{self, FrameHeader},
    seq::Av1SequenceHeader,
};

use super::{FrameContext, Leaf, Result, Tile, TileError, cdf::Cdfs, entropy::Entropy};

#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    /// One-based index, zero until the block has been decoded.
    pub block: u32,
    pub tx: u8,
    pub kind: u8,
    pub segment_predicted: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct CoeffContext {
    pub level: u8,
    pub dc: i8,
}

pub(super) struct Reader<'a> {
    pub frame: &'a FrameContext,
    pub seq: &'a Av1SequenceHeader,
    pub h: &'a FrameHeader,
    pub r: Entropy<'a>,
    pub out: Tile,
    cells: Vec<Cell>,
    budget: usize,
    pub sb: usize,
    pub path: [u8; 6],
    pub sx: usize,
    pub sy: usize,
    pub planes: usize,
    pub read_deltas: bool,
    pub qindex: u8,
    pub delta_lf: [i8; 4],
    pub cdef_set: [bool; 4],
    pub wiener: [[[i16; 3]; 2]; 3],
    pub sgr: [[i16; 2]; 3],
    pub above: [Vec<CoeffContext>; 3],
    pub left: [Vec<CoeffContext>; 3],
    /// Each bit is one decoded 4x4 in this superblock, with a one-cell border.
    pub decoded: [[u64; 34]; 3],
    pub max_luma: [u32; 2],
}

impl<'a> Reader<'a> {
    pub fn new(
        frame: &'a FrameContext,
        bounds: headers::Tile,
        group: usize,
        bytes: &'a [u8],
        trace: &'a mut ArithmeticTrace,
        tables: Cdfs,
        budget: usize,
    ) -> Self {
        let h = &frame.h;
        let seq = &frame.seq;
        let color = &seq.color_config;
        let count =
            (bounds.mi_col_end - bounds.mi_col_start) * (bounds.mi_row_end - bounds.mi_row_start);
        Self {
            frame,
            seq,
            h,
            r: Entropy::new(bytes, tables, !h.disable_cdf_update, trace),
            out: Tile {
                bounds,
                group,
                blocks: Vec::new(),
                transforms: Vec::new(),
                levels: Vec::new(),
                restoration: Vec::new(),
                cdef: Vec::new(),
            },
            cells: vec![Cell::default(); count],
            budget,
            sb: if seq.tools.use_128x128_superblock {
                32
            } else {
                16
            },
            sx: color.subsampling_x as usize,
            sy: color.subsampling_y as usize,
            planes: if color.mono_chrome { 1 } else { 3 },
            path: [u8::MAX; 6],
            read_deltas: false,
            qindex: h.quant.base_q_idx,
            delta_lf: [0; 4],
            cdef_set: [false; 4],
            wiener: [[[3, -7, 15]; 2]; 3],
            sgr: [[-32, 31]; 3],
            above: std::array::from_fn(|_| vec![CoeffContext::default(); h.mi_cols + 32]),
            left: std::array::from_fn(|_| vec![CoeffContext::default(); h.mi_rows + 32]),
            decoded: [[0; 34]; 3],
            max_luma: [0; 2],
        }
    }

    pub fn decode(mut self, cancelled: &mut dyn FnMut() -> bool) -> Result<(Tile, Cdfs, usize)> {
        let bounds = &self.out.bounds;
        let cols = bounds.mi_col_start..bounds.mi_col_end;
        let rows = bounds.mi_row_start..bounds.mi_row_end;
        for y in rows.step_by(self.sb) {
            for x in cols.clone().step_by(self.sb) {
                if cancelled() {
                    return Err(TileError::Cancelled);
                }
                self.read_deltas = self.h.delta_q_present;
                self.cdef_set = [false; 4];
                self.clear_decoded(x, y);
                self.read_restoration(x, y)?;
                self.partition(x, y, self.sb)?;
            }
        }
        self.r.finish()?;
        Ok((self.out, self.r.tables, self.budget))
    }

    fn clear_decoded(&mut self, x: usize, y: usize) {
        let t = &self.out.bounds;
        for p in 0..self.planes {
            let (sx, sy) = self.subsampling(p);
            let w = ((t.mi_col_end - x) >> sx).min((self.sb >> sx) + 1);
            let h = ((t.mi_row_end - y) >> sy).min(self.sb >> sy);
            self.decoded[p].fill(0);
            self.decoded[p][0] = (1u64 << (w + 1)) - 1;
            self.decoded[p][1..=h].fill(1);
        }
    }

    pub fn subsampling(&self, plane: usize) -> (usize, usize) {
        if plane == 0 {
            (0, 0)
        } else {
            (self.sx, self.sy)
        }
    }

    pub fn scope<T>(
        &mut self,
        scope: ScopeSpec,
        index: usize,
        read: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let handle = self.r.trace.enter(scope, Some(index as u32));
        let result = read(self);
        self.r.trace.exit(handle);
        result
    }

    pub fn charge<T>(&mut self, count: usize) -> Result<()> {
        self.budget = self
            .budget
            .checked_sub(size_of::<T>().saturating_mul(count))
            .ok_or(TileError::Limit)?;
        Ok(())
    }

    fn index(&self, x: usize, y: usize) -> Option<usize> {
        let b = &self.out.bounds;
        if x < b.mi_col_start || x >= b.mi_col_end || y < b.mi_row_start || y >= b.mi_row_end {
            return None;
        }
        Some((y - b.mi_row_start) * (b.mi_col_end - b.mi_col_start) + (x - b.mi_col_start))
    }

    pub fn cell(&self, x: usize, y: usize) -> Option<Cell> {
        self.index(x, y).map(|index| self.cells[index])
    }

    pub fn at(&self, x: usize, y: usize) -> Option<&Leaf> {
        let block = self.cell(x, y)?.block.checked_sub(1)?;
        self.out.blocks.get(block as usize)
    }

    pub fn neighbors(&self, x: usize, y: usize) -> [Option<&Leaf>; 2] {
        [self.at(x.wrapping_sub(1), y), self.at(x, y.wrapping_sub(1))]
    }

    pub fn fill(&mut self, x: usize, y: usize, w: usize, h: usize, set: impl Fn(&mut Cell)) {
        let t = &self.out.bounds;
        if x >= t.mi_col_end {
            return;
        }
        let len = w.min(t.mi_col_end - x);
        for row in y..(y + h).min(t.mi_row_end) {
            if let Some(start) = self.index(x, row) {
                for cell in &mut self.cells[start..start + len] {
                    set(cell);
                }
            }
        }
    }
}
