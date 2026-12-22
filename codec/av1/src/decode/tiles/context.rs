//! Saved probability, segmentation and motion data for AV1 reference slots.
//! No mutable decoder state is shared across frames. A tile's contributions
//! are published only after the arithmetic stop bit and padding validate.
use std::sync::Arc;

use wire_codec::ArithmeticTrace;

use crate::{
    decode::Frame,
    headers::{self, FrameHeader, relative_dist},
    seq::Av1SequenceHeader,
};

use super::{Leaf, Mv, Result, Tile, TileError, cdf::Cdfs, scale_factor, state::Reader};

/// One sample per 8x8 cell. Only odd/odd MI positions are queried (§7.9).
/// Retaining the denominator lets us project to any logical reference lazily.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Temporal {
    mv: Mv,
    distance: u8,
}

#[derive(Clone, Debug)]
pub(crate) struct History(Arc<Reference>);

#[derive(Debug)]
struct Reference {
    mi_cols: usize,
    mi_rows: usize,
    width: usize,
    height: usize,
    intra: bool,
    alt_hint: u8,
    segments: Vec<u8>,
    motion: Vec<Temporal>,
    tables: Cdfs,
}

pub(crate) struct FrameContext {
    pub(super) seq: Av1SequenceHeader,
    pub(super) h: FrameHeader,
    pub(super) scaled: [bool; 7],
    prev: Option<History>,
    projected: Vec<Temporal>,
    saved: Option<Cdfs>,
    next: Reference,
    next_tile: usize,
    budget: usize,
}

// Independently bound the expanded block syntax. Common large blocks use
// little storage, while one transform per plane per MI can dominate memory.
const MAX_SYNTAX_BYTES: usize = 512 * 1024 * 1024;

impl FrameContext {
    pub(crate) fn new(
        seq: &Av1SequenceHeader,
        h: &FrameHeader,
        slots: [Option<&History>; 8],
    ) -> Result<Self> {
        Frame::check_dimensions(h.width, h.height)?;
        if h.mi_cols != h.width.div_ceil(8) * 2 || h.mi_rows != h.height.div_ceil(8) * 2 {
            return Err(TileError::Limit);
        }
        let refs = h
            .ref_frame_idx
            .map(|i| slots.get(i as usize).copied().flatten());
        let primary = match h.primary_ref_frame {
            7 => None,
            i => Some(
                refs.get(i as usize)
                    .copied()
                    .flatten()
                    .ok_or(TileError::Invalid("missing AV1 primary reference"))?,
            ),
        };
        let same = |prior: &History| prior.0.mi_cols == h.mi_cols && prior.0.mi_rows == h.mi_rows;
        let tables = primary.map_or_else(|| Cdfs::new(h.quant.base_q_idx), |p| p.0.tables.clone());
        let cells = h.mi_rows * h.mi_cols;
        let next = Reference {
            mi_cols: h.mi_cols,
            mi_rows: h.mi_rows,
            width: h.upscaled_width,
            height: h.height,
            intra: h.is_intra(),
            alt_hint: h.ref_order_hint[6],
            segments: if h.segmentation.enabled && h.segmentation.update_map {
                vec![0; cells]
            } else {
                Vec::new()
            },
            motion: if !h.is_intra() && seq.tools.enable_ref_frame_mvs {
                vec![Temporal::default(); cells / 4]
            } else {
                Vec::new()
            },
            tables,
        };
        let mut context = Self {
            seq: seq.clone(),
            h: h.clone(),
            scaled: refs.map(|r| {
                r.is_some_and(|p| {
                    scale_factor(h.width, p.0.width) != 1 << 14
                        || scale_factor(h.height, p.0.height) != 1 << 14
                })
            }),
            prev: primary.filter(|p| same(p)).cloned(),
            projected: Vec::new(),
            saved: None,
            next,
            next_tile: 0,
            budget: MAX_SYNTAX_BYTES,
        };
        if h.use_ref_frame_mvs {
            context.projected.resize(cells / 4, Temporal::default());
            context.estimate(&refs);
        }
        Ok(context)
    }

    pub(crate) fn read_tile(
        &mut self,
        bounds: &headers::Tile,
        group: usize,
        bytes: &[u8],
        trace: &mut ArithmeticTrace,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Tile> {
        let info = &self.h.tile_info;
        if bounds.index != self.next_tile
            || bounds.row >= info.rows()
            || bounds.col >= info.cols()
            || bounds.index != bounds.row * info.cols() + bounds.col
            || (bounds.mi_col_start, bounds.mi_col_end)
                != (
                    info.mi_col_starts[bounds.col],
                    info.mi_col_starts[bounds.col + 1],
                )
            || (bounds.mi_row_start, bounds.mi_row_end)
                != (
                    info.mi_row_starts[bounds.row],
                    info.mi_row_starts[bounds.row + 1],
                )
            || bounds.mi_col_start >= bounds.mi_col_end
            || bounds.mi_col_end > self.h.mi_cols
            || bounds.mi_row_start >= bounds.mi_row_end
            || bounds.mi_row_end > self.h.mi_rows
        {
            return Err(TileError::Invalid("inconsistent tile geometry or ordering"));
        }
        if group > u16::MAX as usize
            || bounds.index > u16::MAX as usize
            || bytes.len() > usize::MAX / 8 - 4
        {
            return Err(TileError::Limit);
        }
        if cancelled() {
            return Err(TileError::Cancelled);
        }
        let reader = Reader::new(
            self,
            bounds.clone(),
            group,
            bytes,
            trace,
            self.next.tables.clone(),
            self.budget,
        );
        let (tile, mut tables, budget) = reader.decode(cancelled)?;
        if !self.h.disable_frame_end_update_cdf && bounds.index == info.context_update_tile_id {
            tables.prepare_reference();
            self.saved = Some(tables);
        }
        self.budget = budget;
        for block in &tile.blocks {
            self.save_block(block);
        }
        self.next_tile += 1;
        Ok(tile)
    }

    pub(crate) fn finish(mut self) -> History {
        debug_assert_eq!(self.next_tile, self.h.tile_info.count());
        if let Some(tables) = self.saved {
            self.next.tables = tables;
        }
        // §7.4: the minimum across a merged block is its effective segment,
        // not a new map. Save the original per-MI IDs for later splits. A
        // missing or differently sized primary reference means all zeros.
        if self.h.segmentation.enabled
            && !self.h.segmentation.update_map
            && let Some(prior) = self.prev
        {
            self.next.segments = prior.0.segments.clone();
        }
        History(Arc::new(self.next))
    }

    pub(super) fn distance(&self, a: u8, b: u8) -> i32 {
        relative_dist(a, b, self.seq.tools.order_hint_bits)
    }

    pub(super) fn previous_segment(&self, b: &Leaf) -> u8 {
        let Some(prev) = self.prev.as_ref().filter(|p| !p.0.segments.is_empty()) else {
            return 0;
        };
        let mut segment = 7;
        for y in b.row()..(b.row() + b.h4()).min(self.h.mi_rows) {
            let row = y * self.h.mi_cols;
            let end = (b.col() + b.w4()).min(self.h.mi_cols);
            for &id in &prev.0.segments[row + b.col()..row + end] {
                segment = segment.min(id);
            }
        }
        segment
    }

    fn save_block(&mut self, b: &Leaf) {
        let x1 = (b.col() + b.w4()).min(self.h.mi_cols);
        let y1 = (b.row() + b.h4()).min(self.h.mi_rows);
        if !self.next.segments.is_empty() {
            for y in b.row()..y1 {
                let row = y * self.h.mi_cols;
                self.next.segments[row + b.col()..row + x1].fill(b.segment);
            }
        }
        if self.next.motion.is_empty() {
            return;
        }
        // When both component vectors are eligible AV1 saves the second.
        for (&logical, mv) in b.ref_frame.iter().zip(b.mv) {
            if logical <= 0 || mv.iter().any(|v| v.unsigned_abs() > 4095) {
                continue;
            }
            let hint = self.h.ref_order_hint[logical as usize - 1];
            let d = self.distance(hint, self.h.order_hint);
            if d >= 0 {
                continue;
            }
            for y in b.row() / 2..y1 / 2 {
                let row = y * (self.h.mi_cols / 2);
                self.next.motion[row + b.col() / 2..row + x1 / 2].fill(Temporal {
                    mv,
                    distance: (-d) as u8,
                });
            }
        }
    }

    fn estimate(&mut self, refs: &[Option<&History>; 7]) {
        let hints = self.h.ref_order_hint;
        if refs[0].is_some_and(|p| p.0.alt_hint != hints[3]) {
            self.project_from(refs[0], hints[0], -1);
        }
        let mut left = 2;
        for i in [4, 5, 6] {
            if left > 0
                && self.distance(hints[i], self.h.order_hint) > 0
                && self.project_from(refs[i], hints[i], 1)
            {
                left -= 1;
            }
        }
        if left > 0 {
            self.project_from(refs[1], hints[1], -1);
        }
    }

    fn project_from(&mut self, history: Option<&History>, hint: u8, sign: i32) -> bool {
        let Some(History(src)) = history else {
            return false;
        };
        if src.intra || src.mi_cols != self.h.mi_cols || src.mi_rows != self.h.mi_rows {
            return false;
        }
        let d = self.distance(hint, self.h.order_hint) * sign;
        if d.abs() > 31 {
            return true;
        }
        let width = self.h.mi_cols / 2;
        let height = self.h.mi_rows / 2;
        let project = |v: usize, delta: i16, max: usize, extra: i32| {
            let base = (v as i32) & !7;
            let target = v as i32 + sign * (i32::from(delta) / 64);
            (target >= 0
                && target < max as i32
                && target >= base - extra
                && target < base + 8 + extra)
                .then_some(target as usize)
        };
        for (i, &cell) in src.motion.iter().enumerate() {
            if !(1..=31).contains(&cell.distance) {
                continue;
            }
            let [dy, dx] = cell.scale(d);
            if let (Some(x), Some(y)) = (
                project(i % width, dx, width, 8),
                project(i / width, dy, height, 0),
            ) {
                self.projected[y * width + x] = cell;
            }
        }
        true
    }

    pub(super) fn temporal_mv(&self, x: usize, y: usize, reference: i8) -> Option<Mv> {
        let cell = self.projected.get((y / 2) * (self.h.mi_cols / 2) + x / 2)?;
        let hint = *self.h.ref_order_hint.get((reference - 1) as usize)?;
        (cell.distance > 0).then(|| cell.scale(self.distance(self.h.order_hint, hint)))
    }
}

impl Temporal {
    fn scale(self, numerator: i32) -> Mv {
        // §7.9.3 Div_Mult[d] = floor(2^14 / d), 1 <= d <= 31.
        let factor = numerator.clamp(-31, 31) * (16384 / i32::from(self.distance));
        self.mv.map(|v| {
            let product = i32::from(v) * factor;
            let rounded = (product.unsigned_abs() + 8192) >> 14;
            (product.signum() * (rounded as i32).min(16383)) as i16
        })
    }
}
