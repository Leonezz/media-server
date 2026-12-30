//! Coverage describes the predicting luma area selecting each slot. A
//! spatial vector cannot identify the final sample footprint after refinement.
use analyzer_core::{
    SubUnitId,
    model::{MotionVector, PredictionCell},
};
use analyzer_playback::{
    BlockMap, DecodedVideoFrame,
    model::{
        BlockRect, CodingMode, CodingUnit, SpatialMotion, SpatialSubblock, SpatialTranslation,
    },
};

use super::{PictureGeometry, PictureReferences, ReferenceSlot, ReferenceSource, ReferenceUsage};

/// A locked point retains native precision. Only the existing prediction
/// grid can supply a quarter-sample motion vector for sample projection.
#[derive(Clone, Copy, Debug)]
pub struct ReferenceProbe(Probe);

#[derive(Clone, Copy, Debug)]
enum Probe {
    Grid(PredictionCell),
    CodingUnit {
        slice: usize,
        unit: SubUnitId,
        vectors: Option<[Option<SpatialTranslation>; 2]>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotObservation {
    Unused,
    Grid(MotionVector),
    Spatial(SpatialTranslation),
}

impl ReferenceProbe {
    pub fn at(map: &BlockMap, x: u32, y: u32) -> Option<Self> {
        if let Some(units) = map.coding_units() {
            let cu = units.at(x, y)?;
            return Some(Self(Probe::CodingUnit {
                slice: cu.slice_index,
                unit: cu.unit_id,
                vectors: spatial(cu, || units.subblock_at(x, y)),
            }));
        }
        map.prediction_at(x, y).map(|cell| Self(Probe::Grid(cell)))
    }

    pub fn slice_index(self) -> usize {
        match self.0 {
            Probe::Grid(cell) => cell.slice_index,
            Probe::CodingUnit { slice, .. } => slice,
        }
    }

    /// Prefer the first selected physical source. Generated recovery
    /// pictures have no record to follow, even if their slot was selected.
    pub fn preferred(self, picture: &PictureReferences) -> Option<ReferenceSlot> {
        match self.0 {
            Probe::Grid(cell) => ReferenceSlot::preferred(picture, cell),
            Probe::CodingUnit {
                slice,
                unit,
                vectors,
            } => {
                let vectors = bound(picture, slice, unit, vectors?)?;
                vectors.into_iter().enumerate().find_map(|(list, mv)| {
                    let mv = mv?;
                    mv.source.frame_id()?;
                    Some(ReferenceSlot {
                        slice,
                        list,
                        index: usize::from(mv.slot),
                    })
                })
            }
        }
    }

    /// Absence means unknown, including another slice, geometric partitions,
    /// and missing fields. A measured zero displacement is still a selection.
    pub fn observation(
        self,
        picture: &PictureReferences,
        slot: ReferenceSlot,
    ) -> Option<SlotObservation> {
        if self.slice_index() != slot.slice {
            return None;
        }
        Some(match self.0 {
            Probe::Grid(cell) => match slot.observed(Some(cell))? {
                true => SlotObservation::Grid(slot.motion(cell)?),
                false => SlotObservation::Unused,
            },
            Probe::CodingUnit {
                slice,
                unit,
                vectors,
            } => {
                let vectors = bound(picture, slice, unit, vectors?)?;
                if slot.source(picture)? == ReferenceSource::Missing {
                    return None;
                }
                match vectors.get(slot.list)? {
                    Some(mv) if usize::from(mv.slot) == slot.index => SlotObservation::Spatial(*mv),
                    _ => SlotObservation::Unused,
                }
            }
        })
    }
}

impl ReferenceUsage {
    /// Publish a complete VVC measurement or leave every slot unknown,
    /// including for a picture with no coded candidates.
    pub fn from_coding_units(
        picture: &PictureReferences,
        frame: &DecodedVideoFrame,
        cancelled: impl Fn() -> bool,
    ) -> Option<Self> {
        let map = frame.blocks.as_ref()?;
        let geometry = map.picture_geometry();
        if (geometry.crop.width, geometry.crop.height) != (frame.width(), frame.height()) {
            return None;
        }
        let units = map.coding_units()?;
        measure(
            picture,
            geometry,
            |x, y| units.at(x, y),
            |x, y| units.subblock_at(x, y),
            cancelled,
        )
    }
}

fn spatial(
    cu: CodingUnit,
    subblock: impl FnOnce() -> Option<SpatialSubblock>,
) -> Option<[Option<SpatialTranslation>; 2]> {
    let motion = match (cu.mode, cu.motion) {
        (CodingMode::Intra | CodingMode::Ibc | CodingMode::Palette, SpatialMotion::NotInter) => {
            return Some([None; 2]);
        }
        (CodingMode::Inter, SpatialMotion::Translational(motion)) => motion,
        (CodingMode::Inter, SpatialMotion::Subblock) => {
            let cell = subblock()?;
            (cell.unit_id == cu.unit_id).then_some(cell.vectors)?
        }
        // A geometric partition cannot be reduced to a single list choice.
        _ => return None,
    };
    (motion != [None; 2]).then_some(motion)
}

fn bound(
    picture: &PictureReferences,
    slice: usize,
    unit: SubUnitId,
    motion: [Option<SpatialTranslation>; 2],
) -> Option<[Option<SpatialTranslation>; 2]> {
    let slice = picture.slices.get(slice)?;
    if picture.skipped_rasl() || unit != slice.sub_unit_id {
        return None;
    }
    for (list, vector) in motion.into_iter().enumerate() {
        let Some(mv) = vector else { continue };
        if mv.source == ReferenceSource::Missing
            || slice.source(list, usize::from(mv.slot))? != mv.source
        {
            return None;
        }
    }
    Some(motion)
}

fn selected(
    picture: &PictureReferences,
    cu: CodingUnit,
    subblock: impl FnOnce() -> Option<SpatialSubblock>,
) -> Option<[Option<usize>; 2]> {
    let motion = bound(picture, cu.slice_index, cu.unit_id, spatial(cu, subblock)?)?;
    // A generated picture has no physical edge to publish.
    if motion
        .iter()
        .flatten()
        .any(|v| v.source.frame_id().is_none())
    {
        return None;
    }
    Some(motion.map(|mv| mv.map(|v| usize::from(v.slot))))
}

fn measure(
    picture: &PictureReferences,
    geometry: PictureGeometry,
    mut probe: impl FnMut(u32, u32) -> Option<CodingUnit>,
    mut subblock: impl FnMut(u32, u32) -> Option<SpatialSubblock>,
    cancelled: impl Fn() -> bool,
) -> Option<ReferenceUsage> {
    let crop = geometry.crop;
    if crop.width == 0
        || crop.height == 0
        || crop.x.checked_add(crop.width)? > geometry.coded_width
        || crop.y.checked_add(crop.height)? > geometry.coded_height
        || picture.skipped_rasl()
        || cancelled()
    {
        return None;
    }
    let mut usage = ReferenceUsage::for_picture(picture);
    // The minimum luma CU side is 4 (§7.4.3.4). Visit each coded cell once
    // even when the crop cuts through both the first and the last column.
    const CELL: u32 = SpatialSubblock::SIDE;
    let mut y = 0;
    while y < crop.height {
        if cancelled() {
            return None;
        }
        let height = (CELL - (crop.y + y) % CELL).min(crop.height - y);
        let mut x = 0;
        while x < crop.width {
            let width = (CELL - (crop.x + x) % CELL).min(crop.width - x);
            let cu = probe(x, y)?;
            let rect = cu.rect;
            if rect.x > x
                || rect.y > y
                || rect.x.checked_add(rect.width)? < x + width
                || rect.y.checked_add(rect.height)? < y + height
            {
                return None;
            }
            usage.observe(
                cu.slice_index,
                selected(picture, cu, || {
                    let cell = subblock(x, y)?;
                    let rect = BlockRect {
                        x,
                        y,
                        width,
                        height,
                    };
                    let coded = SpatialSubblock::coded_rect_at(crop.x + x, crop.y + y);
                    (cell.rect == rect && cell.coded_rect == coded).then_some(cell)
                })?,
                u64::from(width * height),
            )?;
            x += width;
        }
        y += height;
    }
    (!cancelled()).then_some(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projection::reference_usage::tests::picture;
    use analyzer_core::{FrameId, GeneratedReference, SubUnitId};
    use analyzer_playback::model::SpatialTranslation;

    const GEOMETRY: PictureGeometry = PictureGeometry {
        crop: BlockRect {
            x: 2,
            y: 2,
            width: 7,
            height: 6,
        },
        coded_width: 12,
        coded_height: 8,
    };

    fn two_slices() -> PictureReferences {
        let mut refs = picture();
        let mut second = refs.slices[0].clone();
        second.sub_unit_id = SubUnitId(2);
        second.lists[0][1] = Some(FrameId(3));
        refs.slices.push(second);
        refs
    }

    fn cu(x: u32, _: u32) -> Option<CodingUnit> {
        let mv = |slot, frame| {
            Some(SpatialTranslation {
                slot,
                source: ReferenceSource::Coded(FrameId(frame)),
                poc: 1,
                dx_16: 0,
                dy_16: 0,
            })
        };
        // The first two lists select one target together. The last column
        // selects different targets. L0[1] changes binding between slices.
        let (width, slice_index, motion) = match x {
            0 => (2, 0, [mv(1, 2), mv(0, 2)]),
            2 => (4, 1, [mv(1, 3), None]),
            6 => (1, 0, [mv(2, 2), mv(1, 3)]),
            _ => return None,
        };
        let rect = BlockRect {
            x,
            y: 0,
            width,
            height: 6,
        };
        Some(CodingUnit {
            rect,
            coded_rect: BlockRect {
                x: (x + 2) / 4 * 4,
                y: 0,
                width: 4,
                height: 8,
            },
            ctu: GEOMETRY.crop,
            ctu_address: 0,
            slice_index,
            unit_id: SubUnitId(1 + slice_index as u32),
            mode: CodingMode::Inter,
            skip: true,
            merge: true,
            cu_act_enabled_flag: false,
            mts_idx: 0,
            qp_y: 0,
            slice_qp_y: 0,
            intra_mode: None,
            qt_depth: 0,
            mtt_depth: 0,
            motion: SpatialMotion::Translational(motion),
        })
    }

    #[test]
    fn vvc_pinned_slots_keep_generated_and_unverified_selection_distinct() {
        let mut refs = picture();
        refs.slices[0].generated = Box::new([GeneratedReference {
            list: 0,
            slot: 0,
            poc: 1,
        }]);
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 0,
        };
        let second = ReferenceSlot { list: 1, ..slot };
        let generated = SpatialTranslation {
            slot: 0,
            source: ReferenceSource::Generated { poc: 1 },
            poc: 1,
            dx_16: 0,
            dy_16: 0,
        };
        let probe = |vectors| {
            ReferenceProbe(Probe::CodingUnit {
                slice: 0,
                unit: SubUnitId(1),
                vectors,
            })
        };
        let measured = probe(Some([Some(generated), None]));
        assert_eq!(measured.preferred(&refs), None);
        assert_eq!(
            measured.observation(&refs, slot),
            Some(SlotObservation::Spatial(generated))
        );
        assert_eq!(
            measured.observation(&refs, second),
            Some(SlotObservation::Unused)
        );
        assert_eq!(
            measured.observation(&refs, ReferenceSlot { slice: 1, ..slot }),
            None
        );
        let coded = SpatialTranslation {
            source: ReferenceSource::Coded(FrameId(2)),
            dx_16: 1,
            dy_16: -3,
            ..generated
        };
        let both = probe(Some([Some(generated), Some(coded)]));
        assert_eq!(both.preferred(&refs), Some(second));
        assert_eq!(
            both.observation(&refs, second),
            Some(SlotObservation::Spatial(coded))
        );
        for unknown in [probe(None), probe(Some([Some(coded), None]))] {
            assert_eq!(unknown.preferred(&refs), None);
            assert_eq!(unknown.observation(&refs, second), None);
        }
    }

    #[test]
    fn vvc_cropped_biprediction_counts_each_slot_and_the_union_per_target() {
        let used = measure(&two_slices(), GEOMETRY, cu, |_, _| None, || false).unwrap();
        let first = used.slot(0, 0, 1).unwrap();
        assert_eq!(
            (first.used, first.total, first.used_cells, first.total_cells),
            (12, 18, 2, 4)
        );
        assert_eq!(used.slot(0, 1, 0), Some(first));
        let second = used.slot(1, 0, 1).unwrap();
        assert_eq!((second.used, second.total), (24, 24));
        for (id, samples) in [(2, 18), (3, 30)] {
            let target = used.target(FrameId(id)).unwrap();
            assert_eq!(
                (
                    target.used,
                    target.total,
                    target.used_cells,
                    target.total_cells
                ),
                (samples, 42, 4, 6)
            );
        }
    }

    #[test]
    fn vvc_subblock_cells_use_the_exact_visible_area_or_invalidate_the_measurement() {
        let mut refs = picture();
        refs.slices[0].generated = Box::new([GeneratedReference {
            list: 0,
            slot: 0,
            poc: 1,
        }]);
        let probe = |x, y| {
            if x == 6 {
                return cu(x, y);
            }
            let mut leaf = cu(0, y)?;
            leaf.motion = SpatialMotion::Subblock;
            leaf.rect.width = 6;
            leaf.coded_rect.width = 8;
            Some(leaf)
        };
        let cell = |x, y| {
            let source = cu(if x == 0 { 0 } else { 6 }, y)?;
            let SpatialMotion::Translational(mut vectors) = source.motion else {
                return None;
            };
            if x == 0 && y == 2 {
                vectors[0] = None;
            }
            Some(SpatialSubblock {
                rect: BlockRect {
                    x,
                    y,
                    width: if x == 0 { 2 } else { 4 },
                    height: if y == 0 { 2 } else { 4 },
                },
                coded_rect: SpatialSubblock::coded_rect_at(x + 2, y + 2),
                unit_id: source.unit_id,
                vectors,
            })
        };
        let measured = measure(&refs, GEOMETRY, probe, cell, || false).unwrap();
        let corner = measured.slot(0, 0, 1).unwrap();
        assert_eq!((corner.used, corner.total, corner.used_cells), (4, 42, 1));
        assert_eq!(measured.slot(0, 1, 0).unwrap().used, 12);
        assert_eq!(measured.target(FrameId(2)).unwrap().used, 42);
        assert_eq!(measured.target(FrameId(3)).unwrap().used, 30);
        let last = cell(2, 2).unwrap();
        let mut generated = last;
        let mv = generated.vectors[0].as_mut().unwrap();
        mv.slot = 0;
        mv.source = ReferenceSource::Generated { poc: 1 };
        for bad in [
            None,
            Some(generated),
            Some(SpatialSubblock {
                vectors: [None; 2],
                ..last
            }),
            Some(SpatialSubblock {
                unit_id: SubUnitId(2),
                ..last
            }),
            Some(SpatialSubblock {
                rect: last.coded_rect,
                ..last
            }),
            Some(SpatialSubblock {
                coded_rect: last.rect,
                ..last
            }),
        ] {
            let damaged = |x, y| if (x, y) == (2, 2) { bad } else { cell(x, y) };
            assert!(measure(&refs, GEOMETRY, probe, damaged, || false).is_none());
        }
    }

    #[test]
    fn vvc_incomplete_or_ambiguous_selection_never_publishes_partial_counts() {
        let mut refs = two_slices();
        refs.slices[0].generated = Box::new([GeneratedReference {
            list: 0,
            slot: 0,
            poc: 1,
        }]);
        let expected = cu(6, 0).unwrap();
        let wrong = |slot, source| {
            SpatialMotion::Translational([
                Some(SpatialTranslation {
                    slot,
                    source,
                    poc: 1,
                    dx_16: 0,
                    dy_16: 0,
                }),
                None,
            ])
        };
        for bad in [
            None,
            Some(CodingUnit {
                unit_id: SubUnitId(2),
                ..expected
            }),
            Some(CodingUnit {
                motion: SpatialMotion::Subblock,
                ..expected
            }),
            Some(CodingUnit {
                motion: SpatialMotion::Geometric,
                ..expected
            }),
            Some(CodingUnit {
                motion: SpatialMotion::NotInter,
                ..expected
            }),
            Some(CodingUnit {
                motion: SpatialMotion::Translational([None; 2]),
                ..expected
            }),
            Some(CodingUnit {
                motion: wrong(0, ReferenceSource::Generated { poc: 1 }),
                ..expected
            }),
            Some(CodingUnit {
                motion: wrong(1, ReferenceSource::Coded(FrameId(3))),
                ..expected
            }),
        ] {
            let probe = |x, y| if (x, y) == (6, 2) { bad } else { cu(x, y) };
            assert!(measure(&refs, GEOMETRY, probe, |_, _| None, || false).is_none());
        }
        let stop = std::cell::Cell::new(false);
        assert!(
            measure(
                &refs,
                GEOMETRY,
                |x, y| {
                    stop.set(x == 6);
                    cu(x, y)
                },
                |_, _| None,
                || stop.get()
            )
            .is_none()
        );
    }
}
