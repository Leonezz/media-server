//! H.266 V4 §§7.3.11.4–5 and 8.7.1. Evidence is collected from decoded
//! leaf CUs. Arithmetic decoder positions are not wire bit ranges.

use std::{fmt, sync::Arc};

use crate::output::VvcReferenceSource;

mod capture;
pub(super) use capture::{Capture, supports_sequence};

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BlockMapError {
    #[error("VVC coding unit collection is disabled")]
    Disabled,
    #[error("VVC coding unit collection does not support {0}")]
    Unsupported(&'static str),
    #[error("VVC coding unit map exceeds its memory budget")]
    BudgetExceeded,
    #[error("VVC coding unit evidence disagrees with the selected picture")]
    Inconsistent,
}

/// Half-open rectangle in luma samples from the top-left of the coded picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Intra,
    Inter,
    Ibc,
    Palette,
}

/// The selected reference and spatial MvLX, in sixteenths of a luma sample.
/// The vector precedes decoder-side refinements such as DMVR. These are
/// resolved list slots, independent of merge candidate indices and MVP flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Translation {
    pub ref_idx: u8,
    pub reference: VvcReferenceSource<()>,
    pub dx_16: i32,
    pub dy_16: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterMotion {
    /// Intra, IBC and palette CUs never use an external prediction list.
    NotInter,
    /// A single motion field for this whole CU. Slots are L0 and L1.
    Translational([Option<Translation>; 2]),
    /// Geometric partitions cannot be represented by one field per CU.
    Geometric,
    /// Affine or subblock temporal motion prediction.
    Subblock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodingUnit {
    pub rect: Rect,
    /// CtbAddrInRs, independent of the traversal order.
    pub ctu_address: u32,
    /// Zero-based index in the access unit's array of slices.
    pub slice_index: usize,
    pub mode: Mode,
    pub skip: bool,
    /// Effective general_merge_flag. Inferred true for skip (§7.4.12.5).
    pub merge: bool,
    /// QpY used for this CU, before adding the bit-depth offset.
    pub qp_y: i8,
    pub slice_qp_y: i8,
    /// IntraPredModeY, including the inferred BDPCM direction. MIP uses
    /// a separate mode space and has no conventional intra mode.
    pub intra_mode: Option<u8>,
    pub qt_depth: u8,
    pub mtt_depth: u8,
    pub motion: InterMotion,
}

/// The visible image starts at (crop.x, crop.y) in the coded picture.
/// Clones share the immutable coding units and spatial index.
#[derive(Clone, PartialEq, Eq)]
pub struct BlockMap {
    pub coded_width: u32,
    pub coded_height: u32,
    pub ctu_size: u32,
    pub crop: Rect,
    index: Arc<Index>,
}

impl fmt::Debug for BlockMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockMap")
            .field("coded_width", &self.coded_width)
            .field("coded_height", &self.coded_height)
            .field("ctu_size", &self.ctu_size)
            .field("crop", &self.crop)
            .field("units", &self.index.units.len())
            .finish()
    }
}

// Minimum luma CU side in samples (§7.4.3.4).
const CELL: u32 = 4;
const EMPTY: u32 = u32::MAX;

#[derive(PartialEq, Eq)]
struct Index {
    stride: usize,
    addresses: Vec<u32>,
    units: Vec<CodingUnit>,
}

impl BlockMap {
    /// Luma leaves in decoding order. Local dual-tree chroma leaves are
    /// reconstructed but do not appear a second time over the same samples.
    pub fn units(&self) -> &[CodingUnit] {
        &self.index.units
    }

    /// Query coded picture coordinates, including the area outside the crop.
    pub fn at(&self, x: u32, y: u32) -> Option<&CodingUnit> {
        if x >= self.coded_width || y >= self.coded_height {
            return None;
        }
        let index = &self.index;
        let column = (x / CELL) as usize;
        if column >= index.stride {
            return None;
        }
        let address = ((y / CELL) as usize)
            .checked_mul(index.stride)?
            .checked_add(column)?;
        index.units.get(*index.addresses.get(address)? as usize)
    }

    /// Shared storage charged once against the per-picture limit.
    pub fn retained_bytes(&self) -> usize {
        index_bytes(self.index.addresses.capacity(), self.index.units.capacity())
    }
}

type Result<T> = std::result::Result<T, BlockMapError>;

fn index_bytes(cells: usize, units: usize) -> usize {
    size_of::<Index>()
        + 2 * size_of::<usize>()
        + cells * size_of::<u32>()
        + units * size_of::<CodingUnit>()
}

struct Builder {
    index: Index,
    width: u32,
    height: u32,
    ctu: u32,
    crop: Rect,
    limit: usize,
}

impl Builder {
    // All dimensions come from the already checked reconstruction limits.
    fn new(width: u32, height: u32, ctu: u32, crop: Rect, budget: usize) -> Result<Self> {
        if width == 0
            || height == 0
            || !width.is_multiple_of(CELL)
            || !height.is_multiple_of(CELL)
            || !ctu.is_power_of_two()
            || ctu < CELL
            || crop.width == 0
            || crop.height == 0
            || crop.x.checked_add(crop.width).is_none_or(|v| v > width)
            || crop.y.checked_add(crop.height).is_none_or(|v| v > height)
        {
            return Err(BlockMapError::Inconsistent);
        }
        let stride = (width / CELL) as usize;
        let cells = stride * (height / CELL) as usize;
        if index_bytes(cells, 1) > budget {
            return Err(BlockMapError::BudgetExceeded);
        }
        let mut addresses = Vec::new();
        addresses
            .try_reserve_exact(cells)
            .map_err(|_| BlockMapError::BudgetExceeded)?;
        let limit =
            budget.saturating_sub(index_bytes(addresses.capacity(), 0)) / size_of::<CodingUnit>();
        addresses.resize(cells, EMPTY);
        Ok(Self {
            index: Index {
                stride,
                addresses,
                units: Vec::new(),
            },
            width,
            height,
            ctu,
            crop,
            limit: limit.min(cells),
        })
    }

    fn push(&mut self, cu: CodingUnit) -> Result<()> {
        let Rect {
            x,
            y,
            width,
            height,
        } = cu.rect;
        let right = x.checked_add(width).ok_or(BlockMapError::Inconsistent)?;
        let bottom = y.checked_add(height).ok_or(BlockMapError::Inconsistent)?;
        if width == 0
            || height == 0
            || right > self.width
            || bottom > self.height
            || [x, y, width, height]
                .iter()
                .any(|n| !n.is_multiple_of(CELL))
            || x / self.ctu != (right - 1) / self.ctu
            || y / self.ctu != (bottom - 1) / self.ctu
            || cu.ctu_address != y / self.ctu * self.width.div_ceil(self.ctu) + x / self.ctu
        {
            return Err(BlockMapError::Inconsistent);
        }
        let Index {
            stride,
            addresses,
            units,
        } = &mut self.index;
        if units.len() == self.limit {
            return Err(BlockMapError::BudgetExceeded);
        }
        if units.len() == units.capacity() {
            let target = (2 * units.len()).max(1).min(self.limit);
            units
                .try_reserve_exact(target - units.len())
                .map_err(|_| BlockMapError::BudgetExceeded)?;
            if units.capacity() > self.limit {
                return Err(BlockMapError::BudgetExceeded);
            }
        }
        for row in y / CELL..bottom / CELL {
            let base = row as usize * *stride;
            let cells = &mut addresses[base + (x / CELL) as usize..base + (right / CELL) as usize];
            if cells.iter().any(|&address| address != EMPTY) {
                return Err(BlockMapError::Inconsistent);
            }
            cells.fill(units.len() as u32);
        }
        units.push(cu);
        Ok(())
    }

    fn finish(self) -> Result<BlockMap> {
        if self.index.addresses.contains(&EMPTY) {
            return Err(BlockMapError::Inconsistent);
        }
        Ok(BlockMap {
            coded_width: self.width,
            coded_height: self.height,
            ctu_size: self.ctu,
            crop: self.crop,
            index: Arc::new(self.index),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CROP: Rect = Rect {
        x: 2,
        y: 4,
        width: 10,
        height: 4,
    };

    fn unit(x: u32) -> CodingUnit {
        CodingUnit {
            rect: Rect {
                x,
                y: 0,
                width: 8,
                height: 8,
            },
            ctu_address: 0,
            slice_index: 0,
            mode: Mode::Intra,
            skip: false,
            merge: false,
            qp_y: -2,
            slice_qp_y: 0,
            intra_mode: Some(1),
            qt_depth: 2,
            mtt_depth: 0,
            motion: InterMotion::NotInter,
        }
    }

    #[test]
    fn partial_or_overlapping_coverage_cannot_escape() {
        for x in [0, 4, 7, 12, u32::MAX] {
            let mut map = Builder::new(16, 8, 32, CROP, usize::MAX).unwrap();
            map.push(unit(0)).unwrap();
            assert_eq!(map.push(unit(x)), Err(BlockMapError::Inconsistent));
        }
        let mut map = Builder::new(16, 8, 32, CROP, usize::MAX).unwrap();
        map.push(unit(8)).unwrap();
        assert_eq!(map.finish(), Err(BlockMapError::Inconsistent));
        let mut map = Builder::new(64, 8, 32, CROP, usize::MAX).unwrap();
        assert_eq!(map.push(unit(28)), Err(BlockMapError::Inconsistent));
        assert_eq!(map.push(unit(32)), Err(BlockMapError::Inconsistent));
    }

    #[test]
    fn budget_is_charged_before_index_and_unit_growth() {
        let expected = index_bytes(8, 2);
        for (budget, error_at) in [(0, 0), (index_bytes(8, 1) - 1, 0), (expected - 1, 2)] {
            let mut stage = 0;
            let map = Builder::new(16, 8, 32, CROP, budget).and_then(|mut map| {
                stage = 1;
                map.push(unit(0))?;
                stage = 2;
                map.push(unit(8))?;
                map.finish()
            });
            assert_eq!(map, Err(BlockMapError::BudgetExceeded));
            assert_eq!(stage, error_at);
        }
        let mut map = Builder::new(16, 8, 32, CROP, expected).unwrap();
        map.push(unit(0)).unwrap();
        map.push(unit(8)).unwrap();
        let map = map.finish().unwrap();
        assert_eq!(map.retained_bytes(), expected);
        assert_eq!(map.crop, CROP);
        assert_eq!(map.at(0, 0), Some(&unit(0)));
        assert_eq!(map.at(7, 7), Some(&unit(0)));
        assert_eq!(map.at(8, 0), Some(&unit(8)));
        assert_eq!(map.at(15, 7), Some(&unit(8)));
        assert_eq!(map.at(16, 7), None);
        assert_eq!(map.at(0, 8), None);
        assert_eq!(map.at(u32::MAX, u32::MAX), None);
        assert!(Arc::ptr_eq(&map.index, &map.clone().index));
    }
}
