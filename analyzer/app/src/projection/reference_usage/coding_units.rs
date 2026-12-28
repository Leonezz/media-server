//! Coverage describes the predicting luma area selecting each slot. A
//! spatial vector cannot identify the final sample footprint after refinement.
use analyzer_playback::{
    DecodedVideoFrame,
    model::{BlockRect, CodingMode, CodingUnit, SpatialMotion, SpatialSubblock},
};

use super::{PictureGeometry, PictureReferences, ReferenceSource, ReferenceUsage};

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

fn selected(
    picture: &PictureReferences,
    cu: CodingUnit,
    subblock: impl FnOnce() -> Option<SpatialSubblock>,
) -> Option<[Option<usize>; 2]> {
    let slice = picture.slices.get(cu.slice_index)?;
    if cu.unit_id != slice.sub_unit_id {
        return None;
    }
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
    let mut slots = [None; 2];
    for (list, vector) in motion.into_iter().enumerate() {
        let Some(mv) = vector else { continue };
        let slot = usize::from(mv.slot);
        // The decoder checked the actual POC when binding this CU.
        // A generated picture has no physical edge to publish.
        if !matches!(mv.source, ReferenceSource::Coded(_)) || slice.source(list, slot)? != mv.source
        {
            return None;
        }
        slots[list] = Some(slot);
    }
    (slots != [None; 2]).then_some(slots)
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
            qp_y: 0,
            slice_qp_y: 0,
            intra_mode: None,
            qt_depth: 0,
            mtt_depth: 0,
            motion: SpatialMotion::Translational(motion),
        })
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
