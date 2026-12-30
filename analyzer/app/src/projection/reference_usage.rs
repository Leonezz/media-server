//! Direct prediction use in one decoded picture. Keep candidate order in
//! the session index and keep these measurements with the decoded preview.

mod coding_units;
pub use coding_units::{ReferenceProbe, SlotObservation};

use std::{collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};

use analyzer_core::{
    FrameId, PictureReferences, ReferenceSource, SliceReferences,
    model::{MotionVector, PictureGeometry, Prediction, PredictionCell, SampleRows},
};
use analyzer_playback::reconstruction::Component;

/// A slot belongs to one slice. Several slots can resolve to the same frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceSlot {
    pub slice: usize,
    pub list: usize,
    pub index: usize,
}

impl ReferenceSlot {
    /// Both UIs present the current slice's L0 slots followed by L1.
    pub fn at_ordinal(
        slice: usize,
        refs: &SliceReferences,
        ordinal: usize,
    ) -> Option<(Self, ReferenceSource)> {
        let first = refs.lists[0].len();
        let list = usize::from(ordinal >= first);
        let index = if list == 0 { ordinal } else { ordinal - first };
        Some((Self { slice, list, index }, refs.source(list, index)?))
    }

    pub fn source(self, picture: &PictureReferences) -> Option<ReferenceSource> {
        picture
            .slices
            .get(self.slice)?
            .source(self.list, self.index)
    }

    pub fn target(self, picture: &PictureReferences) -> Option<FrameId> {
        self.source(picture)?.frame_id()
    }

    /// A zero vector is observed use. An absent motion map cannot certify
    /// non-use, and another slice may bind this slot to another picture.
    pub fn observed(self, cell: Option<PredictionCell>) -> Option<bool> {
        let cell = cell?;
        if self.slice != cell.slice_index {
            return None;
        }
        if cell.mode.is_intra() {
            return Some(false);
        }
        if cell.motion.iter().all(Option::is_none) {
            return None;
        }
        Some(self.motion(cell).is_some())
    }

    /// Preserve the distinction between a selectable candidate and a vector
    /// actually used here, even if another slot points at the same picture.
    pub fn motion(self, cell: PredictionCell) -> Option<MotionVector> {
        if self.slice != cell.slice_index || cell.mode.is_intra() {
            return None;
        }
        let mv = (*cell.motion.get(self.list)?)?;
        (mv.slot() == self.index).then_some(mv)
    }

    /// Prefer an actual L0 selection, then a resolved L1 selection.
    pub fn preferred(picture: &PictureReferences, cell: PredictionCell) -> Option<Self> {
        if picture.skipped_rasl() {
            return None;
        }
        cell.motion.into_iter().enumerate().find_map(|(list, mv)| {
            let slot = Self {
                slice: cell.slice_index,
                list,
                index: mv?.slot(),
            };
            slot.motion(cell)?;
            slot.target(picture)?;
            Some(slot)
        })
    }

    /// A comparison can also display a candidate when no prediction is known.
    /// Never substitute another slice's list for the one owning a locked cell.
    pub fn for_comparison(
        picture: &PictureReferences,
        selected_slice: Option<usize>,
        cell: Option<PredictionCell>,
    ) -> Option<Self> {
        if picture.skipped_rasl() {
            return None;
        }
        if let Some(used) = cell.and_then(|c| Self::preferred(picture, c)) {
            return Some(used);
        }
        let slice = cell.map(|c| c.slice_index).or(selected_slice)?;
        picture
            .slices
            .get(slice)?
            .lists
            .iter()
            .enumerate()
            .find_map(|(list, slots)| {
                let index = slots.iter().position(Option::is_some)?;
                Some(Self { slice, list, index })
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceRegion {
    Visible,
    /// Inside the coded picture but outside its display window.
    Cropped,
    /// Beyond the coded sample centers, requiring boundary extension.
    Extended,
}

/// Signed quarter-luma coordinates relative to the reference display origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferencePoint {
    pub rows: SampleRows,
    pub x_quarters: i64,
    pub y_quarters: i64,
    pub region: ReferenceRegion,
}

impl ReferencePoint {
    /// The projection stays in quarter-samples. A probe is an integer sample,
    /// so explicitly round it only when following a visible prediction.
    pub fn nearest_sample(self, width: u32, height: u32) -> Option<(u32, u32)> {
        if self.region != ReferenceRegion::Visible || width == 0 || height == 0 {
            return None;
        }
        let nearest = |quarter: i64, limit: u32| {
            let rounded = quarter.checked_add(2)?.div_euclid(4);
            Some(u32::try_from(rounded).ok()?.min(limit.checked_sub(1)?))
        };
        Some((
            nearest(self.x_quarters, width)?,
            match self.rows {
                SampleRows::Frame => nearest(self.y_quarters, height)?,
                rows => {
                    let first = rows.display_row(0)?;
                    let count = height.checked_sub(first)?.div_ceil(2);
                    let grid = self
                        .y_quarters
                        .checked_sub(i64::from(first) * 4)?
                        .div_euclid(2);
                    rows.display_row(nearest(grid, count)?)?
                }
            },
        ))
    }
}

impl fmt::Display for ReferencePoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The sum of a u32 sample coordinate and an i16 quarter-sample
        // displacement is exactly representable, including negative fractions.
        write!(
            f,
            "({}, {})",
            self.x_quarters as f64 / 4.,
            self.y_quarters as f64 / 4.
        )
    }
}

/// Project one luma sample center, preserving offscreen and fractional positions.
/// The region classifies the center only. Interpolation can read further samples.
pub fn project_reference_point(
    pixel: (u32, u32),
    mv: MotionVector,
    current: PictureGeometry,
    reference: PictureGeometry,
) -> Option<ReferencePoint> {
    let valid = |g: PictureGeometry| {
        let crop = g.crop;
        crop.width > 0
            && crop.height > 0
            && crop
                .x
                .checked_add(crop.width)
                .is_some_and(|end| end <= g.coded_width)
            && crop
                .y
                .checked_add(crop.height)
                .is_some_and(|end| end <= g.coded_height)
    };
    if !valid(current)
        || !valid(reference)
        || pixel.0 >= current.crop.width
        || pixel.1 >= current.crop.height
    {
        return None;
    }

    let [dx, dy] = mv.display_delta();
    let rows = mv.field.map_or(SampleRows::Frame, |field| field.target);
    let x = i64::from(current.crop.x + pixel.0) * 4 + i64::from(dx);
    let y = i64::from(current.crop.y + pixel.1) * 4 + i64::from(dy);
    let x_quarters = x - i64::from(reference.crop.x) * 4;
    let y_quarters = y - i64::from(reference.crop.y) * 4;
    let inside = |q: i64, size: u32| (0..=i64::from(size - 1) * 4).contains(&q);
    let vertical = |q: i64, height: u32| {
        let first = i64::from(rows.display_row(0)?);
        let last = i64::from(rows.display_row(rows.grid_row(height).checked_sub(1)?)?);
        Some((first * 4..=last * 4).contains(&q))
    };
    let region = if !inside(x, reference.coded_width) || !vertical(y, reference.coded_height)? {
        ReferenceRegion::Extended
    } else if !inside(x_quarters, reference.crop.width)
        || !vertical(y_quarters, reference.crop.height)?
    {
        ReferenceRegion::Cropped
    } else {
        ReferenceRegion::Visible
    };
    Some(ReferencePoint {
        rows,
        x_quarters,
        y_quarters,
        region,
    })
}

/// The denominator is measured on the prediction grid. Joint coding
/// contributes once per visible luma location. Independent coding has one
/// grid per plane, even when their coordinates and references coincide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceSamples {
    Luma,
    ColourPlane(u8),
    AllColourPlanes,
}

/// Coverage in the predicting picture.
/// Count a cropped 4×4 cell once, even when only part of it is visible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReferenceCoverage {
    pub samples: ReferenceSamples,
    pub used: u64,
    pub total: u64,
    pub used_cells: u64,
    pub total_cells: u64,
}

#[derive(Debug, Default, Clone, Copy)]
struct VisibleArea {
    samples: u64,
    cells: u64,
}

impl VisibleArea {
    fn add_cell(&mut self, samples: u64) {
        self.samples += samples;
        self.cells += 1;
    }

    fn coverage(self, total: Self, samples: ReferenceSamples) -> ReferenceCoverage {
        ReferenceCoverage {
            samples,
            used: self.samples,
            total: total.samples,
            used_cells: self.cells,
            total_cells: total.cells,
        }
    }
}

#[derive(Debug)]
struct SlotUsage {
    frame: FrameId,
    used: VisibleArea,
}

#[derive(Debug)]
struct SliceUsage {
    colour_plane_id: Option<u8>,
    total: VisibleArea,
    slots: [Vec<Option<SlotUsage>>; 2],
}

/// Whole-picture counts across the prediction grids. A cell with two lists
/// counts once. Displacement and reference use are independent facts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PredictionStats {
    pub cells: u64,
    pub intra: u64,
    pub inter: u64,
    pub skip: u64,
    pub direct: u64,
    pub pcm: u64,
    pub palette: u64,
    pub l0_only: u64,
    pub l1_only: u64,
    pub both: u64,
    pub displaced: u64,
}

impl PredictionStats {
    pub fn referenced(self) -> u64 {
        self.l0_only + self.l1_only + self.both
    }

    fn observe(&mut self, mode: Prediction, motion: [Option<MotionVector>; 2]) {
        self.cells += 1;
        match mode {
            Prediction::Intra => self.intra += 1,
            Prediction::Inter => self.inter += 1,
            Prediction::Skip => self.skip += 1,
            Prediction::Direct => self.direct += 1,
            Prediction::Pcm => self.pcm += 1,
            Prediction::Palette => self.palette += 1,
        }
        match motion {
            [Some(_), Some(_)] => self.both += 1,
            [Some(_), None] => self.l0_only += 1,
            [None, Some(_)] => self.l1_only += 1,
            [None, None] => {}
        }
        if motion
            .into_iter()
            .flatten()
            .any(|mv| mv.display_delta() != [0; 2])
        {
            self.displaced += 1;
        }
    }
}

#[derive(Debug)]
pub struct ReferenceUsage {
    slices: Vec<SliceUsage>,
    targets: BTreeMap<FrameId, VisibleArea>,
    total: VisibleArea,
}

fn visit_prediction_plane(
    width: u32,
    height: u32,
    mut probe: impl FnMut(u32, u32) -> Option<PredictionCell>,
    mut visit: impl FnMut(PredictionCell, u64),
) -> Option<()> {
    // Walk clipped columns. Adjacent columns can switch between frame
    // and field coding on the same scanline. Visit both interleaved
    // cells exactly once before advancing past their shared extent.
    let mut x = 0;
    while x < width {
        let mut y = 0;
        let mut column = 0;
        let mut pending = None;
        while y < height {
            let site = probe(x, y)?;
            let n = site.sample_height()?;
            let PredictionCell {
                rows,
                cell,
                mode,
                motion,
                ..
            } = site;
            if y == 0 {
                column = cell.width;
            }
            if cell.x != x
                || cell.y != y
                || cell.width != column
                || column > width - x
                || cell.height > height - y
                || mode.is_intra() != motion.iter().all(Option::is_none)
            {
                return None;
            }
            match (rows, pending) {
                (SampleRows::Frame, None) => y += cell.height,
                (SampleRows::TopField, None) => {
                    pending = Some(cell.height);
                    y += 1;
                }
                (SampleRows::BottomField, Some(span)) if span == cell.height => {
                    pending = None;
                    y += cell.height;
                }
                _ => return None,
            }
            let area = u64::from(n) * u64::from(column);
            visit(site, area);
        }
        if pending.is_some() {
            return None;
        }
        x += column;
    }
    Some(())
}

impl ReferenceUsage {
    /// Run once on the decode worker. Only publish complete measurements.
    /// A hole in a list keeps its slot and is harmless unless actually selected.
    pub fn analyze(
        picture: &PictureReferences,
        width: u32,
        height: u32,
        probe: impl FnMut(Component, u32, u32) -> Option<PredictionCell>,
        cancelled: impl Fn() -> bool,
    ) -> Option<Self> {
        if !picture
            .slices
            .iter()
            .any(|s| s.lists.iter().any(|l| !l.is_empty()))
        {
            return None;
        }
        Self::measure(Some(picture), width, height, probe, cancelled)?.1
    }

    /// Reuse the same grid walk to describe motion even when an intra
    /// picture has no list, or reference targets could not be resolved.
    pub fn measure(
        picture: Option<&PictureReferences>,
        width: u32,
        height: u32,
        mut probe: impl FnMut(Component, u32, u32) -> Option<PredictionCell>,
        cancelled: impl Fn() -> bool,
    ) -> Option<(PredictionStats, Option<Self>)> {
        if width == 0
            || height == 0
            || picture.is_some_and(PictureReferences::skipped_rasl)
            || cancelled()
        {
            return None;
        }
        let mut usage = picture
            .map(Self::for_picture)
            .filter(|u| !u.targets.is_empty());
        let mut stats = PredictionStats::default();

        // A joint grid contributes each visible cell once. With independent
        // colour planes each component has its own slices, field parities
        // and reference decisions, including at identical coordinates.
        let separate =
            picture.is_some_and(|p| p.slices.iter().any(|s| s.colour_plane_id.is_some()));
        let components: &[Component] = if separate {
            &Component::ALL
        } else {
            &[Component::Y]
        };
        for &component in components {
            visit_prediction_plane(
                width,
                height,
                |x, y| {
                    if cancelled() {
                        return None;
                    }
                    let site = probe(component, x, y)?;
                    if separate
                        && picture?.slices.get(site.slice_index)?.colour_plane_id
                            != Some(component as u8)
                    {
                        return None;
                    }
                    Some(site)
                },
                |site, area| {
                    stats.observe(site.mode, site.motion);
                    if let Some(refs) = &mut usage
                        && refs
                            .observe(
                                site.slice_index,
                                site.motion.map(|m| m.map(MotionVector::slot)),
                                area,
                            )
                            .is_none()
                    {
                        // Keep complete grid counts but publish no partial slots.
                        usage = None;
                    }
                },
            )?;
        }
        (!cancelled()).then_some((stats, usage))
    }

    fn for_picture(picture: &PictureReferences) -> Self {
        let mut targets = BTreeMap::new();
        let slices = picture
            .slices
            .iter()
            .map(|slice| SliceUsage {
                colour_plane_id: slice.colour_plane_id,
                total: VisibleArea::default(),
                slots: slice.lists.each_ref().map(|list| {
                    list.iter()
                        .map(|id| {
                            id.map(|frame| {
                                targets.insert(frame, VisibleArea::default());
                                SlotUsage {
                                    frame,
                                    used: VisibleArea::default(),
                                }
                            })
                        })
                        .collect()
                }),
            })
            .collect();
        Self {
            slices,
            targets,
            total: VisibleArea::default(),
        }
    }

    fn observe(&mut self, slice: usize, slots: [Option<usize>; 2], area: u64) -> Option<()> {
        let slice = self.slices.get_mut(slice)?;
        self.total.add_cell(area);
        slice.total.add_cell(area);
        let mut previous = None;
        for (list, index) in slots.into_iter().enumerate() {
            let Some(index) = index else { continue };
            let slot = slice.slots[list].get_mut(index)?.as_mut()?;
            slot.used.add_cell(area);
            if previous != Some(slot.frame) {
                self.targets.get_mut(&slot.frame)?.add_cell(area);
                previous = Some(slot.frame);
            }
        }
        Some(())
    }

    /// One active L0/L1 slot, relative to the selected slice's visible area.
    pub fn slot(&self, slice: usize, list: usize, index: usize) -> Option<ReferenceCoverage> {
        let slice = self.slices.get(slice)?;
        let used = slice.slots.get(list)?.get(index)?.as_ref()?.used;
        let samples = slice
            .colour_plane_id
            .map_or(ReferenceSamples::Luma, ReferenceSamples::ColourPlane);
        (slice.total.samples > 0).then(|| used.coverage(slice.total, samples))
    }

    /// Union over all slices and both lists, relative to the whole picture.
    pub fn target(&self, id: FrameId) -> Option<ReferenceCoverage> {
        let samples = if self.slices.first()?.colour_plane_id.is_some() {
            ReferenceSamples::AllColourPlanes
        } else {
            ReferenceSamples::Luma
        };
        Some(self.targets.get(&id)?.coverage(self.total, samples))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{PictureDetails, SliceKind, SubUnitId, model::BlockRect};

    pub(super) fn picture() -> PictureReferences {
        PictureReferences {
            color: None,
            dpb: Default::default(),
            poc: 2,
            details: PictureDetails::FrameNumber {
                frame_num: 1,
                prediction_poc: 2,
            },
            is_reference: false,
            slices: vec![SliceReferences {
                field: None,
                sub_unit_id: SubUnitId(1),
                slice_type: SliceKind::B,
                colour_plane_id: None,
                dependent: false,
                generated: Box::default(),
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
                field: None,
                dx: 0,
                dy: 0,
                ref_idx,
            })
        };
        Some(PredictionCell {
            rows: Default::default(),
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
    fn generated_slots_keep_their_list_positions_but_have_no_comparison_target() {
        use analyzer_core::GeneratedReference;

        let mut picture = picture();
        let refs = &mut picture.slices[0];
        refs.lists = [vec![None, Some(FrameId(2))], vec![None, None]];
        refs.generated = Box::new([
            GeneratedReference {
                list: 0,
                slot: 0,
                poc: -2,
            },
            GeneratedReference {
                list: 1,
                slot: 0,
                poc: 3,
            },
        ]);
        for (ordinal, expected) in [
            ReferenceSource::Generated { poc: -2 },
            ReferenceSource::Coded(FrameId(2)),
            ReferenceSource::Generated { poc: 3 },
            ReferenceSource::Missing,
        ]
        .into_iter()
        .enumerate()
        {
            let (slot, source) = ReferenceSlot::at_ordinal(0, &picture.slices[0], ordinal).unwrap();
            assert_eq!((slot.list, slot.index), (ordinal / 2, ordinal % 2));
            assert_eq!(source, expected);
            assert_eq!(slot.source(&picture), Some(expected));
            assert_eq!(slot.target(&picture), expected.frame_id());
        }
        assert!(ReferenceSlot::at_ordinal(0, &picture.slices[0], 4).is_none());
        let choose = |p: &PictureReferences| ReferenceSlot::for_comparison(p, Some(0), None);
        assert_eq!(
            choose(&picture),
            Some(ReferenceSlot {
                slice: 0,
                list: 0,
                index: 1
            })
        );
        picture.slices[0].lists[0][1] = None;
        assert_eq!(choose(&picture), None);
    }

    #[test]
    fn pairing_defaults_to_actual_motion_then_a_resolved_candidate_in_the_owning_slice() {
        let mut picture = picture();
        let choose = |p: &PictureReferences, cell| ReferenceSlot::for_comparison(p, Some(0), cell);
        let first = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 1,
        };
        assert_eq!(choose(&picture, None), Some(first));
        assert_eq!(choose(&picture, probe(2, 0)), Some(first));
        assert_eq!(
            choose(&picture, probe(6, 0)),
            Some(ReferenceSlot { index: 2, ..first })
        );
        let mut cell = probe(0, 0).unwrap();
        cell.slice_index = 1;
        assert_eq!(choose(&picture, Some(cell)), None);
        picture.slices.push(picture.slices[0].clone());
        picture.slices[1].lists[0].clear();
        assert_eq!(
            choose(&picture, Some(cell)),
            Some(ReferenceSlot {
                slice: 1,
                list: 1,
                index: 0
            })
        );
    }

    #[test]
    fn only_the_selected_slice_and_slot_supply_the_motion() {
        let mut picture = picture();
        let cell = probe(0, 0).unwrap();
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 1,
        };
        let other = ReferenceSlot {
            list: 1,
            index: 0,
            ..slot
        };
        let duplicate = ReferenceSlot { index: 2, ..slot };
        assert_eq!(ReferenceSlot::preferred(&picture, cell), Some(slot));
        assert_eq!(slot.motion(cell), cell.motion[0]);
        assert_eq!(other.motion(cell), cell.motion[1]);
        assert_eq!(duplicate.target(&picture), Some(FrameId(2)));
        assert_eq!(duplicate.motion(cell), None);
        assert_eq!(ReferenceSlot { list: 1, ..slot }.motion(cell), None);
        assert_eq!(ReferenceSlot { slice: 1, ..slot }.motion(cell), None);
        assert_eq!(ReferenceSlot { list: 2, ..slot }.target(&picture), None);
        assert_eq!(
            ReferenceSlot::preferred(&picture, probe(2, 0).unwrap()),
            None
        );

        picture.slices[0].lists[0][1] = None;
        assert_eq!(ReferenceSlot::preferred(&picture, cell), Some(other));
        picture.slices[0].lists[1].clear();
        assert_eq!(ReferenceSlot::preferred(&picture, cell), None);
    }

    const FULL: PictureGeometry = PictureGeometry {
        crop: BlockRect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        },
        coded_width: 64,
        coded_height: 64,
    };

    #[test]
    fn mixed_rows_count_each_sample_once_and_follow_the_selected_field() {
        use SampleRows::*;
        use analyzer_core::model::FieldReference;
        let cell = |x, y| {
            let rows = match x {
                0 => Frame,
                4 if y == 0 => TopField,
                4 if y == 1 => BottomField,
                _ => return None,
            };
            let field = (rows != Frame).then_some(FieldReference {
                slot: 1,
                source: rows,
                target: if rows == TopField {
                    BottomField
                } else {
                    TopField
                },
            });
            Some(PredictionCell {
                rows,
                cell: BlockRect {
                    x,
                    y,
                    width: 4,
                    height: if rows == Frame { 4 } else { 7 },
                },
                slice_index: 0,
                mode: Prediction::Inter,
                motion: [
                    Some(MotionVector {
                        ref_idx: if field.is_some() { 3 } else { 2 },
                        dx: 0,
                        dy: 0,
                        field,
                    }),
                    None,
                ],
            })
        };
        let (stats, usage) =
            ReferenceUsage::measure(Some(&picture()), 8, 8, |_, x, y| cell(x, y), || false)
                .unwrap();
        let usage = usage.unwrap();
        assert_eq!((stats.cells, stats.displaced), (4, 2));
        assert_eq!(usage.slot(0, 0, 1).unwrap().used, 32);
        assert_eq!(usage.target(FrameId(2)).unwrap().used, 64);
        assert_eq!(usage.target(FrameId(2)).unwrap().total, 64);
        assert!(
            ReferenceUsage::measure(
                None,
                8,
                8,
                |_, x, y| { if x == 4 && y == 1 { None } else { cell(x, y) } },
                || false
            )
            .is_none()
        );
        let p = cell(4, 0).unwrap();
        let slot = ReferenceSlot::preferred(&picture(), p).unwrap();
        assert_eq!(slot.index, 1);
        let mut mv = slot.motion(p).unwrap();
        // Half a field row from the first bottom-field sample.
        mv.dy = 2;
        let projected = project_reference_point((4, 0), mv, FULL, FULL).unwrap();
        assert_eq!(projected.y_quarters, 8);
        assert_eq!(projected.nearest_sample(64, 64), Some((4, 3)));
        mv.dy = -1;
        assert_eq!(
            project_reference_point((4, 0), mv, FULL, FULL)
                .unwrap()
                .region,
            ReferenceRegion::Extended
        );
    }

    #[test]
    fn projection_uses_both_crop_origins_and_preserves_quarter_samples() {
        let motion = MotionVector {
            field: None,
            dx: -16,
            dy: -8,
            ref_idx: 0,
        };
        let point = project_reference_point((32, 32), motion, FULL, FULL).unwrap();
        assert_eq!(point.region, ReferenceRegion::Visible);
        assert_eq!(point.to_string(), "(28, 30)");

        let current = PictureGeometry {
            crop: BlockRect {
                x: 2,
                y: 4,
                width: 60,
                height: 58,
            },
            ..FULL
        };
        let reference = PictureGeometry {
            crop: BlockRect {
                x: 4,
                y: 2,
                width: 58,
                height: 60,
            },
            ..FULL
        };
        let motion = MotionVector {
            field: None,
            dx: -1,
            dy: -2,
            ref_idx: 0,
        };
        let point = project_reference_point((2, 30), motion, current, reference).unwrap();
        assert_eq!((point.x_quarters, point.y_quarters), (-1, 126));
        assert_eq!(point.to_string(), "(-0.25, 31.5)");
        assert_eq!(point.region, ReferenceRegion::Cropped);
        let point = project_reference_point((3, 30), motion, current, reference).unwrap();
        assert_eq!(point.region, ReferenceRegion::Visible);
        assert_eq!(point.to_string(), "(0.75, 31.5)");
    }

    #[test]
    fn projection_distinguishes_extended_samples_from_invalid_inputs() {
        let mv = MotionVector {
            field: None,
            dx: 0,
            dy: 0,
            ref_idx: 0,
        };
        let edge = project_reference_point((63, 63), mv, FULL, FULL).unwrap();
        assert_eq!(edge.region, ReferenceRegion::Visible);
        for (pixel, dx, label) in [((63, 0), 1, "(63.25, 0)"), ((0, 0), -1, "(-0.25, 0)")] {
            let point =
                project_reference_point(pixel, MotionVector { dx, ..mv }, FULL, FULL).unwrap();
            assert_eq!(point.region, ReferenceRegion::Extended);
            assert_eq!(point.to_string(), label);
        }
        assert_eq!(project_reference_point((64, 0), mv, FULL, FULL), None);
        for crop in [
            BlockRect {
                x: u32::MAX,
                ..FULL.crop
            },
            BlockRect {
                height: 0,
                ..FULL.crop
            },
            BlockRect { y: 1, ..FULL.crop },
        ] {
            let invalid = PictureGeometry { crop, ..FULL };
            assert_eq!(project_reference_point((0, 0), mv, FULL, invalid), None);
            assert_eq!(project_reference_point((0, 0), mv, invalid, FULL), None);
        }
    }

    #[test]
    fn no_list_zero_displacement_and_moving_biprediction_are_distinct() {
        let (still, usage) =
            ReferenceUsage::measure(Some(&picture()), 7, 6, |_, x, y| probe(x, y), || false)
                .unwrap();
        assert!(usage.is_some());
        assert_eq!(
            (still.cells, still.intra, still.skip, still.both),
            (6, 2, 4, 4)
        );
        assert_eq!((still.referenced(), still.displaced), (4, 0));
        let (moving, usage) = ReferenceUsage::measure(
            None,
            7,
            6,
            |_, x, y| {
                let mut cell = probe(x, y)?;
                for mv in cell.motion.iter_mut().flatten() {
                    mv.dx = -1;
                }
                Some(cell)
            },
            || false,
        )
        .unwrap();
        assert!(usage.is_none());
        assert_eq!(moving.displaced, 4);
        assert!(ReferenceUsage::measure(None, 7, 6, |_, _, _| None, || false).is_none());
    }

    #[test]
    fn cropped_cells_count_each_slot_but_deduplicate_targets_per_sample() {
        let usage =
            ReferenceUsage::analyze(&picture(), 7, 6, |_, x, y| probe(x, y), || false).unwrap();
        let coverage = |used, used_cells| {
            Some(ReferenceCoverage {
                samples: ReferenceSamples::Luma,
                used,
                total: 42,
                used_cells,
                total_cells: 6,
            })
        };
        assert_eq!(usage.slot(0, 0, 0), None);
        assert_eq!(usage.slot(0, 0, 1), coverage(12, 2));
        assert_eq!(usage.slot(0, 0, 2), coverage(6, 2));
        assert_eq!(usage.slot(0, 1, 0), coverage(12, 2));
        assert_eq!(usage.slot(0, 1, 1), coverage(6, 2));
        assert_eq!(usage.target(FrameId(2)), coverage(18, 4));
        assert_eq!(usage.target(FrameId(3)), coverage(6, 2));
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
        let usage =
            ReferenceUsage::analyze(&picture, 7, 6, |_, x, y| split(x, y), || false).unwrap();
        let area = |used, total, total_cells| {
            Some(ReferenceCoverage {
                samples: ReferenceSamples::Luma,
                used,
                total,
                used_cells: 2,
                total_cells,
            })
        };
        assert_eq!(usage.slot(0, 0, 1), area(12, 36, 4));
        assert_eq!(usage.slot(1, 0, 1), area(6, 6, 2));
        assert_eq!(usage.target(FrameId(2)), area(12, 42, 6));
        assert_eq!(usage.target(FrameId(4)), area(6, 42, 6));
        let clipped =
            ReferenceUsage::analyze(&picture, 6, 6, |_, x, y| split(x, y), || false).unwrap();
        assert_eq!(clipped.slot(1, 0, 1), None);
    }

    #[test]
    fn incomplete_or_cancelled_measurements_never_report_zero_use() {
        for (x, y) in [(6, 2), (0, 0)] {
            let missing = |_, a, b| if (a, b) == (x, y) { None } else { probe(a, b) };
            assert!(ReferenceUsage::analyze(&picture(), 7, 6, missing, || false).is_none());
        }
        for invalid in [None, Some(0), Some(3)] {
            let unresolved = |_, x, y| {
                let mut value = probe(x, y)?;
                value.motion = [
                    invalid.map(|ref_idx| MotionVector {
                        field: None,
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
            |_, x, y| {
                assert_eq!(y, 0);
                stopped.set(true);
                probe(x, y)
            },
            || stopped.get(),
        );
        assert!(partial.is_none());
    }

    #[test]
    fn independent_coverage_includes_a_target_only_used_by_the_last_plane() {
        let mut picture = picture();
        let mut base = picture.slices.pop().unwrap();
        base.lists = [vec![Some(FrameId(9))], vec![]];
        picture.slices = (0..3)
            .map(|id| {
                let mut s = base.clone();
                s.colour_plane_id = Some(id);
                s
            })
            .collect();
        let cell = |component: Component, _, _| {
            let mut cell = probe(0, 0)?;
            cell.slice_index = component as usize;
            cell.motion = [None; 2];
            cell.mode = Prediction::Intra;
            if component == Component::Cr {
                cell.mode = Prediction::Inter;
                cell.motion[0] = Some(MotionVector {
                    dx: 4,
                    dy: 0,
                    ref_idx: 0,
                    field: None,
                });
            }
            Some(cell)
        };
        let (stats, usage) = ReferenceUsage::measure(Some(&picture), 2, 2, cell, || false).unwrap();
        let usage = usage.unwrap();
        assert_eq!(stats.cells, 3);
        assert_eq!(stats.referenced(), 1);
        assert_eq!(
            usage.target(FrameId(9)).unwrap(),
            ReferenceCoverage {
                samples: ReferenceSamples::AllColourPlanes,
                used: 4,
                total: 12,
                used_cells: 1,
                total_cells: 3
            }
        );
        assert_eq!(
            usage.slot(2, 0, 0).unwrap().samples,
            ReferenceSamples::ColourPlane(2)
        );
        assert_eq!(usage.slot(2, 0, 0).unwrap().used, 4);
        assert_eq!(usage.slot(0, 0, 0).unwrap().used, 0);
        assert!(
            ReferenceUsage::analyze(&picture, 2, 2, |_, x, y| cell(Component::Y, x, y), || false)
                .is_none()
        );
    }

    #[test]
    fn projection_preserves_quarters_until_follow_and_rejects_extension() {
        let p = ReferencePoint {
            rows: SampleRows::Frame,
            x_quarters: 1085,
            y_quarters: 555,
            region: ReferenceRegion::Visible,
        };
        assert_eq!(p.to_string(), "(271.25, 138.75)");
        assert_eq!(p.nearest_sample(320, 192), Some((271, 139)));
        assert!(
            ReferencePoint {
                region: ReferenceRegion::Extended,
                ..p
            }
            .nearest_sample(320, 192)
            .is_none()
        );
        let mut cell = probe(0, 0).unwrap();
        let slot = ReferenceSlot {
            slice: cell.slice_index,
            list: 0,
            index: 1,
        };
        cell.mode = Prediction::Inter;
        cell.motion = [
            Some(MotionVector {
                field: None,
                dx: 0,
                dy: 0,
                ref_idx: 1,
            }),
            None,
        ];
        assert_eq!(slot.observed(Some(cell)), Some(true));
        assert_eq!(
            ReferenceSlot { index: 0, ..slot }.observed(Some(cell)),
            Some(false)
        );
        assert_eq!(slot.observed(None), None);
        cell.motion = [None, None];
        assert_eq!(slot.observed(Some(cell)), None);
    }
}
