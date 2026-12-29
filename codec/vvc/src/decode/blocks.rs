//! H.266 V4 §§7.3.11.4–5 and 8.7.1. Evidence is collected from decoded
//! leaf CUs. Arithmetic decoder positions are not wire bit ranges.

use std::{fmt, sync::Arc};

use crate::{VvcChromaFormat, output::VvcReferenceSource};

mod capture;
mod edges;
mod subblocks;
mod uni;
pub(super) use capture::Capture;
pub use uni::{FilteredSample, UniMode, UniPlane, UniPrediction, UniSample, UniTap, UniWeight};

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
    /// Affine or subblock temporal motion prediction. See [BlockMap::subblock_at].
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
    /// Effective cu_act_enabled_flag for the entire coding unit.
    pub cu_act_enabled_flag: bool,
    /// Explicit mts_idx, or zero when inferred. Zero permits implicit MTS.
    pub mts_idx: u8,
    /// QpY used for this CU, before adding the bit-depth offset.
    pub qp_y: i8,
    pub slice_qp_y: i8,
    /// IntraPredModeY, including the inferred BDPCM direction. MIP uses
    /// a separate mode space and has no conventional intra mode.
    pub intra_mode: Option<u8>,
    pub qt_depth: u8,
    pub mtt_depth: u8,
    pub motion: InterMotion,
    /// Effective hpelIfIdx for a uniform translational prediction. At
    /// phase 8 this selects the alternative row of Table 27.
    pub hpel_if_idx: Option<u8>,
    // The selected slot, its weight table and picture filters were
    // checked while the slice's actual prediction inputs were available.
    uni_planes: uni::Eligible,
}

/// The visible image starts at (crop.x, crop.y) in the coded picture.
/// Clones share the immutable coding units and spatial index.
#[derive(Clone, PartialEq, Eq)]
pub struct BlockMap {
    pub coded_width: u32,
    pub coded_height: u32,
    pub ctu_size: u32,
    pub crop: Rect,
    uni_format: Option<UniFormat>,
    index: Arc<Index>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct UniFormat {
    depth: u8,
    chroma: VvcChromaFormat,
    /// MaxTbSizeY (32 or 64) when any slice enables deblocking.
    deblock_tb: Option<u8>,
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
    // A picture has at most one CU and one field per cell. [0, cells)
    // addresses units directly, [cells, 2*cells) addresses spatial fields.
    addresses: Vec<u32>,
    units: Vec<CodingUnit>,
    fields: Vec<SpatialField>,
    weights: Vec<uni::WeightSlot>,
    // Per-slice reference windows, only for independent subpicture clipping.
    clips: Vec<Rect>,
}

#[derive(PartialEq, Eq)]
struct SpatialField {
    unit: u32,
    vectors: [Option<Translation>; 2],
}

impl BlockMap {
    /// Luma leaves in decoding order. Local dual-tree chroma leaves are
    /// reconstructed but do not appear a second time over the same samples.
    pub fn units(&self) -> &[CodingUnit] {
        &self.index.units
    }

    /// Query coded picture coordinates, including the area outside the crop.
    pub fn at(&self, x: u32, y: u32) -> Option<&CodingUnit> {
        let address = self.address(x, y)?;
        let unit = match address.checked_sub(self.index.addresses.len()) {
            Some(field) => self.index.fields.get(field)?.unit as usize,
            None => address,
        };
        self.index.units.get(unit)
    }

    fn address(&self, x: u32, y: u32) -> Option<usize> {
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
        Some(*index.addresses.get(address)? as usize)
    }

    /// Shared storage charged once against the per-picture limit.
    pub fn retained_bytes(&self) -> usize {
        self.index.retained_bytes()
    }
}

impl Index {
    fn retained_bytes(&self) -> usize {
        index_bytes(self.addresses.capacity(), self.units.capacity())
            + self.fields.capacity() * size_of::<SpatialField>()
            + self.weights.capacity() * size_of::<uni::WeightSlot>()
            + self.clips.capacity() * size_of::<Rect>()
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
    /// A necessary picture-level condition. Each PU must also qualify.
    uni_format: Option<UniFormat>,
    width: u32,
    height: u32,
    ctu: u32,
    crop: Rect,
    budget: usize,
}

// Charge allocated capacity, not the number of elements filled so far.
fn reserve<T>(storage: &mut Vec<T>, end: usize, max: usize, free: usize) -> Result<()> {
    if end <= storage.capacity() {
        return Ok(());
    }
    let limit = max.min(storage.capacity().saturating_add(free / size_of::<T>()));
    if end > limit {
        return Err(BlockMapError::BudgetExceeded);
    }
    let target = (2 * storage.len()).max(end).min(limit);
    storage
        .try_reserve_exact(target - storage.len())
        .map_err(|_| BlockMapError::BudgetExceeded)?;
    if storage.capacity() > limit {
        return Err(BlockMapError::BudgetExceeded);
    }
    Ok(())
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
        if cells > EMPTY as usize / 2 || index_bytes(cells, 1) > budget {
            return Err(BlockMapError::BudgetExceeded);
        }
        let mut addresses = Vec::new();
        addresses
            .try_reserve_exact(cells)
            .map_err(|_| BlockMapError::BudgetExceeded)?;
        if index_bytes(addresses.capacity(), 1) > budget {
            return Err(BlockMapError::BudgetExceeded);
        }
        addresses.resize(cells, EMPTY);
        Ok(Self {
            index: Index {
                stride,
                addresses,
                units: Vec::new(),
                fields: Vec::new(),
                weights: Vec::new(),
                clips: Vec::new(),
            },
            uni_format: None,
            width,
            height,
            ctu,
            crop,
            budget,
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
        let free = self.budget.saturating_sub(self.index.retained_bytes());
        let Index {
            stride,
            addresses,
            units,
            ..
        } = &mut self.index;
        let end = units.len() + 1;
        reserve(units, end, addresses.len(), free)?;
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
            uni_format: self.uni_format,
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
            cu_act_enabled_flag: false,
            mts_idx: 0,
            qp_y: -2,
            slice_qp_y: 0,
            intra_mode: Some(1),
            qt_depth: 2,
            mtt_depth: 0,
            motion: InterMotion::NotInter,
            hpel_if_idx: None,
            uni_planes: uni::Eligible::None,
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
    fn subblock_storage_is_budgeted_and_every_selected_slot_must_resolve() {
        use crate::output::{VvcReferenceBinding, VvcReferenceTarget, VvcSliceReferences};
        use oxideav_h266::inter::{MotionField, MvField};

        let binding = VvcReferenceBinding::<()> {
            target: VvcReferenceTarget::ShortTerm(2),
            source: VvcReferenceSource::Generated { poc: 2 },
            active: true,
            scale: None,
        };
        let mut field = MotionField::new(16, 8);
        let mv = MvField {
            available: true,
            mode_inter: true,
            pred_flag_l1: true,
            ref_idx_l1: 0,
            ..Default::default()
        };
        let record = |field: &MotionField, budget, reference| {
            let mut builder = Builder::new(16, 8, 32, CROP, budget)?;
            let refs = VvcSliceReferences {
                lists: [vec![], vec![reference]],
                collocated: None,
            };
            builder.record(unit(0), field, &refs)?;
            builder.record(
                CodingUnit {
                    mode: Mode::Inter,
                    intra_mode: None,
                    motion: InterMotion::Subblock,
                    ..unit(8)
                },
                field,
                &refs,
            )?;
            builder.finish()
        };
        let budget = index_bytes(8, 2) + size_of::<SpatialField>();
        field.write_block(8, 0, 8, 8, mv);
        let map = record(&field, budget, binding).unwrap();
        assert_eq!(map.retained_bytes(), budget);
        assert_eq!(map.subblock_at(7, 0), None);
        let [unused, selected] = map.subblock_at(15, 7).unwrap();
        assert_eq!(unused, None);
        assert_eq!(selected.unwrap().reference, binding.source);
        assert_eq!(
            record(&field, budget - 1, binding),
            Err(BlockMapError::BudgetExceeded)
        );
        for invalid in [
            VvcReferenceBinding {
                active: false,
                ..binding
            },
            VvcReferenceBinding {
                source: VvcReferenceSource::Missing,
                ..binding
            },
        ] {
            assert_eq!(
                record(&field, budget, invalid),
                Err(BlockMapError::Inconsistent)
            );
        }
        for invalid in [
            MvField {
                pred_flag_l1: false,
                ..mv
            },
            MvField {
                available: false,
                ..mv
            },
            MvField {
                ref_idx_l1: 1,
                ..mv
            },
        ] {
            field.write_block(12, 4, 4, 4, invalid);
            assert_eq!(
                record(&field, budget, binding),
                Err(BlockMapError::Inconsistent)
            );
        }
    }

    fn aliased_lists() -> crate::output::VvcSliceReferences<()> {
        use crate::{
            access::VvcReferenceScale,
            output::{VvcReferenceBinding, VvcReferenceTarget, VvcSliceReferences},
        };

        let binding = VvcReferenceBinding {
            target: VvcReferenceTarget::ShortTerm(0),
            source: VvcReferenceSource::Picture { id: (), poc: 0 },
            active: true,
            scale: Some(VvcReferenceScale {
                x: 1 << 14,
                y: 1 << 14,
                constraints_active: false,
                translation: Some([0, 0]),
            }),
        };
        VvcSliceReferences {
            lists: [vec![binding; 2], vec![binding]],
            collocated: None,
        }
    }

    #[test]
    fn default_average_checks_both_selected_slots_but_ignores_other_entries() {
        use oxideav_h266::inter::{ExplicitWpTables, MotionField, MvField, WpRefEntry};

        let check =
            |refs: &crate::output::VvcSliceReferences<()>, weights: &ExplicitWpTables, bcw_idx| {
                let mut builder = Builder::new(16, 8, 32, CROP, usize::MAX).unwrap();
                builder.uni_format = Some(UniFormat {
                    depth: 10,
                    chroma: VvcChromaFormat::Yuv420,
                    deblock_tb: None,
                });
                let mut field = MotionField::new(16, 8);
                let mv = MvField {
                    available: true,
                    mode_inter: true,
                    pred_flag_l0: true,
                    pred_flag_l1: true,
                    ref_idx_l0: 1,
                    ref_idx_l1: 0,
                    bcw_idx,
                    ..Default::default()
                };
                field.write_block(0, 0, 8, 8, mv);
                let cu = CodingUnit {
                    mode: Mode::Inter,
                    skip: true,
                    merge: true,
                    hpel_if_idx: Some(0),
                    motion: InterMotion::Translational(capture::translations(mv, refs).unwrap()),
                    ..unit(0)
                };
                let tools = uni::Refinements {
                    poc: 1,
                    dmvr: true,
                    bdof: true,
                    sym_mvd: false,
                };
                let eligible = builder
                    .eligible_planes(&cu, refs, Some(weights), true, &field, tools)
                    .unwrap();
                assert!(builder.index.weights.is_empty());
                eligible
            };
        let mut refs = aliased_lists();
        let mut weights = ExplicitWpTables {
            l0: vec![WpRefEntry::default(); 2],
            l1: vec![WpRefEntry::default()],
            ..Default::default()
        };
        weights.l0[0].luma_flag = true;
        assert_eq!(check(&refs, &weights, 0), uni::Eligible::All);
        assert_eq!(check(&refs, &weights, 1), uni::Eligible::None);
        weights.l1[0].chroma_flag = true;
        assert_eq!(check(&refs, &weights, 0), uni::Eligible::None);
        weights.l1[0].chroma_flag = false;
        weights.l0[1].luma_flag = true;
        assert_eq!(check(&refs, &weights, 0), uni::Eligible::None);
        weights.l0[1].luma_flag = false;
        refs.lists[1][0].scale.as_mut().unwrap().constraints_active = true;
        assert_eq!(check(&refs, &weights, 0), uni::Eligible::None);
        refs.lists[1][0].scale.as_mut().unwrap().constraints_active = false;
        refs.lists[1][0].source = VvcReferenceSource::Generated { poc: 0 };
        assert_eq!(check(&refs, &weights, 0), uni::Eligible::None);
    }

    #[test]
    fn weight_slots_distinguish_aliased_lists_and_slices_with_exact_capacity() {
        use oxideav_h266::inter::{ExplicitWpTables, MotionField, MvField, WpRefEntry};
        let refs = aliased_lists();
        let entry = |offset| WpRefEntry {
            luma_flag: true,
            chroma_flag: true,
            luma_weight: 4,
            luma_offset: offset,
            chroma_weight: [8, 8],
            chroma_offset: [-offset, 2 * offset],
        };
        let tables = |base| ExplicitWpTables {
            luma_log2_denom: 2,
            chroma_log2_denom: 3,
            l0: vec![entry(base), entry(base + 1)],
            l1: vec![entry(base + 2)],
        };
        let weights = [tables(1), tables(4)];
        // Four distinct keys. Repeat the first three with different neighbours.
        let slots = [
            (0, 1, 0),
            (0, 0, 1),
            (0, 0, 0),
            (0, 0, 1),
            (0, 0, 0),
            (0, 1, 0),
            (1, 0, 0),
            (1, 0, 0),
        ];
        let record = |budget, depth, bcw_idx| -> Result<BlockMap> {
            let mut builder = Builder::new(64, 8, 64, CROP, budget)?;
            builder.uni_format = Some(UniFormat {
                depth,
                chroma: VvcChromaFormat::Yuv444,
                deblock_tb: None,
            });
            let mut field = MotionField::new(64, 8);
            for (i, (slice_index, list, slot)) in slots.into_iter().enumerate() {
                let x = i as u32 * 8;
                let mv = MvField {
                    available: true,
                    mode_inter: true,
                    pred_flag_l0: list == 0,
                    pred_flag_l1: list == 1,
                    ref_idx_l0: slot,
                    ref_idx_l1: slot,
                    bcw_idx,
                    ..Default::default()
                };
                field.write_block(x, 0, 8, 8, mv);
                let mut cu = CodingUnit {
                    slice_index,
                    mode: Mode::Inter,
                    skip: true,
                    merge: true,
                    intra_mode: None,
                    motion: InterMotion::Translational(capture::translations(mv, &refs)?),
                    hpel_if_idx: Some(0),
                    ..unit(x)
                };
                cu.uni_planes = builder.eligible_planes(
                    &cu,
                    &refs,
                    Some(&weights[slice_index]),
                    true,
                    &field,
                    uni::Refinements {
                        poc: 1,
                        dmvr: false,
                        bdof: false,
                        sym_mvd: false,
                    },
                )?;
                builder.push(cu)?;
            }
            builder.finish()
        };
        let base = index_bytes(32, slots.len());
        let budget = base + 4 * size_of::<uni::WeightSlot>();
        let map = record(budget, 10, 0).unwrap();
        assert_eq!(map.retained_bytes(), budget);
        assert_eq!(map.index.weights.len(), 4);
        assert_eq!(
            record(budget - 1, 10, 0),
            Err(BlockMapError::BudgetExceeded)
        );
        for (i, offset) in [3, 2, 1, 2, 1, 3, 4, 4].into_iter().enumerate() {
            for (plane, denom, factor) in [
                (UniPlane::Luma, 2, 1),
                (UniPlane::Cb, 3, -1),
                (UniPlane::Cr, 3, 2),
            ] {
                let op = map.uni_at(plane, 8 * i as u32, 0).unwrap();
                let weight = op.weight().unwrap();
                assert_eq!(weight.log2_denom, denom);
                assert_eq!(weight.offset, factor * offset * 4);
                assert_eq!(
                    op.predict(|_| Some(300)).unwrap().value,
                    (300 + factor * offset * 4) as u16
                );
            }
        }
        for map in [record(base, 16, 0).unwrap(), record(base, 10, 1).unwrap()] {
            assert!(map.index.weights.is_empty());
            assert!(map.uni_at(UniPlane::Luma, 0, 0).is_none());
            assert!(map.uni_at(UniPlane::Cr, 0, 0).is_none());
        }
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
