//! Transform geometry, split contexts, and prediction boundaries
//! (AV1 §§5.11.15–17, 5.11.34–38, 7.11.2.8).
use wire_codec::WireSchema;

use super::{
    Edges, HEIGHT, Leaf, Result, TileError, Transform, WIDTH, cdf::Model, state::Reader, tx_height,
    tx_width,
};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_scope(
    transform,
    doc = "Transform block coefficient group within a non-skip coding block, indexed sequentially within the block across 64x64 regions and planes, containing Coeff syntax."
)]
#[wire_transient(
    tx_depth,
    domain = Numeric,
    doc = "Adaptive symbol for non-lossless intra blocks (> 4x4) in TX_MODE_SELECT specifying how many times to halve the maximum luma transform size (0-1 for max dim 8, 0-2 otherwise)."
)]
#[wire_transient(
    txfm_split,
    domain = Flag,
    doc = "Adaptive flag for non-skip, non-lossless inter blocks in TX_MODE_SELECT at transform depths 0-1. True recursively splits the luma transform region and false keeps the current size."
)]
struct Residual;

const SPLIT: [u8; 19] = [0, 0, 1, 2, 3, 0, 0, 1, 1, 2, 2, 3, 3, 5, 6, 7, 8, 9, 10];

fn size_id(w: usize, h: usize) -> Result<u8> {
    WIDTH
        .iter()
        .zip(HEIGHT)
        .position(|(&a, b)| w == a as usize && h == b as usize)
        .map(|i| i as u8)
        .ok_or(TileError::Invalid("unsupported plane transform dimensions"))
}

impl Reader<'_> {
    pub(super) fn residual(&mut self, b: &Leaf) -> Result<()> {
        let y_size = self.read_tx_size(b)?;
        let uv_size = if b.chroma && !b.lossless {
            let width = (usize::from(b.width) >> self.sx).clamp(4, 32);
            let height = (usize::from(b.height) >> self.sy).clamp(4, 32);
            size_id(width, height)?
        } else {
            0
        };
        // Each 64x64 luma region precedes both its corresponding chroma
        // regions. A 128x128 leaf therefore alternates planes four times.
        for dy in (0..b.h4()).step_by(16) {
            for dx in (0..b.w4()).step_by(16) {
                for plane in 0..=2 * usize::from(b.chroma) {
                    let (sx, sy) = self.subsampling(plane);
                    let x0 = (b.col() + dx) >> sx;
                    let y0 = (b.row() + dy) >> sy;
                    let w = (b.w4().min(16) >> sx).max(1);
                    let h = (b.h4().min(16) >> sy).max(1);
                    if plane == 0 && b.inter && !b.lossless {
                        self.tx_tree(b, x0, y0, w, h)?;
                    } else {
                        let size = if plane == 0 { y_size } else { uv_size };
                        for y in (y0..y0 + h).step_by(tx_height(size) / 4) {
                            for x in (x0..x0 + w).step_by(tx_width(size) / 4) {
                                self.transform(b, plane, x, y, size)?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn read_tx_size(&mut self, b: &Leaf) -> Result<u8> {
        let w = usize::from(b.width.min(64));
        let h = usize::from(b.height.min(64));
        let mut size = if b.lossless { 0 } else { size_id(w, h)? };
        if self.h.tx_mode == 2 && size != 0 && !(b.inter && b.skip) {
            if b.inter {
                for y in (b.row()..b.row() + b.h4()).step_by(h / 4) {
                    for x in (b.col()..b.col() + b.w4()).step_by(w / 4) {
                        self.variable_tx(b, x, y, size, 0)?;
                    }
                }
                return Ok(size);
            }
            let [left, above] = self.neighbors(b.col(), b.row());
            let left_h = left.map_or(0, |n| {
                if n.inter {
                    n.height as usize
                } else {
                    self.cell(b.col() - 1, b.row())
                        .map_or(0, |c| tx_height(c.tx))
                }
            });
            let above_w = above.map_or(0, |n| {
                if n.inter {
                    n.width as usize
                } else {
                    self.cell(b.col(), b.row() - 1)
                        .map_or(0, |c| tx_width(c.tx))
                }
            });
            let table = match w.max(h) {
                8 => Model::Tx8x8,
                16 => Model::Tx16x16,
                32 => Model::Tx32x32,
                _ => Model::Tx64x64,
            };
            let context = usize::from(left_h >= h) + usize::from(above_w >= w);
            let depth = self.r.symbol(Residual::F.tx_depth, table, context)?;
            for _ in 0..depth {
                size = SPLIT[size as usize];
            }
        }
        self.fill(b.col(), b.row(), b.w4(), b.h4(), |cell| cell.tx = size);
        Ok(size)
    }

    fn variable_tx(&mut self, b: &Leaf, x: usize, y: usize, size: u8, depth: u8) -> Result<()> {
        if x >= self.h.mi_cols || y >= self.h.mi_rows {
            return Ok(());
        }
        let (w, h) = (tx_width(size), tx_height(size));
        let split = if depth == 2 || size == 0 {
            false
        } else {
            let neighbor = |cx: usize, cy: usize, vertical| {
                if let Some(n) = self.at(cx, cy)
                    && n.skip
                    && n.inter
                {
                    return if vertical {
                        n.height as usize
                    } else {
                        n.width as usize
                    };
                }
                self.cell(cx, cy).map_or(64, |cell| {
                    if vertical {
                        tx_height(cell.tx)
                    } else {
                        tx_width(cell.tx)
                    }
                })
            };
            let above = neighbor(x, y.wrapping_sub(1), false) < w;
            let left = neighbor(x.wrapping_sub(1), y, true) < h;
            let largest = usize::from(b.width.max(b.height).min(64));
            let context = 6 * (6 - largest.ilog2() as usize)
                + 3 * usize::from(largest != w.max(h))
                + usize::from(above)
                + usize::from(left);
            self.r
                .flag(Residual::F.txfm_split, Model::TxfmSplit, context)?
        };
        if split {
            let sub = SPLIT[size as usize];
            for cy in (y..y + h / 4).step_by(tx_height(sub) / 4) {
                for cx in (x..x + w / 4).step_by(tx_width(sub) / 4) {
                    self.variable_tx(b, cx, cy, sub, depth + 1)?;
                }
            }
        } else {
            self.fill(x, y, w / 4, h / 4, |cell| cell.tx = size);
        }
        Ok(())
    }

    fn tx_tree(&mut self, b: &Leaf, x: usize, y: usize, w: usize, h: usize) -> Result<()> {
        let Some(cell) = self.cell(x, y) else {
            return Ok(());
        };
        if 4 * w <= tx_width(cell.tx) && 4 * h <= tx_height(cell.tx) {
            return self.transform(b, 0, x, y, size_id(4 * w, 4 * h)?);
        }
        let step_x = if w >= h { w / 2 } else { w };
        let step_y = if h >= w { h / 2 } else { h };
        for cy in (y..y + h).step_by(step_y) {
            for cx in (x..x + w).step_by(step_x) {
                self.tx_tree(b, cx, cy, step_x, step_y)?;
            }
        }
        Ok(())
    }

    fn transform(&mut self, b: &Leaf, p: usize, x: usize, y: usize, size: u8) -> Result<()> {
        let (sx, sy) = self.subsampling(p);
        if x >= self.h.mi_cols >> sx || y >= self.h.mi_rows >> sy {
            return Ok(());
        }
        self.charge::<Transform>(1)?;
        let (w, h) = (tx_width(size) / 4, tx_height(size) / 4);
        let local_x = x % (self.sb >> sx);
        let local_y = y % (self.sb >> sy);
        let channel = usize::from(p > 0);
        let edges = Edges {
            left: b.available[channel][0] || x > b.col() >> sx,
            above: b.available[channel][1] || y > b.row() >> sy,
            top_right: self.decoded[p][local_y] & (1 << (local_x + w + 1)) != 0,
            bottom_left: self.decoded[p][local_y + h + 1] & (1 << local_x) != 0,
            enabled: self.seq.tools.enable_intra_edge_filter,
            filter_type: self.intra_filter_type(b, channel),
            max_luma: self.max_luma,
        };
        let mut tx = Transform {
            plane: p as u8,
            x: (4 * x) as u16,
            y: (4 * y) as u16,
            size,
            width: WIDTH[size as usize],
            height: HEIGHT[size as usize],
            eob: 0,
            kind: None,
            levels: 0..0,
            edges,
        };
        if p == 0 && !b.inter {
            self.max_luma = [((x + w) * 4) as u32, ((y + h) * 4) as u32];
        }
        let context = if b.skip {
            Default::default()
        } else {
            let index = self.out.transforms.len() - b.transforms.start;
            self.scope(Residual::F.transform, index, |reader| {
                reader.coeffs(b, &mut tx)
            })?
        };
        self.above[p][x..x + w].fill(context);
        self.left[p][y..y + h].fill(context);
        for row in &mut self.decoded[p][local_y + 1..local_y + h + 1] {
            *row |= ((1u64 << w) - 1) << (local_x + 1);
        }
        self.out.transforms.push(tx);
        Ok(())
    }

    fn intra_filter_type(&self, b: &Leaf, p: usize) -> u8 {
        if !self.seq.tools.enable_intra_edge_filter || (b.inter && b.interintra.is_none()) {
            return 0;
        }
        let (sx, sy) = self.subsampling(p);
        let (x, y) = (b.col(), b.row());
        let smooth = |cx, cy| {
            self.at(cx, cy)
                .is_some_and(|n| !n.inter && matches!(n.modes[p], 9..=11))
        };
        let [left, above] = b.available[p];
        let top = above && smooth(x | sx, (y & !sy) - 1);
        let side = left && smooth((x & !sx) - 1, y | sy);
        u8::from(top || side)
    }
}
