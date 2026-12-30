//! §§5.9.2 and 6.9.3. Grid coordinates are bounded by the number of
//! columns/rows, not by the canvas dimensions in samples.

use wire_codec::{BitCursor, FieldSpec, SyntaxValue, WireSchema};

use super::{MAX_NUM_ATLAS_SEGMENTS, entries, segment_count, storage, uvlc};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    seq::bounded_uvlc,
};

const MAX_ATLAS_COLS: u32 = 64;
const MAX_ATLAS_ROWS: u32 = 64;

/// An enhanced layout maps rectangular groups of regions to segment indices.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ats_enhanced_atlas_info", spec = media_standards::AV2, syntax = "5.9.2", semantics = "6.9.3")]
#[wire_transient(
    ats_num_region_columns_minus_1,
    domain = Numeric,
    syntax = "5.9.2.1",
    semantics = "6.9.3.1",
    doc = "Column count minus one, represented by the grid shape."
)]
#[wire_transient(
    ats_num_region_rows_minus_1,
    domain = Numeric,
    syntax = "5.9.2.1",
    semantics = "6.9.3.1",
    doc = "Row count minus one, represented by the grid shape."
)]
#[wire_transient(
    ats_uniform_spacing_flag,
    domain = Flag,
    syntax = "5.9.2.1",
    semantics = "6.9.3.1",
    doc = "One cell size applies to all regions."
)]
#[wire_computed(
    num_regions_in_atlas,
    domain = Numeric,
    syntax = "5.9.2.1",
    semantics = "6.9.3.1",
    doc = "Product of the column and row counts."
)]
#[wire_transient(
    ats_single_region_per_atlas_segment_flag,
    domain = Flag,
    syntax = "5.9.2.2",
    semantics = "6.9.3.2",
    doc = "Each grid cell constitutes one segment."
)]
#[wire_transient(
    ats_num_atlas_segments_minus_1,
    domain = Numeric,
    syntax = "5.9.2.2",
    semantics = "6.9.6",
    doc = "Number of explicitly mapped segments minus one."
)]
#[wire_scope(
    segment,
    syntax = "5.9.2.2",
    semantics = "6.9.3.2",
    doc = "Region bounds of one explicitly mapped segment."
)]
pub struct Av2EnhancedAtlas {
    /// Geometry of the rectangular grid of regions.
    #[wire(rename = "ats_region_info", syntax = "5.9.2.1", semantics = "6.9.3.1", domain = Structure)]
    pub grid: Av2AtlasGrid,
    /// Explicit region groups, absent for the implicit one-region-per-segment mapping.
    #[wire(
        domain = Structure,
        rename = "ats_region_to_segment_mapping",
        syntax = "5.9.2.2",
        semantics = "6.9.3.2"
    )]
    pub groups: Option<Vec<Av2AtlasRegionGroup>>,
}

/// Uniform grids retain the two counts. For explicit grids these are the
/// lengths of the two arrays, with no second mutable copy of either count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Av2AtlasGrid {
    Uniform {
        columns: u8,
        rows: u8,
        cell: Av2AtlasCell,
    },
    Explicit(Av2ExplicitAtlasGrid),
}

/// The shared size of a uniform region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_uniform_atlas_cell", spec = media_standards::AV2, syntax = "5.9.2.1", semantics = "6.9.3.1")]
pub struct Av2AtlasCell {
    /// Width of each region minus one.
    #[wire(domain = Numeric)]
    pub ats_region_width_minus_1: u32,
    /// Height of each region minus one.
    #[wire(domain = Numeric)]
    pub ats_region_height_minus_1: u32,
}

/// Independently signalled column widths and row heights.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_explicit_atlas_grid", spec = media_standards::AV2, syntax = "5.9.2.1", semantics = "6.9.3.1")]
#[wire_scope(column, doc = "One column in left-to-right order.")]
#[wire_scope(row, doc = "One row in top-to-bottom order.")]
pub struct Av2ExplicitAtlasGrid {
    /// Width of each column minus one.
    #[wire(domain = Numeric)]
    pub ats_column_width_minus_1: Vec<u32>,
    /// Height of each row minus one.
    #[wire(domain = Numeric)]
    pub ats_row_height_minus_1: Vec<u32>,
}

/// Inclusive region bounds of a segment, with offsets relative to its first cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_atlas_region_group", spec = media_standards::AV2, syntax = "5.9.2.2", semantics = "6.9.3.2")]
pub struct Av2AtlasRegionGroup {
    /// Column of the top-left region.
    #[wire(domain = Numeric)]
    pub ats_top_left_region_column: u8,
    /// Row of the top-left region.
    #[wire(domain = Numeric)]
    pub ats_top_left_region_row: u8,
    /// Column offset from the top-left to the bottom-right region.
    #[wire(domain = Numeric)]
    pub ats_bottom_right_region_column_off: u8,
    /// Row offset from the top-left to the bottom-right region.
    #[wire(domain = Numeric)]
    pub ats_bottom_right_region_row_off: u8,
}

impl Av2AtlasGrid {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Av2EnhancedAtlas::F;
        let columns = bounded_uvlc(
            b,
            f.ats_num_region_columns_minus_1,
            "ats_num_region_columns_minus_1",
            MAX_ATLAS_COLS - 1,
        )? + 1;
        let rows = bounded_uvlc(
            b,
            f.ats_num_region_rows_minus_1,
            "ats_num_region_rows_minus_1",
            MAX_ATLAS_ROWS - 1,
        )? + 1;
        let grid = if b.bit(f.ats_uniform_spacing_flag)? {
            let cell = Av2AtlasCell::F;
            Self::Uniform {
                columns: columns as u8,
                rows: rows as u8,
                cell: Av2AtlasCell {
                    ats_region_width_minus_1: uvlc(b, cell.ats_region_width_minus_1)?,
                    ats_region_height_minus_1: uvlc(b, cell.ats_region_height_minus_1)?,
                },
            }
        } else {
            let explicit = Av2ExplicitAtlasGrid::F;
            Self::Explicit(Av2ExplicitAtlasGrid {
                ats_column_width_minus_1: entries(b, explicit.column, columns as usize, |b, _| {
                    uvlc(b, explicit.ats_column_width_minus_1)
                })?,
                ats_row_height_minus_1: entries(b, explicit.row, rows as usize, |b, _| {
                    uvlc(b, explicit.ats_row_height_minus_1)
                })?,
            })
        };
        b.computed(f.num_regions_in_atlas, || {
            (SyntaxValue::UInt(u64::from(columns * rows)), None)
        });
        Ok(grid)
    }

    /// Numbers of columns and rows, in that order.
    pub fn shape(&self) -> (usize, usize) {
        match self {
            Self::Uniform { columns, rows, .. } => (usize::from(*columns), usize::from(*rows)),
            Self::Explicit(e) => (
                e.ats_column_width_minus_1.len(),
                e.ats_row_height_minus_1.len(),
            ),
        }
    }

    pub fn region_count(&self) -> usize {
        let (columns, rows) = self.shape();
        columns * rows
    }

    /// Widen before incrementing or accumulating the region dimensions.
    pub fn dimensions(&self) -> (u64, u64) {
        fn sum(values: &[u32]) -> u64 {
            values.iter().map(|&value| u64::from(value) + 1).sum()
        }
        match self {
            Self::Uniform {
                columns,
                rows,
                cell,
            } => (
                u64::from(*columns) * (u64::from(cell.ats_region_width_minus_1) + 1),
                u64::from(*rows) * (u64::from(cell.ats_region_height_minus_1) + 1),
            ),
            Self::Explicit(e) => (
                sum(&e.ats_column_width_minus_1),
                sum(&e.ats_row_height_minus_1),
            ),
        }
    }
}

impl Av2AtlasRegionGroup {
    fn parse<B: BitCursor>(b: &mut B, columns: usize, rows: usize) -> Av2CodecResult<Self> {
        let f = Self::F;
        // Bound offsets by the remaining cells before adding to a coordinate.
        let mut coordinate = |field: FieldSpec, count: usize| {
            bounded_uvlc(b, field, field.descriptor().name, (count - 1) as u32).map(|v| v as u8)
        };
        let x = coordinate(f.ats_top_left_region_column, columns)?;
        let y = coordinate(f.ats_top_left_region_row, rows)?;
        Ok(Self {
            ats_top_left_region_column: x,
            ats_top_left_region_row: y,
            ats_bottom_right_region_column_off: coordinate(
                f.ats_bottom_right_region_column_off,
                columns - usize::from(x),
            )?,
            ats_bottom_right_region_row_off: coordinate(
                f.ats_bottom_right_region_row_off,
                rows - usize::from(y),
            )?,
        })
    }

    /// Column and row of the last covered cell, inclusive.
    pub fn bottom_right(&self) -> (usize, usize) {
        (
            usize::from(self.ats_top_left_region_column)
                + usize::from(self.ats_bottom_right_region_column_off),
            usize::from(self.ats_top_left_region_row)
                + usize::from(self.ats_bottom_right_region_row_off),
        )
    }
}

impl Av2EnhancedAtlas {
    pub(super) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let grid = b.scope(f.grid, Av2AtlasGrid::parse)?;
        let groups = b.scope(f.groups, |b| {
            let flag = f.ats_single_region_per_atlas_segment_flag;
            let one_to_one = b.try_map_bit(flag, |one_to_one| {
                if one_to_one && grid.region_count() > MAX_NUM_ATLAS_SEGMENTS {
                    return Err(Av2CodecError::invalid(
                        "NumRegionsInAtlas",
                        grid.region_count() as u64,
                    ));
                }
                Ok(one_to_one)
            })?;
            if one_to_one {
                return Ok(None);
            }
            let count = segment_count(b, f.ats_num_atlas_segments_minus_1)?;
            let (columns, rows) = grid.shape();
            entries(b, f.segment, count, |b, _| {
                Av2AtlasRegionGroup::parse(b, columns, rows)
            })
            .map(Some)
        })?;
        Ok(Self { grid, groups })
    }

    pub fn segment_count(&self) -> usize {
        self.groups
            .as_ref()
            .map_or_else(|| self.grid.region_count(), Vec::len)
    }

    /// Resolve an explicit group or one cell in row-major order (Annex G.2.3).
    pub fn segment_regions(&self, index: usize) -> Option<Av2AtlasRegionGroup> {
        if let Some(groups) = &self.groups {
            return groups.get(index).copied();
        }
        if index >= self.grid.region_count() {
            return None;
        }
        let (columns, _) = self.grid.shape();
        Some(Av2AtlasRegionGroup {
            ats_top_left_region_column: (index % columns) as u8,
            ats_top_left_region_row: (index / columns) as u8,
            ats_bottom_right_region_column_off: 0,
            ats_bottom_right_region_row_off: 0,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        let sizes = match &self.grid {
            Av2AtlasGrid::Uniform { .. } => 0,
            Av2AtlasGrid::Explicit(e) => {
                storage(&e.ats_column_width_minus_1) + storage(&e.ats_row_height_minus_1)
            }
        };
        sizes + self.groups.as_ref().map_or(0, storage)
    }
}
