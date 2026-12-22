//! VP9 §6.4. Tile columns isolate the left context. The row above an
//! independently initialized arithmetic tile still supplies spatial modes.
use wire_codec::ByteCursor;

use super::{
    Block, DecodeError, Header, MiInfo, Model,
    boolean::{self, Bool},
    picture::{Reference, Surface},
    probabilities::Coding,
    syntax::Syntax,
    tables::KF_PARTITION_PROBS,
};

pub(super) struct Picture<'a> {
    pub h: &'a Header,
    pub coding: Coding,
    pub model: &'a mut Model,
    pub refs: [Option<Reference>; 3],
    pub previous: &'a [MiInfo],
    pub segments: &'a [u8],
    pub cols: usize,
    pub rows: usize,
    pub tile_start: usize,
    pub tile_end: usize,
    pub surface: Option<Surface>,
    pub grid: Vec<MiInfo>,
    pub used_slots: u8,
    above_partition: Vec<u8>,
    left_partition: [u8; 8],
    pub above_coeff: [Vec<bool>; 3],
    pub left_coeff: [[bool; 16]; 3],
}

impl<'a> Picture<'a> {
    pub fn new(
        h: &'a Header,
        coding: Coding,
        model: &'a mut Model,
        refs: [Option<Reference>; 3],
        previous: &'a [MiInfo],
        segments: &'a [u8],
        surface: Option<Surface>,
    ) -> Self {
        let cols = h.width.div_ceil(8);
        let rows = h.height.div_ceil(8);
        Self {
            h,
            coding,
            model,
            refs,
            previous,
            segments,
            cols,
            rows,
            tile_start: 0,
            tile_end: cols,
            surface,
            grid: vec![MiInfo::default(); cols * rows],
            used_slots: 0,
            above_partition: vec![0; cols.next_multiple_of(8)],
            left_partition: [0; 8],
            above_coeff: std::array::from_fn(|_| vec![false; cols.next_multiple_of(8) * 2]),
            left_coeff: [[false; 16]; 3],
        }
    }

    pub fn decode(
        &mut self,
        c: &mut impl ByteCursor,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), DecodeError> {
        let f = Syntax::F;
        let nx = 1 << self.h.tile_cols_log2;
        let ny = 1 << self.h.tile_rows_log2;
        let edge =
            |i: usize, count: usize, cells: usize| (8 * (i * cells.div_ceil(8) / count)).min(cells);
        for ty in 0..ny {
            let top = edge(ty, ny, self.rows);
            let bottom = edge(ty + 1, ny, self.rows);
            for tx in 0..nx {
                self.tile_start = edge(tx, nx, self.cols);
                self.tile_end = edge(tx + 1, nx, self.cols);
                let index = ty * nx + tx;
                let len = if index + 1 == nx * ny {
                    c.remaining()
                } else {
                    c.u32_be_indexed(f.tile_size, index as u32)? as usize
                };
                if let Some(surface) = &mut self.surface {
                    surface.recording.start_tile(c.remaining());
                }
                boolean::partition(c, f.tile, Some(index as u32), len, |b| {
                    for row in (top..bottom).step_by(8) {
                        self.left_partition.fill(0);
                        self.left_coeff.fill([false; 16]);
                        for col in (self.tile_start..self.tile_end).step_by(8) {
                            if cancelled() {
                                return Err(DecodeError::Cancelled);
                            }
                            let sb = row / 8 * self.cols.div_ceil(8) + col / 8;
                            b.scope(f.superblock, Some(sb as u32), |b| {
                                self.partition(b, col, row, 3, [255; 4])
                            })?;
                        }
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn partition(
        &mut self,
        b: &mut Bool<'_>,
        x: usize,
        y: usize,
        log: u8,
        mut path: [u8; 4],
    ) -> Result<(), DecodeError> {
        if x >= self.cols || y >= self.rows {
            return Ok(());
        }
        let units = 1 << log;
        let half = units / 2;
        let above = &self.above_partition[x..x + units];
        let left = &self.left_partition[y % 8..y % 8 + units];
        let mask = 1 << (3 - log);
        let smaller = |v: &[u8]| usize::from(v.iter().any(|a| a & mask != 0));
        let ctx = usize::from(log) * 4 + smaller(above) + 2 * smaller(left);
        let has_cols = x + half < self.cols;
        let has_rows = y + half < self.rows;
        let symbol = self.split(b, ctx, has_cols, has_rows);
        b.check()?;
        path[usize::from(3 - log)] = symbol;
        let size = 3 * (log + 1) - symbol;
        if log > 0 && symbol == 3 {
            for i in 0..4 {
                let dx = (i & 1) * half;
                let dy = (i >> 1) * half;
                if x + dx < self.cols && y + dy < self.rows {
                    b.scope(Syntax::F.partition_node, Some(i as u32), |b| {
                        self.partition(b, x + dx, y + dy, log - 1, path)
                    })?;
                }
            }
        } else {
            self.block(b, x, y, size, path)?;
            if log > 0 {
                if symbol == 1 && has_rows {
                    self.block(b, x, y + half, size, path)?;
                }
                if symbol == 2 && has_cols {
                    self.block(b, x + half, y, size, path)?;
                }
            }
            let (w, h) = self.grid[y * self.cols + x].dimensions();
            self.above_partition[x..x + units].fill(15 >> (w / 4).ilog2());
            self.left_partition[y % 8..y % 8 + units].fill(15 >> (h / 4).ilog2());
        }
        Ok(())
    }

    fn split(&mut self, b: &mut Bool<'_>, ctx: usize, cols: bool, rows: bool) -> u8 {
        let probs = &mut self.model.partition[ctx];
        let p = if self.h.intra {
            KF_PARTITION_PROBS[ctx]
        } else {
            probs.map(|v| v.value)
        };
        // On clipped boundaries only one or no decisions are coded, but
        // adaptation still counts the decoded partition in the full tree.
        let symbol = match (cols, rows) {
            (true, true) => p.iter().take_while(|&&prob| b.raw(prob)).count() as u8,
            (true, false) => {
                if b.raw(p[1]) {
                    3
                } else {
                    1
                }
            }
            (false, true) => {
                if b.raw(p[2]) {
                    3
                } else {
                    2
                }
            }
            (false, false) => 3,
        };
        if !self.h.intra {
            for (i, bin) in probs.iter_mut().enumerate().take(usize::from(symbol) + 1) {
                bin.count(i < usize::from(symbol));
            }
        }
        b.number(Syntax::F.partition, symbol)
    }

    fn block(
        &mut self,
        b: &mut Bool<'_>,
        col: usize,
        row: usize,
        size: u8,
        path: [u8; 4],
    ) -> Result<(), DecodeError> {
        let index = row * self.cols + col;
        b.scope(Syntax::F.block, Some(index as u32), |b| {
            let start = b.position();
            let mode = self.modes(b, col, row, size)?;
            let mut block = Block {
                x: col * 8,
                y: row * 8,
                mode,
                path,
                have_left: col > self.tile_start,
                syntax: None,
            };
            let nonzero = self.residual(b, &block)?;
            if mode.is_inter() && size >= super::BLOCK_8X8 && !nonzero {
                block.mode.skip = true;
            }
            let (width, height) = mode.mi_size();
            for y in row..(row + height).min(self.rows) {
                let first = y * self.cols + col;
                self.grid[first..first + width.min(self.cols - col)].fill(block.mode);
            }
            b.check()?;
            if let Some(surface) = &mut self.surface {
                surface.recording.record(block, start..b.position());
            }
            Ok(())
        })
    }
}
