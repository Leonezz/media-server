//! AV2 §§5.17.8 and 6.16.8. The component count and both grid
//! extents are bounded by the syntax, independently of picture size.

use wire_codec::{BitCursor, WireSchema};

use crate::errors::Av2CodecResult;

const DIMENSION_BITS: u32 = 5;
const MAX_UNITS: usize = 1 << DIMENSION_BITS;
const MAX_COMPONENTS: usize = 3;

/// Initial indications are meaningful even when no detailed hints follow.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_banding_hints", spec = media_standards::AV2, syntax = "5.17.8", semantics = "6.16.8")]
#[wire_transient(
    banding_hints_flag,
    domain = Flag,
    doc = "Presence of component and optional spatial detail."
)]
pub struct Av2BandingHints {
    /// Compression introduced banding into this picture.
    #[wire(domain = Flag)]
    pub coding_banding_present_flag: bool,
    /// Source patterns might be detected as banding.
    #[wire(domain = Flag)]
    pub source_banding_present_flag: bool,
    /// Additional information, only possible when coding banding is present.
    #[wire(domain = Structure)]
    pub hints: Option<Box<Av2BandingDetails>>,
}

impl Av2BandingHints {
    // Four initial flags, three component records, the grid flag,
    // two dimensions, varying-size flag, block size, row/column sizes
    // and one presence bit for each cell of the largest grid.
    pub(super) const MAX_BYTES: usize = (4
        + MAX_COMPONENTS * (1 + 6 + 4)
        + 1
        + 2 * DIMENSION_BITS as usize
        + 1
        + 3
        + 2 * MAX_UNITS * DIMENSION_BITS as usize
        + MAX_UNITS * MAX_UNITS)
        .div_ceil(8);

    pub(super) fn parse(b: &mut impl BitCursor) -> Av2CodecResult<Self> {
        let f = Self::F;
        let coding_banding_present_flag = b.bit(f.coding_banding_present_flag)?;
        let source_banding_present_flag = b.bit(f.source_banding_present_flag)?;
        let hints = if coding_banding_present_flag && b.bit(f.banding_hints_flag)? {
            Some(Box::new(b.scope(f.hints, Av2BandingDetails::parse)?))
        } else {
            None
        };
        Ok(Self {
            coding_banding_present_flag,
            source_banding_present_flag,
            hints,
        })
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        let Some(hints) = &self.hints else { return 0 };
        let mut size = size_of::<Av2BandingDetails>() + size_of_val(&*hints.components);
        if let Some(grid) = &hints.band_units {
            size += grid.banding_in_band_unit_present_flag.capacity() * size_of::<u32>();
            if let Some(sizes) = &grid.sizes {
                size += sizes.vert_size_in_band_blocks_minus_1.capacity()
                    + sizes.horz_size_in_band_blocks_minus_1.capacity();
            }
        }
        size
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_banding_details", spec = media_standards::AV2, syntax = "5.17.8", semantics = "6.16.8")]
#[wire_transient(
    three_color_components_flag,
    domain = Flag,
    doc = "Three component entries instead of just component zero."
)]
#[wire_transient(
    banding_in_component_present_flag,
    domain = Flag,
    doc = "Width and step follow for this component."
)]
#[wire_transient(
    band_units_information_present_flag,
    domain = Flag,
    doc = "A grid of spatial banding indications follows."
)]
pub struct Av2BandingDetails {
    /// One or three component slots. Absent components retain their index.
    #[wire(rename = "component", domain = Structure)]
    pub components: Box<[Option<Av2BandingComponent>]>,
    /// Optional banding indications per spatial unit.
    #[wire(domain = Structure)]
    pub band_units: Option<Av2BandUnits>,
}

impl Av2BandingDetails {
    fn parse(b: &mut impl BitCursor) -> Av2CodecResult<Self> {
        let f = Self::F;
        let count = if b.bit(f.three_color_components_flag)? {
            MAX_COMPONENTS
        } else {
            1
        };
        let mut components = Vec::with_capacity(count);
        for plane in 0..count {
            components.push(b.scope_indexed(
                f.components,
                plane as u32,
                |b| -> Av2CodecResult<_> {
                    if !b.bit(f.banding_in_component_present_flag)? {
                        return Ok(None);
                    }
                    let fields = Av2BandingComponent::F;
                    Ok(Some(Av2BandingComponent {
                        max_band_width_minus_4: b.u8_bits(fields.max_band_width_minus_4, 6)?,
                        max_band_step_minus_1: b.u8_bits(fields.max_band_step_minus_1, 4)?,
                    }))
                },
            )?);
        }
        let band_units = b
            .bit(f.band_units_information_present_flag)?
            .then(|| b.scope(f.band_units, Av2BandUnits::parse))
            .transpose()?;
        Ok(Self {
            components: components.into_boxed_slice(),
            band_units,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_banding_component", spec = media_standards::AV2, syntax = "5.17.8", semantics = "6.16.8")]
pub struct Av2BandingComponent {
    /// Typical maximum width minus four in samples of this component.
    #[wire(unit = "samples", domain = Numeric)]
    pub max_band_width_minus_4: u8,
    /// Typical maximum step between two adjacent bands minus one.
    #[wire(domain = Numeric)]
    pub max_band_step_minus_1: u8,
}

impl Av2BandingComponent {
    pub const fn max_band_width(self) -> u8 {
        self.max_band_width_minus_4 + 4
    }
    pub const fn max_band_step(self) -> u8 {
        self.max_band_step_minus_1 + 1
    }
}

/// One bit per spatial unit, stored in row masks. Bit c covers column c.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_band_units", spec = media_standards::AV2, syntax = "5.17.8", semantics = "6.16.8")]
#[wire_scope(row, doc = "One band-unit row.")]
#[wire_scope(column, doc = "One band-unit column in this row.")]
#[wire_transient(num_band_units_rows_minus_1, domain = Numeric, doc = "Number of row masks minus one.")]
#[wire_transient(
    varying_size_band_units_flag,
    domain = Flag,
    doc = "Block size and explicit row and column extents follow."
)]
pub struct Av2BandUnits {
    /// Signalled width of every row mask minus one, including clear bits.
    #[wire(domain = Numeric)]
    pub num_band_units_cols_minus_1: u8,
    /// Explicit extents. Absence indicates a uniform grid.
    #[wire(domain = Structure)]
    pub sizes: Option<Av2BandUnitSizes>,
    /// The indicated cell contains banding.
    #[wire(domain = Flag)]
    pub banding_in_band_unit_present_flag: Vec<u32>,
}

impl Av2BandUnits {
    pub fn rows(&self) -> usize {
        self.banding_in_band_unit_present_flag.len()
    }

    pub fn columns(&self) -> usize {
        usize::from(self.num_band_units_cols_minus_1) + 1
    }

    /// Distinguish a coordinate outside the signalled grid from a clear cell.
    pub fn present(&self, row: usize, column: usize) -> Option<bool> {
        let mask = *self.banding_in_band_unit_present_flag.get(row)?;
        if column >= self.columns() {
            return None;
        }
        Some(mask & 1u32.checked_shl(column as u32)? != 0)
    }

    fn parse(b: &mut impl BitCursor) -> Av2CodecResult<Self> {
        let f = Self::F;
        let rows = b.u32_bits(f.num_band_units_rows_minus_1, DIMENSION_BITS)? + 1;
        let num_band_units_cols_minus_1 =
            b.u8_bits(f.num_band_units_cols_minus_1, DIMENSION_BITS)?;
        let columns = u32::from(num_band_units_cols_minus_1) + 1;
        let sizes = b
            .bit(f.varying_size_band_units_flag)?
            .then(|| b.scope(f.sizes, |b| Av2BandUnitSizes::parse(b, rows, columns)))
            .transpose()?;
        let mut masks = Vec::with_capacity(rows as usize);
        for row in 0..rows {
            masks.push(b.scope_indexed(f.row, row, |b| -> Av2CodecResult<_> {
                let mut mask = 0;
                for col in 0..columns {
                    let present = b.scope_indexed(f.column, col, |b| {
                        b.bit(f.banding_in_band_unit_present_flag)
                    })?;
                    mask |= u32::from(present) << col;
                }
                Ok(mask)
            })?);
        }
        Ok(Self {
            num_band_units_cols_minus_1,
            sizes,
            banding_in_band_unit_present_flag: masks,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_band_unit_sizes", spec = media_standards::AV2, syntax = "5.17.8", semantics = "6.16.8")]
#[wire_scope(row, doc = "Explicit height of one band-unit row.")]
#[wire_scope(column, doc = "Explicit width of one band-unit column.")]
pub struct Av2BandUnitSizes {
    /// Block dimension in luma samples is 16 shifted left by this exponent.
    #[wire(domain = Numeric)]
    pub band_block_in_luma_samples: u8,
    /// Row height minus one in band blocks.
    #[wire(domain = Numeric)]
    pub vert_size_in_band_blocks_minus_1: Vec<u8>,
    /// Column width minus one in band blocks.
    #[wire(domain = Numeric)]
    pub horz_size_in_band_blocks_minus_1: Vec<u8>,
}

impl Av2BandUnitSizes {
    fn parse(b: &mut impl BitCursor, rows: u32, columns: u32) -> Av2CodecResult<Self> {
        let f = Self::F;
        let band_block_in_luma_samples = b.u8_bits(f.band_block_in_luma_samples, 3)?;
        let mut heights = Vec::with_capacity(rows as usize);
        for row in 0..rows {
            heights.push(b.scope_indexed(f.row, row, |b| {
                b.u8_bits(f.vert_size_in_band_blocks_minus_1, DIMENSION_BITS)
            })?);
        }
        let mut widths = Vec::with_capacity(columns as usize);
        for col in 0..columns {
            widths.push(b.scope_indexed(f.column, col, |b| {
                b.u8_bits(f.horz_size_in_band_blocks_minus_1, DIMENSION_BITS)
            })?);
        }
        Ok(Self {
            band_block_in_luma_samples,
            vert_size_in_band_blocks_minus_1: heights,
            horz_size_in_band_blocks_minus_1: widths,
        })
    }

    /// Maximum legal value is 65,536 luma samples, one more than u16::MAX.
    pub fn row_height(&self, row: usize) -> Option<u32> {
        self.extent(*self.vert_size_in_band_blocks_minus_1.get(row)?)
    }
    pub fn column_width(&self, column: usize) -> Option<u32> {
        self.extent(*self.horz_size_in_band_blocks_minus_1.get(column)?)
    }
    fn extent(&self, size_minus_1: u8) -> Option<u32> {
        (16 * (u32::from(size_minus_1) + 1)).checked_shl(u32::from(self.band_block_in_luma_samples))
    }
}
