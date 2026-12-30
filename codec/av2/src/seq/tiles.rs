//! Sequence tile parameters (§§5.4.2 and 5.18.7.3). All sizes here are in
//! superblocks except the two luma-sample constants.

use super::{Av2Level, Av2SequenceHeaderPrefix};
use crate::errors::{Av2CodecError, Av2CodecResult};
use wire_codec::{BitCursor, FieldSpec, ScopeSpec, WireSchema};

const MAX_TILE_WIDTH: u32 = 4096;
const MAX_TILE_AREA: u32 = 4096 * 2304;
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

// §9.2 Tile_Width_Scaling_Factor and Tile_Area_Scaling_Factor are
// specified in quarters. Return the integer multiplier after scaling.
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
    if matches!(level, Av2Level::Reserved(_)) {
        return Err(Av2CodecError::invalid("seq_level_idx", level.as_u8()));
    }
    let shift = u32::from(seq.seq_tier) + u32::from(level.as_u8() >= Av2Level::Level80.as_u8());
    let shift = if level.as_u8() < Av2Level::Level70.as_u8() {
        0
    } else {
        shift
    };
    let area_shift = shift + u32::from(level.as_u8() >= Av2Level::Level70.as_u8());
    Ok((
        (MAX_TILE_WIDTH << shift) / sb,
        (MAX_TILE_AREA << area_shift) / (sb * sb),
    ))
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

impl Av2SequenceTileConfig {
    pub(super) fn parse<B: BitCursor>(
        b: &mut B,
        seq: &Av2SequenceHeaderPrefix,
        sb: u32,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let allow_tile_info_change = b.bit(f.allow_tile_info_change)?;
        let cols = seq.max_frame_width().div_ceil(sb);
        let rows = seq.max_frame_height().div_ceil(sb);
        let (max_width, max_area) = limits(seq, sb, cols, rows)?;
        let min_cols = tile_log2(max_width, cols);
        let min_tiles = min_cols.max(tile_log2(max_area, rows * cols));
        let uniform = b.bit(f.uniform_tile_spacing_flag)?;
        let layout = b.scope(f.layout, |b| {
            if uniform {
                let u = Av2UniformTiles::F;
                let max_cols = tile_log2(1, cols.min(MAX_TILE_COLS));
                let max_rows = tile_log2(1, rows.min(MAX_TILE_ROWS));
                let (increment_tile_cols_log2, col_log2) =
                    increments(b, u.column, u.increment_tile_cols_log2, min_cols, max_cols)?;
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
                let area = if min_tiles > 0 {
                    (rows * cols) >> (min_tiles + 1)
                } else {
                    rows * cols
                };
                let height_in_sbs_minus_1 = sizes(
                    b,
                    e.row,
                    e.height_in_sbs_minus_1,
                    rows,
                    (area / widest).max(1),
                    MAX_TILE_ROWS,
                )?;
                Ok(Av2TileLayout::Explicit(Av2ExplicitTiles {
                    width_in_sbs_minus_1,
                    height_in_sbs_minus_1,
                }))
            }
        })?;
        Ok(Self {
            allow_tile_info_change,
            layout,
        })
    }
}

/// A frame's provably fixed tile grid. Derived only when the sequence layout
/// must be reused or the entire picture fits inside one superblock.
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
    /// §§5.18.7.2–5.18.7.5. When tile layout can be overridden in the as-yet
    /// unparsed part of the frame header, do not invent a tile count.
    pub(crate) fn fixed_tile_grid(
        &self,
        width: u32,
        height: u32,
        intra: bool,
    ) -> Option<Av2TileGrid> {
        let sb = self.sequence_partition_config.superblock_size();
        if self.sequence_partition_config.use_256x256_superblock && intra {
            // Intra pictures use smaller superblocks than the sequence here.
            return None;
        }
        let cols = width.div_ceil(sb);
        let rows = height.div_ceil(sb);
        if cols == 1 && rows == 1 {
            return Some(Av2TileGrid {
                columns: 1,
                rows: 1,
            });
        }
        self.inherited_tile_grid(width, height, intra)
    }

    pub(crate) fn inherited_tile_grid(
        &self,
        width: u32,
        height: u32,
        intra: bool,
    ) -> Option<Av2TileGrid> {
        if self.sequence_partition_config.use_256x256_superblock && intra {
            return None;
        }
        let sb = self.sequence_partition_config.superblock_size();
        let cols = width.div_ceil(sb);
        let rows = height.div_ceil(sb);
        let config = self.sequence_tile_config.as_ref()?;
        if config.allow_tile_info_change {
            return None;
        }
        let seq_cols = self.prefix.max_frame_width().div_ceil(sb);
        let seq_rows = self.prefix.max_frame_height().div_ceil(sb);
        match &config.layout {
            Av2TileLayout::Explicit(e) => {
                (seq_cols == cols && seq_rows == rows).then_some(Av2TileGrid {
                    columns: e.width_in_sbs_minus_1.len() as u16,
                    rows: e.height_in_sbs_minus_1.len() as u16,
                })
            }
            Av2TileLayout::Uniform(u) => {
                let (max_width, max_area) = limits(&self.prefix, sb, seq_cols, seq_rows).ok()?;
                let min_cols = tile_log2(max_width, seq_cols);
                let min_tiles = min_cols.max(tile_log2(max_area, seq_cols * seq_rows));
                let increments = |bits: &[bool]| bits.iter().filter(|&&set| set).count() as u32;
                let col_bits = min_cols + increments(&u.increment_tile_cols_log2);
                let row_bits =
                    min_tiles.saturating_sub(col_bits) + increments(&u.increment_tile_rows_log2);
                let eligible = |blocks: u32, bits: u32| {
                    let count = 1 << bits;
                    (blocks > (count - 1) * blocks.div_ceil(count)).then_some(count as u16)
                };
                Some(Av2TileGrid {
                    columns: eligible(cols, col_bits)?,
                    rows: eligible(rows, row_bits)?,
                })
            }
        }
    }
}
