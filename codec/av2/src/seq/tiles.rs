//! Sequence tile parameters (§§5.4.2 and 5.18.7.3). All sizes here are in
//! superblocks except the two luma-sample constants.

use super::{Av2Level, Av2SequenceHeaderPrefix};
use crate::errors::{Av2CodecError, Av2CodecResult};
use wire_codec::{BitCursor, FieldSpec, ScopeSpec, WireSchema};

const MAX_TILE_COLS: u32 = 64;
const MAX_TILE_ROWS: u32 = 64;

/// Layout at the sequence's maximum dimensions.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sequence_tile_config", spec = media_standards::AV2, syntax = "5.4.2", semantics = "6.4.2")]
#[wire_transient(
    uniform_tile_spacing_flag,
    domain = Flag,
    syntax = "5.18.7.3",
    doc = "Select uniform spacing instead of explicit tile sizes."
)]
pub struct Av2SequenceTileConfig {
    /// Allow per-frame overrides.
    #[wire(domain = Flag)]
    pub allow_tile_info_change: bool,
    /// Uniform increment flags or explicit tile dimensions.
    #[wire(domain = Structure)]
    pub layout: Av2TileLayout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Av2TileLayout {
    Uniform(Av2UniformTiles),
    Explicit(Av2ExplicitTiles),
}

/// Unary increments above the level-dependent minimum tile counts.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "uniform_tile_spacing", spec = media_standards::AV2, syntax = "5.18.7.3", semantics = "6.17.7.3")]
#[wire_scope(column, doc = "A possible increment of the column count exponent.")]
#[wire_scope(row, doc = "A possible increment of the row count exponent.")]
pub struct Av2UniformTiles {
    /// Each set bit increments the column exponent, a clear bit terminates it.
    #[wire(domain = Flag)]
    pub increment_tile_cols_log2: Vec<bool>,
    /// Each set bit increments the row exponent, a clear bit terminates it.
    #[wire(domain = Flag)]
    pub increment_tile_rows_log2: Vec<bool>,
}

/// Explicit widths and heights. The final size of one superblock may require zero bits.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "explicit_tile_spacing", spec = media_standards::AV2, syntax = "5.18.7.3", semantics = "6.17.7.3")]
#[wire_scope(column, doc = "One tile column width.")]
#[wire_scope(row, doc = "One tile row height.")]
pub struct Av2ExplicitTiles {
    /// Column widths minus one, in superblocks.
    #[wire(domain = Numeric)]
    pub width_in_sbs_minus_1: Vec<u16>,
    /// Row heights minus one, in superblocks.
    #[wire(domain = Numeric)]
    pub height_in_sbs_minus_1: Vec<u16>,
}

fn tile_log2(block: u32, target: u32) -> u32 {
    u32::BITS - (target.div_ceil(block) - 1).leading_zeros()
}

// Syntax uses superblocks. Reuse the Annex A.4 luma-sample limits
// applied to both the full sequence and any declared operating points.
fn limits(
    seq: &Av2SequenceHeaderPrefix,
    sb: u32,
    cols: u32,
    rows: u32,
) -> Av2CodecResult<(u32, u32)> {
    let level = seq.seq_level_idx;
    if level == Av2Level::MaximumParameters {
        return Ok((cols, rows * cols));
    }
    let tier = level
        .limits()
        .and_then(|limits| limits.tier(seq.seq_tier))
        .ok_or_else(|| Av2CodecError::invalid("seq_level_idx", level.as_u8()))?;
    Ok((tier.max_tile_width / sb, tier.max_tile_area / (sb * sb)))
}

fn increments<B: BitCursor>(
    b: &mut B,
    scope: ScopeSpec,
    field: FieldSpec,
    min: u32,
    max: u32,
) -> Av2CodecResult<(Vec<bool>, u32)> {
    let mut flags = Vec::new();
    let mut exponent = min;
    while exponent < max {
        let bit = b.scope_indexed(scope, exponent - min, |b| b.bit(field))?;
        flags.push(bit);
        if !bit {
            break;
        }
        exponent += 1;
    }
    Ok((flags, exponent))
}

fn sizes<B: BitCursor>(
    b: &mut B,
    scope: ScopeSpec,
    field: FieldSpec,
    mut left: u32,
    limit: u32,
    count_limit: u32,
) -> Av2CodecResult<Vec<u16>> {
    let mut result = Vec::new();
    while left != 0 {
        let index = result.len() as u32;
        if index == count_limit {
            return Err(b.field_error(
                field,
                Av2CodecError::invalid(field.descriptor().name, index + 1),
            ));
        }
        let n = left.min(limit);
        let size_minus_1 = if n == 1 {
            0
        } else {
            b.scope_indexed(scope, index, |b| b.ns(field, n))?
        };
        result.push(size_minus_1 as u16);
        left -= size_minus_1 + 1;
    }
    Ok(result)
}

/// Limits use the actual frame SB. Uniform spacing uses the sequence SB,
/// which can be larger for intra pictures (§§5.18.7.2–5).
#[derive(Clone, Copy)]
struct TileParams {
    width: u32,
    height: u32,
    uniform_sb: u32,
    cols: u32,
    rows: u32,
    max_width: u32,
    min_cols: u32,
    min_tiles: u32,
}

impl TileParams {
    fn new(
        seq: &Av2SequenceHeaderPrefix,
        (width, height): (u32, u32),
        sb: u32,
        uniform_sb: u32,
    ) -> Av2CodecResult<Self> {
        let cols = width.div_ceil(sb);
        let rows = height.div_ceil(sb);
        let (max_width, max_area) = limits(seq, sb, cols, rows)?;
        let min_cols = tile_log2(max_width, cols);
        let min_tiles = min_cols.max(tile_log2(max_area, rows * cols));
        Ok(Self {
            width,
            height,
            uniform_sb,
            cols,
            rows,
            max_width,
            min_cols,
            min_tiles,
        })
    }

    fn parse<B: BitCursor>(
        self,
        b: &mut B,
        field: FieldSpec,
        uniform: bool,
    ) -> Av2CodecResult<Av2TileLayout> {
        let Self {
            cols,
            rows,
            max_width,
            min_cols,
            min_tiles,
            ..
        } = self;
        b.scope(field, |b| {
            if uniform {
                let u = Av2UniformTiles::F;
                let max_cols = tile_log2(1, cols.min(MAX_TILE_COLS));
                let max_rows = tile_log2(1, rows.min(MAX_TILE_ROWS));
                let (increment_tile_cols_log2, col_log2) =
                    increments(b, u.column, u.increment_tile_cols_log2, min_cols, max_cols)?;
                let col_log2 = tile_log2(
                    1,
                    (1u32 << col_log2).min(self.width.div_ceil(self.uniform_sb)),
                );
                let min_rows = min_tiles.saturating_sub(col_log2);
                if min_cols > max_cols || min_rows > max_rows {
                    return Err(Av2CodecError::invalid("uniform_tile_spacing_flag", uniform));
                }
                let (increment_tile_rows_log2, _) =
                    increments(b, u.row, u.increment_tile_rows_log2, min_rows, max_rows)?;
                Ok(Av2TileLayout::Uniform(Av2UniformTiles {
                    increment_tile_cols_log2,
                    increment_tile_rows_log2,
                }))
            } else {
                let e = Av2ExplicitTiles::F;
                let width_in_sbs_minus_1 = sizes(
                    b,
                    e.column,
                    e.width_in_sbs_minus_1,
                    cols,
                    max_width,
                    MAX_TILE_COLS,
                )?;
                let widest = width_in_sbs_minus_1.iter().copied().max().unwrap_or(0) as u32 + 1;
                let height_in_sbs_minus_1 = sizes(
                    b,
                    e.row,
                    e.height_in_sbs_minus_1,
                    rows,
                    self.max_height(widest),
                    MAX_TILE_ROWS,
                )?;
                Ok(Av2TileLayout::Explicit(Av2ExplicitTiles {
                    width_in_sbs_minus_1,
                    height_in_sbs_minus_1,
                }))
            }
        })
    }

    fn max_height(self, widest: u32) -> u32 {
        let area = if self.min_tiles > 0 {
            (self.rows * self.cols) >> (self.min_tiles + 1)
        } else {
            self.rows * self.cols
        };
        (area / widest).max(1)
    }

    fn uniform_grid(self, col_log2: u32, row_log2: u32) -> Av2TileGrid {
        // uniform_spacing never emits an empty tile. The final partial
        // superblock belongs to the last (possibly only) column/row.
        Av2TileGrid {
            columns: (1u32 << col_log2).min(self.width.div_ceil(self.uniform_sb)) as u16,
            rows: (1u32 << row_log2).min(self.height.div_ceil(self.uniform_sb)) as u16,
        }
    }

    fn grid(self, layout: &Av2TileLayout) -> Av2TileGrid {
        match layout {
            Av2TileLayout::Explicit(e) => Av2TileGrid {
                columns: e.width_in_sbs_minus_1.len() as u16,
                rows: e.height_in_sbs_minus_1.len() as u16,
            },
            Av2TileLayout::Uniform(u) => {
                let increments = |bits: &[bool]| bits.iter().filter(|&&v| v).count() as u32;
                let col_log2 = self.min_cols + increments(&u.increment_tile_cols_log2);
                let columns = (1u32 << col_log2).min(self.width.div_ceil(self.uniform_sb));
                let row_log2 = self.min_tiles.saturating_sub(tile_log2(1, columns))
                    + increments(&u.increment_tile_rows_log2);
                self.uniform_grid(col_log2, row_log2)
            }
        }
    }
}

impl Av2SequenceTileConfig {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeaderPrefix,
        sb: u32,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let allow_tile_info_change = b.bit(f.allow_tile_info_change)?;
        let params = TileParams::new(seq, (seq.max_frame_width(), seq.max_frame_height()), sb, sb)?;
        let uniform = b.bit(f.uniform_tile_spacing_flag)?;
        let layout = params.parse(b, f.layout, uniform)?;
        Ok(Self {
            allow_tile_info_change,
            layout,
        })
    }
}

/// Actual counts after applying uniform spacing or the explicit tile sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2TileGrid {
    columns: u16,
    rows: u16,
}

impl Av2TileGrid {
    pub const fn columns(self) -> u16 {
        self.columns
    }
    pub const fn rows(self) -> u16 {
        self.rows
    }
    pub const fn tile_count(self) -> u16 {
        self.columns * self.rows
    }
    pub(crate) fn index_bits(self) -> u32 {
        tile_log2(1, u32::from(self.columns)) + tile_log2(1, u32::from(self.rows))
    }
}

impl super::Av2SequenceHeader {
    pub(crate) fn frame_superblock_size(&self, intra: bool) -> u32 {
        let sb = self.sequence_partition_config.superblock_size();
        if intra { sb.min(128) } else { sb }
    }

    fn sequence_tiles(&self) -> Av2CodecResult<TileParams> {
        let sb = self.sequence_partition_config.superblock_size();
        let size = (
            self.prefix.max_frame_width(),
            self.prefix.max_frame_height(),
        );
        TileParams::new(&self.prefix, size, sb, sb)
    }

    fn reusable_tiles(&self, frame: TileParams) -> Av2CodecResult<Option<Av2TileGrid>> {
        let Some(config) = &self.sequence_tile_config else {
            return Ok(None);
        };
        let params = self.sequence_tiles()?;
        let grid = params.grid(&config.layout);
        Ok(match config.layout {
            Av2TileLayout::Explicit(_) => {
                (frame.cols == params.cols && frame.rows == params.rows).then_some(grid)
            }
            Av2TileLayout::Uniform(_) => {
                let eligible = |blocks: u32, bits: u32| {
                    let count = 1 << bits;
                    blocks > (count - 1) * blocks.div_ceil(count)
                };
                let col_bits = tile_log2(1, u32::from(grid.columns));
                let row_bits = tile_log2(1, u32::from(grid.rows));
                (eligible(frame.cols, col_bits) && eligible(frame.rows, row_bits))
                    .then(|| frame.uniform_grid(col_bits, row_bits))
            }
        })
    }
}

/// Tile syntax and the grid actually selected for a picture.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_tile_info", spec = media_standards::AV2, syntax = "5.18.7.2", semantics = "6.17.7.2")]
#[wire_transient(
    reuse_tile_info,
    domain = Flag,
    doc = "Reuse an eligible sequence grid instead of signalling a frame layout."
)]
#[wire_transient(
    uniform_tile_spacing_flag,
    domain = Flag,
    syntax = "5.18.7.3",
    doc = "Use uniform spacing in the frame layout."
)]
pub struct Av2TileInfo {
    /// Frame-local parameters, absent for reuse and inferred bridge layouts.
    #[wire(domain = Structure)]
    pub layout: Option<Av2TileLayout>,
    /// Tile whose probability model updates the frame context.
    #[wire(domain = Numeric)]
    pub context_update_tile_id: Option<u16>,
    /// Encoded size field width minus one, in bytes.
    #[wire(domain = Numeric)]
    pub tile_size_bytes_minus_1: Option<u8>,
    #[wire(skip)]
    grid: Av2TileGrid,
    // OR of all internal tile starts, in luma samples, for GDF/CCSO and LR.
    #[wire(skip)]
    internal_edges: u32,
}

impl Av2TileInfo {
    /// Recompute §5.18.7.3 unary codes from the frame's own minima.
    /// A reused uniform grid may have a different increment count at the
    /// sequence maximum or on the larger sequence superblocks.
    pub(crate) fn uniform_increments(
        &self,
        seq: &super::Av2SequenceHeader,
        size: (u32, u32),
        intra: bool,
    ) -> Av2CodecResult<Option<impl Iterator<Item = bool>>> {
        let params = TileParams::new(
            &seq.prefix,
            size,
            seq.frame_superblock_size(intra),
            seq.sequence_partition_config.superblock_size(),
        )?;
        let cols = tile_log2(1, u32::from(self.grid.columns));
        let rows = tile_log2(1, u32::from(self.grid.rows));
        if params.uniform_grid(cols, rows) != self.grid {
            return Ok(None);
        }
        let increments = |min: u32, target: u32, max: u32| {
            (min..=max)
                .contains(&target)
                .then(|| (min..max.min(target + 1)).map(move |n| n < target))
        };
        let columns = increments(
            params.min_cols,
            cols,
            tile_log2(1, params.cols.min(MAX_TILE_COLS)),
        );
        let rows = increments(
            params.min_tiles.saturating_sub(cols),
            rows,
            tile_log2(1, params.rows.min(MAX_TILE_ROWS)),
        );
        Ok(columns.zip(rows).map(|(cols, rows)| cols.chain(rows)))
    }

    /// §5.18.7.3 explicit widths and heights in frame superblocks. Visit
    /// each ns(n) code without allocating a second tile map. A valid uniform
    /// layout need not satisfy the stricter limits on explicit tile sizes.
    pub(crate) fn explicit_sizes(
        &self,
        seq: &super::Av2SequenceHeader,
        size: (u32, u32),
        kind: crate::obu::Av2ObuType,
        intra: bool,
        mut emit: impl FnMut(u32, u32) -> Av2CodecResult<()>,
    ) -> Av2CodecResult<bool> {
        fn axis(
            starts: impl Iterator<Item = u32>,
            sb: u32,
            blocks: u32,
            limit: u32,
            emit: &mut impl FnMut(u32, u32) -> Av2CodecResult<()>,
        ) -> Av2CodecResult<Option<u32>> {
            let mut widest = 1;
            let mut start = 0;
            for end in starts.chain(std::iter::once(blocks * sb)) {
                let n = (blocks - start).min(limit);
                let next = end / sb;
                if !end.is_multiple_of(sb) || next <= start || next - start > n {
                    return Ok(None);
                }
                let length = next - start;
                emit(n, length - 1)?;
                widest = widest.max(length);
                start = next;
            }
            Ok(Some(widest))
        }
        let sb = seq.frame_superblock_size(intra);
        let params = TileParams::new(
            &seq.prefix,
            size,
            sb,
            seq.sequence_partition_config.superblock_size(),
        )?;
        let (cols, rows) = self.tile_starts(seq, size, kind, intra);
        let Some(widest) = axis(cols, sb, params.cols, params.max_width, &mut emit)? else {
            return Ok(false);
        };
        Ok(axis(rows, sb, params.rows, params.max_height(widest), &mut emit)?.is_some())
    }

    pub const fn grid(&self) -> Av2TileGrid {
        self.grid
    }

    pub(crate) fn aligned_to(&self, size: u32) -> bool {
        self.internal_edges.is_multiple_of(size)
    }

    /// Internal column and row starts in luma samples. Each axis starts at
    /// zero, so the number of starts here is one less than the tile count.
    /// The LCR alignment check needs all positions, including nonuniform ones.
    pub(crate) fn tile_starts<'a>(
        &'a self,
        seq: &'a super::Av2SequenceHeader,
        size: (u32, u32),
        kind: crate::obu::Av2ObuType,
        intra: bool,
    ) -> (
        impl Iterator<Item = u32> + 'a,
        impl Iterator<Item = u32> + 'a,
    ) {
        let effective = self.layout.as_ref().or_else(|| {
            seq.sequence_tile_config
                .as_ref()
                .filter(|_| kind != crate::obu::Av2ObuType::BridgeFrame)
                .map(|cfg| &cfg.layout)
        });
        let explicit = match effective {
            Some(Av2TileLayout::Explicit(e)) => Some(e),
            _ => None,
        };
        let sb = seq.frame_superblock_size(intra);
        let uniform_sb = seq.sequence_partition_config.superblock_size();
        let starts = |pixels: u32, count: u16, sizes: Option<&'a [u16]>| {
            // §§5.18.7.4–5. Uniform spacing uses the sequence superblock size,
            // including for inherited layouts and intra-only pictures.
            let full = pixels.next_multiple_of(8) / uniform_sb;
            let bits = tile_log2(1, u32::from(count));
            let base = full >> bits;
            let extra = full - (base << bits);
            (0..u32::from(count - 1)).scan(0u32, move |offset, i| {
                *offset += match sizes {
                    Some(values) => (u32::from(values[i as usize]) + 1) * sb,
                    None => (base + u32::from(base == 0 || i < extra)) * uniform_sb,
                };
                Some(*offset)
            })
        };
        (
            starts(
                size.0,
                self.grid.columns,
                explicit.map(|e| e.width_in_sbs_minus_1.as_slice()),
            ),
            starts(
                size.1,
                self.grid.rows,
                explicit.map(|e| e.height_in_sbs_minus_1.as_slice()),
            ),
        )
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        match &self.layout {
            None => 0,
            Some(Av2TileLayout::Uniform(u)) => {
                u.increment_tile_cols_log2.capacity() + u.increment_tile_rows_log2.capacity()
            }
            Some(Av2TileLayout::Explicit(e)) => {
                (e.width_in_sbs_minus_1.capacity() + e.height_in_sbs_minus_1.capacity())
                    * size_of::<u16>()
            }
        }
    }

    pub(crate) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &super::Av2SequenceHeader,
        size: (u32, u32),
        kind: crate::obu::Av2ObuType,
        intra: bool,
    ) -> Av2CodecResult<(Self, bool)> {
        let f = Self::F;
        let sb = seq.frame_superblock_size(intra);
        let params = TileParams::new(
            &seq.prefix,
            size,
            sb,
            seq.sequence_partition_config.superblock_size(),
        )?;
        let bridge = kind == crate::obu::Av2ObuType::BridgeFrame;
        let reusable = if bridge {
            None
        } else {
            seq.reusable_tiles(params)?
        };
        let (layout, grid) = if bridge {
            (
                None,
                params.uniform_grid(
                    params.min_cols,
                    params.min_tiles.saturating_sub(params.min_cols),
                ),
            )
        } else if let Some(grid) = reusable
            && (!seq
                .sequence_tile_config
                .as_ref()
                .is_some_and(|cfg| cfg.allow_tile_info_change)
                || b.bit(f.reuse_tile_info)?)
        {
            (None, grid)
        } else {
            let uniform = b.bit(f.uniform_tile_spacing_flag)?;
            let layout = params.parse(b, f.layout, uniform)?;
            let grid = params.grid(&layout);
            (Some(layout), grid)
        };
        let mut context_update_tile_id = None;
        let mut tile_size_bytes_minus_1 = None;
        if grid.tile_count() > 1 && !bridge && !kind.is_tip_frame() {
            let modes = &seq.sequence_transform_quant_entropy_config;
            if !modes.enable_avg_cdf || !modes.avg_cdf_type {
                context_update_tile_id =
                    Some(
                        b.try_map_bits(f.context_update_tile_id, grid.index_bits(), |id| {
                            if id >= u64::from(grid.tile_count()) {
                                return Err(Av2CodecError::invalid("context_update_tile_id", id));
                            }
                            Ok(id as u16)
                        })?,
                    );
            }
            tile_size_bytes_minus_1 = Some(b.u8_bits(f.tile_size_bytes_minus_1, 2)?);
        }
        let mut tiles = Self {
            layout,
            context_update_tile_id,
            tile_size_bytes_minus_1,
            grid,
            internal_edges: 0,
        };
        let (columns, rows) = tiles.tile_starts(seq, size, kind, intra);
        tiles.internal_edges = columns.chain(rows).fold(0, |mask, start| mask | start);
        Ok((tiles, reusable.is_some()))
    }
}
