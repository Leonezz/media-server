//! Tile geometry is derived in superblocks, but edge tiles end at MiCols
//! and MiRows. Group payloads remain in original byte coordinates.

use std::fmt::Display;

use bytes::Bytes;
use wire_codec::{
    ArithmeticTrace, BitCursor, ByteCursor, FieldSpec, ScopeSpec, SyntaxValue, WireSchema,
};

use super::{FrameHeader, Tile, TileInfo, byte_alignment, invalid};
use crate::errors::{Av1CodecError, Av1CodecResult};

const MAX_AXIS: usize = 64;
const MAX_TILES: usize = 512;

#[derive(WireSchema)]
#[wire(name = "tile_info", spec = media_standards::AV1, syntax = "5.9.15")]
#[wire_transient(
    uniform_tile_spacing_flag,
    domain = Flag,
    doc = "Selects uniform tile spacing. A clear bit introduces explicit column widths and row heights in superblocks."
)]
#[wire_scope(
    column,
    doc = "Tile column entry indexed by candidate log2 step in uniform mode or by 0-based tile column index in explicit mode."
)]
#[wire_scope(
    row,
    doc = "Tile row entry indexed by candidate log2 step in uniform mode or by 0-based tile row index in explicit mode."
)]
#[wire_transient(
    increment_tile_cols_log2,
    domain = Flag,
    doc = "Adds one to the tile column log2 value for uniform spacing. A zero bit ends the column count increments."
)]
#[wire_transient(
    increment_tile_rows_log2,
    domain = Flag,
    doc = "Adds one to the tile row log2 value for uniform spacing. A zero bit ends the row count increments."
)]
#[wire_transient(
    width_in_sbs_minus_1,
    domain = Numeric,
    doc = "Non-symmetric unsigned width of one tile column in superblocks, biased by -1, in non-uniform tile mode."
)]
#[wire_transient(
    height_in_sbs_minus_1,
    domain = Numeric,
    doc = "Non-symmetric unsigned height of one tile row in superblocks, biased by -1, in non-uniform tile mode."
)]
#[wire_transient(
    context_update_tile_id,
    domain = Numeric,
    doc = "Raster-order index of the tile whose adapted CDFs update frame context at frame end, omitted for single-tile frames."
)]
#[wire_transient(
    tile_size_bytes_minus_1,
    domain = Numeric,
    doc = "Raw 2-bit value biased by -1 giving the byte width (1..=4) of each tile_size_minus_1 field in tile groups, omitted for single-tile frames."
)]
#[wire_computed(
    tile_cols,
    domain = Numeric,
    doc = "Number of column intervals between the decoded tile boundaries, including the right edge."
)]
#[wire_computed(
    tile_rows,
    domain = Numeric,
    doc = "Number of row intervals between the decoded tile boundaries, including the bottom edge."
)]
struct Layout;

fn tile_log2(block: usize, target: usize) -> u8 {
    (usize::BITS - (target.div_ceil(block) - 1).leading_zeros()) as u8
}

struct Axis {
    length: usize,
    sb_mi: usize,
    scope: ScopeSpec,
    increment: FieldSpec,
    extent: FieldSpec,
}

impl Axis {
    fn blocks(&self) -> usize {
        self.length.div_ceil(self.sb_mi)
    }

    fn uniform<C: BitCursor>(&self, b: &mut C, min: u8) -> Av1CodecResult<(Vec<usize>, u8)> {
        let max = tile_log2(1, self.blocks().min(MAX_AXIS));
        if min > max {
            return Err(invalid(
                "tile_info",
                "minimum tile count exceeds the available superblocks",
            ));
        }
        let mut log2 = min;
        while log2 < max && b.scope_indexed(self.scope, log2.into(), |b| b.bit(self.increment))? {
            log2 += 1;
        }
        let step = self.blocks().div_ceil(1 << log2) * self.sb_mi;
        let mut starts: Vec<_> = (0..self.length).step_by(step).collect();
        starts.push(self.length);
        Ok((starts, log2))
    }

    fn explicit<C: BitCursor>(&self, b: &mut C, max: usize) -> Av1CodecResult<(Vec<usize>, usize)> {
        let mut starts = Vec::new();
        let mut pos = 0;
        let mut widest = 0;
        while pos < self.blocks() {
            if starts.len() == MAX_AXIS {
                return Err(invalid("tile_info", "too many tile rows or columns"));
            }
            let n = max.min(self.blocks() - pos);
            let delta = b.scope_indexed(self.scope, starts.len() as u32, |b| {
                b.ns(self.extent, n as u32)
            })? as usize
                + 1;
            starts.push(pos * self.sb_mi);
            pos += delta;
            widest = widest.max(delta);
        }
        starts.push(self.length);
        Ok((starts, widest))
    }
}

impl TileInfo {
    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        mi_cols: usize,
        mi_rows: usize,
        large_sb: bool,
    ) -> Av1CodecResult<Self> {
        let f = &Layout::F;
        let sb_mi = if large_sb { 32 } else { 16 };
        let x = Axis {
            length: mi_cols,
            sb_mi,
            scope: f.column,
            increment: f.increment_tile_cols_log2,
            extent: f.width_in_sbs_minus_1,
        };
        let y = Axis {
            length: mi_rows,
            sb_mi,
            scope: f.row,
            increment: f.increment_tile_rows_log2,
            extent: f.height_in_sbs_minus_1,
        };
        let max_width = 4096 / (4 * sb_mi);
        let max_area = (4096 * 2304) / (4 * sb_mi).pow(2);
        let area = x.blocks() * y.blocks();
        let min_cols = tile_log2(max_width, x.blocks());
        let min_tiles = min_cols.max(tile_log2(max_area, area));
        let (mi_col_starts, mi_row_starts, cols_log2, rows_log2) =
            if b.bit(f.uniform_tile_spacing_flag)? {
                let (cols, lc) = x.uniform(b, min_cols)?;
                let (rows, lr) = y.uniform(b, min_tiles.saturating_sub(lc))?;
                (cols, rows, lc, lr)
            } else {
                let (cols, widest) = x.explicit(b, max_width)?;
                let limit = if min_tiles == 0 {
                    area
                } else {
                    area >> (min_tiles + 1)
                };
                let (rows, _) = y.explicit(b, (limit / widest).max(1))?;
                let lc = tile_log2(1, cols.len() - 1);
                let lr = tile_log2(1, rows.len() - 1);
                (cols, rows, lc, lr)
            };
        let cols = mi_col_starts.len() - 1;
        let rows = mi_row_starts.len() - 1;
        if cols * rows > MAX_TILES {
            return Err(invalid("tile_info", "too many tiles in the frame"));
        }
        b.computed(f.tile_cols, || (SyntaxValue::UInt(cols as u64), None));
        b.computed(f.tile_rows, || (SyntaxValue::UInt(rows as u64), None));
        let bits = cols_log2 + rows_log2;
        let (context_update_tile_id, tile_size_bytes) = if bits == 0 {
            (0, 0)
        } else {
            let id = b.try_map_bits(f.context_update_tile_id, bits.into(), |id| {
                (id < (cols * rows) as u64)
                    .then_some(id)
                    .ok_or_else(|| invalid("context_update_tile_id", "outside the tile grid"))
            })?;
            (id as usize, b.u8_bits(f.tile_size_bytes_minus_1, 2)? + 1)
        };
        Ok(Self {
            mi_col_starts,
            mi_row_starts,
            cols_log2,
            rows_log2,
            context_update_tile_id,
            tile_size_bytes,
        })
    }
}

#[derive(WireSchema)]
#[wire(name = "tile_group", spec = media_standards::AV1, syntax = "5.11")]
#[wire_scope(
    tile_group_header,
    doc = "Bit-level tile group header carrying optional tile range bounds and trailing byte alignment, omitted for single-tile frames."
)]
#[wire_transient(
    tile_start_and_end_present_flag,
    domain = Flag,
    doc = "Signals explicit first and last tile indices. Required for continuation groups and forbidden inside a frame OBU."
)]
#[wire_transient(
    tg_start,
    domain = Numeric,
    doc = "First tile in raster order for this group, immediately following the preceding group if any."
)]
#[wire_transient(
    tg_end,
    domain = Numeric,
    doc = "Inclusive last raster-order tile index in this tile group when explicit bounds are present."
)]
#[wire_scope(
    tile,
    doc = "Single tile partition indexed by raster tile index from tg_start through tg_end."
)]
#[wire_transient(
    tile_size_minus_1,
    domain = Numeric,
    unit = "bytes",
    doc = "Little-endian byte length of the following tile_data partition, biased by -1, omitted for the final tile in the group."
)]
#[wire_transient(
    tile_data,
    domain = Structure,
    doc = "Entropy-coded tile syntax, expanded by the partition visitor using the frame parameters and probability model."
)]
struct Group;

fn group_error(field: &'static str, reason: &'static str) -> Av1CodecError {
    Av1CodecError::InvalidTileGroup { field, reason }
}

fn read_indices<C: ByteCursor>(
    c: &mut C,
    grid: &TileInfo,
    expected_start: usize,
    in_frame: bool,
) -> Av1CodecResult<(usize, usize)> {
    let f = &Group::F;
    if !(1..=MAX_AXIS).contains(&grid.cols())
        || !(1..=MAX_AXIS).contains(&grid.rows())
        || grid.count() > MAX_TILES
        || expected_start >= grid.count()
    {
        return Err(group_error("tg_start", "no remaining tiles in the grid"));
    }
    if grid.count() == 1 {
        return Ok((0, 0));
    }
    if grid.cols_log2 > 6 || grid.rows_log2 > 6 || !(1..=4).contains(&grid.tile_size_bytes) {
        return Err(group_error("tile_info", "invalid tile field widths"));
    }
    let bits = u32::from(grid.cols_log2 + grid.rows_log2);
    c.msb_prefix::<4, _, _, _, _>(f.tile_group_header, |b| {
        let explicit = b.try_map_bit(f.tile_start_and_end_present_flag, |present| {
            if present && in_frame {
                return Err(group_error(
                    "tile_start_and_end_present_flag",
                    "OBU_FRAME must contain the complete grid",
                ));
            }
            if !present && expected_start != 0 {
                return Err(group_error(
                    "tile_start_and_end_present_flag",
                    "the first tiles were already decoded",
                ));
            }
            Ok(present)
        })?;
        let (start, end) = if explicit {
            let start = b.try_map_bits(f.tg_start, bits, |start| {
                (start == expected_start as u64)
                    .then_some(start)
                    .ok_or_else(|| group_error("tg_start", "tile groups must be consecutive"))
            })?;
            let end = b.try_map_bits(f.tg_end, bits, |end| {
                (start..grid.count() as u64)
                    .contains(&end)
                    .then_some(end)
                    .ok_or_else(|| group_error("tg_end", "outside the remaining tiles"))
            })?;
            (start as usize, end as usize)
        } else {
            (0, grid.count() - 1)
        };
        byte_alignment(b)?;
        Ok((start, end))
    })
}

// Wire failures belong to AV1 even when the visitor has a different error type.
fn read_tile_data(
    c: &mut impl ByteCursor,
    grid: &TileInfo,
    last: bool,
) -> Av1CodecResult<(Bytes, ArithmeticTrace)> {
    let f = &Group::F;
    let size = if last {
        // A tile must include at least a termination bit. Request
        // a byte even at EOF to produce the precise Truncated node.
        c.remaining().max(1)
    } else {
        let raw = match grid.tile_size_bytes {
            1 => c.u8(f.tile_size_minus_1).map(u32::from),
            2 => c.u16_le(f.tile_size_minus_1).map(u32::from),
            3 => c.u24_le(f.tile_size_minus_1),
            _ => c.u32_le(f.tile_size_minus_1),
        }?;
        (raw as usize)
            .checked_add(1)
            .ok_or_else(|| group_error("tile_size_minus_1", "tile size overflow"))?
    };
    Ok(c.take_partition(f.tile_data, None, size)?)
}

/// Read one bounded tile group, returning the expected index of the next
/// group. The visitor sees each partition once. Its arithmetic trace is
/// attached to the original bytes on both success and failure.
pub fn read_tile_group<C: ByteCursor, E>(
    c: &mut C,
    header: &FrameHeader,
    expected_start: usize,
    in_frame: bool,
    mut visit: impl FnMut(Tile, Bytes, &mut ArithmeticTrace) -> Result<(), E>,
) -> Result<usize, E>
where
    E: From<Av1CodecError> + Display,
{
    let f = &Group::F;
    let grid = &header.tile_info;
    let total = c.remaining();
    let (start, end) = read_indices(c, grid, expected_start, in_frame)?;
    for index in start..=end {
        c.scope_indexed(f.tile, index as u32, |c| {
            let (bytes, mut trace) = read_tile_data(c, grid, index == end)?;
            let data_end = total - c.remaining();
            let row = index / grid.cols();
            let col = index % grid.cols();
            let tile = Tile {
                index,
                row,
                col,
                mi_row_start: grid.mi_row_starts[row],
                mi_row_end: grid.mi_row_starts[row + 1],
                mi_col_start: grid.mi_col_starts[col],
                mi_col_end: grid.mi_col_starts[col + 1],
                range: data_end - bytes.len()..data_end,
            };
            let result = visit(tile, bytes, &mut trace);
            c.finish_partition(trace);
            result
        })?;
    }
    Ok(end + 1)
}
