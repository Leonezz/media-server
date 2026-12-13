//! Direct prediction use in one decoded picture. Keep candidate order in
//! the session index and keep these measurements with the decoded preview.

use std::collections::BTreeMap;

use analyzer_core::{
    FrameId, PictureReferences,
    model::{Prediction, PredictionCell},
};

/// Area in visible luma samples of the predicting picture. The same sample
/// can contribute to both lists, but only once to a given reference picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferenceCoverage {
    pub used: u64,
    pub total: u64,
}

#[derive(Debug)]
struct SlotUsage {
    frame: FrameId,
    used: u64,
}

#[derive(Debug)]
struct SliceUsage {
    total: u64,
    slots: [Vec<Option<SlotUsage>>; 2],
}

#[derive(Debug)]
pub struct ReferenceUsage {
    slices: Vec<SliceUsage>,
    targets: BTreeMap<FrameId, u64>,
    total: u64,
}

impl ReferenceUsage {
    /// Run once on the decode worker. Only publish complete measurements.
    /// A hole in a list keeps its slot and is harmless unless actually selected.
    pub fn analyze(
        picture: &PictureReferences,
        width: u32,
        height: u32,
        mut probe: impl FnMut(u32, u32) -> Option<PredictionCell>,
        cancelled: impl Fn() -> bool,
    ) -> Option<Self> {
        if width == 0 || height == 0 || picture.skipped_rasl() || cancelled() {
            return None;
        }
        let mut targets = BTreeMap::new();
        let mut slices = picture
            .slices
            .iter()
            .map(|slice| SliceUsage {
                total: 0,
                slots: slice.lists.each_ref().map(|list| {
                    list.iter()
                        .map(|id| {
                            id.map(|frame| {
                                targets.insert(frame, 0);
                                SlotUsage { frame, used: 0 }
                            })
                        })
                        .collect()
                }),
            })
            .collect::<Vec<_>>();
        if targets.is_empty() {
            // No slots to measure (including IDR). Avoid visiting the grid.
            return None;
        }

        // Step by the clipped extent. A conformance window may start in the
        // middle of a 4×4 cell, so a fixed step from (0, 0) misses the far edge.
        let mut y = 0;
        while y < height {
            if cancelled() {
                return None;
            }
            let mut x = 0;
            let mut row_height = 0;
            while x < width {
                let PredictionCell {
                    cell,
                    slice_index,
                    mode,
                    motion,
                } = probe(x, y)?;
                if x == 0 {
                    row_height = cell.height;
                }
                if cell.x != x
                    || cell.y != y
                    || cell.height != row_height
                    || cell.width == 0
                    || cell.height == 0
                    || cell.width > width - x
                    || cell.height > height - y
                    || matches!(mode, Prediction::Intra | Prediction::Pcm)
                        != motion.iter().all(Option::is_none)
                {
                    return None;
                }
                let area = u64::from(cell.width) * u64::from(cell.height);
                let slice = slices.get_mut(slice_index)?;
                slice.total += area;
                let mut previous = None;
                for (list, mv) in motion.into_iter().enumerate() {
                    let Some(mv) = mv else { continue };
                    let slot = slice.slots[list]
                        .get_mut(usize::from(mv.ref_idx))?
                        .as_mut()?;
                    slot.used += area;
                    if previous != Some(slot.frame) {
                        *targets.get_mut(&slot.frame)? += area;
                        previous = Some(slot.frame);
                    }
                }
                x += cell.width;
            }
            y += row_height;
        }
        Some(Self {
            slices,
            targets,
            total: u64::from(width) * u64::from(height),
        })
    }

    /// One active L0/L1 slot, relative to the selected slice's visible area.
    pub fn slot(&self, slice: usize, list: usize, index: usize) -> Option<ReferenceCoverage> {
        let slice = self.slices.get(slice)?;
        let used = slice.slots.get(list)?.get(index)?.as_ref()?.used;
        (slice.total > 0).then_some(ReferenceCoverage {
            used,
            total: slice.total,
        })
    }

    /// Union over all slices and both lists, relative to the whole picture.
    pub fn target(&self, id: FrameId) -> Option<ReferenceCoverage> {
        Some(ReferenceCoverage {
            used: *self.targets.get(&id)?,
            total: self.total,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{
        PictureDetails, SliceKind, SliceReferences, SubUnitId,
        model::{BlockRect, MotionVector},
    };

    fn picture() -> PictureReferences {
        PictureReferences {
            poc: 2,
            details: PictureDetails::Avc {
                frame_num: 1,
                prediction_poc: 2,
            },
            is_reference: false,
            slices: vec![SliceReferences {
                sub_unit_id: SubUnitId(1),
                slice_type: SliceKind::B,
                dependent: false,
                lists: [
                    vec![None, Some(FrameId(2)), Some(FrameId(2))],
                    vec![Some(FrameId(2)), Some(FrameId(3))],
                ],
            }],
        }
    }

    fn probe(x: u32, y: u32) -> Option<PredictionCell> {
        // Coded origin (2, 2). Visible columns are 2, 4, 1 samples wide.
        let mv = |ref_idx| {
            Some(MotionVector {
                dx: 0,
                dy: 0,
                ref_idx,
            })
        };
        Some(PredictionCell {
            cell: BlockRect {
                x,
                y,
                width: match x {
                    0 => 2,
                    2 => 4,
                    6 => 1,
                    _ => return None,
                },
                height: if y == 0 { 2 } else { 4 },
            },
            slice_index: 0,
            mode: if x == 2 {
                Prediction::Intra
            } else {
                Prediction::Skip
            },
            motion: match x {
                0 => [mv(1), mv(0)],
                6 => [mv(2), mv(1)],
                _ => [None; 2],
            },
        })
    }

    #[test]
    fn cropped_cells_count_each_slot_but_deduplicate_targets_per_sample() {
        let usage = ReferenceUsage::analyze(&picture(), 7, 6, probe, || false).unwrap();
        let coverage = |used| Some(ReferenceCoverage { used, total: 42 });
        assert_eq!(usage.slot(0, 0, 0), None);
        assert_eq!(usage.slot(0, 0, 1), coverage(12));
        assert_eq!(usage.slot(0, 0, 2), coverage(6));
        assert_eq!(usage.slot(0, 1, 0), coverage(12));
        assert_eq!(usage.slot(0, 1, 1), coverage(6));
        assert_eq!(usage.target(FrameId(2)), coverage(18));
        assert_eq!(usage.target(FrameId(3)), coverage(6));
        assert_eq!(usage.target(FrameId(4)), None);
    }

    #[test]
    fn the_same_slot_resolves_against_its_own_slice() {
        let mut picture = picture();
        let mut second = picture.slices[0].clone();
        second.sub_unit_id = SubUnitId(2);
        second.lists[0][1] = Some(FrameId(4));
        picture.slices.push(second);
        let split = |x, y| {
            let mut cell = probe(x, y)?;
            if x == 6 {
                cell.slice_index = 1;
                cell.motion[0].as_mut()?.ref_idx = 1;
            }
            Some(cell)
        };
        let usage = ReferenceUsage::analyze(&picture, 7, 6, split, || false).unwrap();
        let area = |used, total| Some(ReferenceCoverage { used, total });
        assert_eq!(usage.slot(0, 0, 1), area(12, 36));
        assert_eq!(usage.slot(1, 0, 1), area(6, 6));
        assert_eq!(usage.target(FrameId(2)), area(12, 42));
        assert_eq!(usage.target(FrameId(4)), area(6, 42));
        let clipped = ReferenceUsage::analyze(&picture, 6, 6, split, || false).unwrap();
        assert_eq!(clipped.slot(1, 0, 1), None);
    }

    #[test]
    fn incomplete_or_cancelled_measurements_never_report_zero_use() {
        for (x, y) in [(6, 2), (0, 0)] {
            let missing = |a, b| if (a, b) == (x, y) { None } else { probe(a, b) };
            assert!(ReferenceUsage::analyze(&picture(), 7, 6, missing, || false).is_none());
        }
        for invalid in [None, Some(0), Some(3)] {
            let unresolved = |x, y| {
                let mut value = probe(x, y)?;
                value.motion = [
                    invalid.map(|ref_idx| MotionVector {
                        dx: 0,
                        dy: 0,
                        ref_idx,
                    }),
                    None,
                ];
                Some(value)
            };
            assert!(ReferenceUsage::analyze(&picture(), 7, 6, unresolved, || false).is_none());
        }
        let stopped = std::cell::Cell::new(false);
        let partial = ReferenceUsage::analyze(
            &picture(),
            7,
            6,
            |x, y| {
                assert_eq!(y, 0);
                stopped.set(true);
                probe(x, y)
            },
            || stopped.get(),
        );
        assert!(partial.is_none());
    }
}
