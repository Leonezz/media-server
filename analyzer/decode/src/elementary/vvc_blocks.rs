//! Bind VVC luma leaves to the selected producer's physical slices. Spatial
//! MvLX is retained in its native precision, independently of pixel tracing.
use analyzer_core::{AnalysisSession, FrameId, ReferenceSource, SliceReferences};
use analyzer_playback::{
    BlockError, BlockMap, BlockProbe, CodingRegion, CodingUnits,
    model::{
        BlockRect, CodingMode, CodingUnit, PictureGeometry, SpatialMotion, SpatialSubblock,
        SpatialTranslation,
    },
};
use codec_vvc::{
    decode::{self as vvc, BlockMapError, InterMotion, Mode},
    output::VvcReferenceSource,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::blocks::visible_rect as visible;

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct CaptureError(BlockMapError);

impl Diagnostic for CaptureError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self.0 {
            BlockMapError::Disabled => reason!("vvc.blocks.disabled"),
            BlockMapError::Unsupported(_) => reason!("vvc.blocks.unsupported"),
            BlockMapError::BudgetExceeded => reason!("vvc.blocks.budget"),
            BlockMapError::Inconsistent => reason!("vvc.blocks.inconsistent"),
        })
    }
}

pub(super) fn capture(
    session: &AnalysisSession,
    id: FrameId,
    picture: &vvc::Picture,
) -> Result<BlockMap, BlockError> {
    Observation::bind(session, id, picture)
        .map(BlockMap::new)
        .map_err(|error| {
            let message = match error {
                BlockMapError::Disabled => "Coding unit capture disabled",
                BlockMapError::Unsupported(feature) => feature,
                BlockMapError::BudgetExceeded => "Coding unit map exceeds its memory budget",
                BlockMapError::Inconsistent => "Coding units disagree with the indexed picture",
            };
            BlockError::new(id, "vvc.coding_units", message, CaptureError(error))
        })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Observation {
    map: vvc::BlockMap,
    slices: Box<[SliceReferences]>,
}

pub(super) struct Prediction {
    pub unit: analyzer_core::SubUnitId,
    pub inputs: [Option<(vvc::UniPrediction, FrameId)>; 2],
}

fn area(r: vvc::Rect) -> BlockRect {
    BlockRect {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

impl Observation {
    /// Bind to the same slice list and POC checked while capturing this CU.
    pub(super) fn prediction_at(
        &self,
        plane: vvc::UniPlane,
        (x, y): (u32, u32),
    ) -> Option<Prediction> {
        let lists = self.map.prediction_at(plane, x, y)?;
        let slice = self
            .slices
            .get(lists.iter().flatten().next()?.slice_index)?;
        let mut inputs = [None; 2];
        for prediction in lists.into_iter().flatten() {
            let reference = slice
                .source(prediction.list, usize::from(prediction.motion.ref_idx))?
                .frame_id()?;
            inputs[prediction.list] = Some((prediction, reference));
        }
        Some(Prediction {
            unit: slice.sub_unit_id,
            inputs,
        })
    }

    fn bind(
        session: &AnalysisSession,
        id: FrameId,
        picture: &vvc::Picture,
    ) -> Result<Self, BlockMapError> {
        let map = picture.block_map()?;
        let refs = session
            .picture_references(id)
            .ok_or(BlockMapError::Inconsistent)?;
        let track = session
            .frame(id)
            .ok_or(BlockMapError::Inconsistent)?
            .track_id;
        if (map.crop.width, map.crop.height) != picture.size()
            || refs.poc != i64::from(picture.poc())
        {
            return Err(BlockMapError::Inconsistent);
        }
        // Check the list position and the exact referenced POC together. A
        // generated recovery picture never acquires a physical record here.
        for cu in map.units() {
            let slice = refs
                .slices
                .get(cu.slice_index)
                .ok_or(BlockMapError::Inconsistent)?;
            let verify = |motion: [Option<vvc::Translation>; 2]| {
                for (list, vector) in motion.into_iter().enumerate() {
                    let Some(mv) = vector else { continue };
                    let source = slice.source(list, usize::from(mv.ref_idx));
                    let bound = match (source, mv.reference) {
                        (
                            Some(ReferenceSource::Coded(frame)),
                            VvcReferenceSource::Picture { poc, .. },
                        ) => {
                            frame < id
                                && session.frame(frame).is_some_and(|f| f.track_id == track)
                                && session
                                    .picture_references(frame)
                                    .is_some_and(|r| r.poc == i64::from(poc))
                        }
                        (
                            Some(ReferenceSource::Generated { poc }),
                            VvcReferenceSource::Generated { poc: expected },
                        ) => poc == expected,
                        _ => false,
                    };
                    if !bound {
                        return Err(BlockMapError::Inconsistent);
                    }
                }
                Ok(())
            };
            match cu.motion {
                InterMotion::Translational(motion) => verify(motion)?,
                InterMotion::Subblock => {
                    let r = cu.rect;
                    for y in (r.y..r.y + r.height).step_by(SpatialSubblock::SIDE as usize) {
                        for x in (r.x..r.x + r.width).step_by(SpatialSubblock::SIDE as usize) {
                            verify(map.subblock_at(x, y).ok_or(BlockMapError::Inconsistent)?)?;
                        }
                    }
                }
                InterMotion::NotInter | InterMotion::Geometric => {}
            }
        }
        Ok(Self {
            map: map.clone(),
            slices: refs.slices.clone().into_boxed_slice(),
        })
    }

    fn vectors(
        slice: &SliceReferences,
        motion: [Option<vvc::Translation>; 2],
    ) -> Option<[Option<SpatialTranslation>; 2]> {
        let mut result = [None; 2];
        for (list, vector) in motion.into_iter().enumerate() {
            if let Some(mv) = vector {
                result[list] = Some(SpatialTranslation {
                    slot: mv.ref_idx,
                    source: slice.source(list, usize::from(mv.ref_idx))?,
                    poc: mv.reference.poc()?,
                    dx_16: mv.dx_16,
                    dy_16: mv.dy_16,
                });
            }
        }
        Some(result)
    }

    fn project(&self, cu: &vvc::CodingUnit) -> Option<CodingUnit> {
        let slice = self.slices.get(cu.slice_index)?;
        let crop = area(self.map.crop);
        let coded_rect = area(cu.rect);
        let rect = visible(coded_rect, crop)?;
        let ctu = crate::blocks::visible_square(crop, cu.rect.x, cu.rect.y, self.map.ctu_size);
        let motion = match cu.motion {
            InterMotion::NotInter => SpatialMotion::NotInter,
            InterMotion::Subblock => SpatialMotion::Subblock,
            InterMotion::Geometric => SpatialMotion::Geometric,
            InterMotion::Translational(vectors) => {
                SpatialMotion::Translational(Self::vectors(slice, vectors)?)
            }
        };
        Some(CodingUnit {
            rect,
            coded_rect,
            ctu,
            ctu_address: cu.ctu_address,
            slice_index: cu.slice_index,
            unit_id: slice.sub_unit_id,
            mode: match cu.mode {
                Mode::Intra => CodingMode::Intra,
                Mode::Inter => CodingMode::Inter,
                Mode::Ibc => CodingMode::Ibc,
                Mode::Palette => CodingMode::Palette,
            },
            skip: cu.skip,
            merge: cu.merge,
            cu_act_enabled_flag: cu.cu_act_enabled_flag,
            mts_idx: cu.mts_idx,
            qp_y: cu.qp_y,
            slice_qp_y: cu.slice_qp_y,
            intra_mode: cu.intra_mode,
            qt_depth: cu.qt_depth,
            mtt_depth: cu.mtt_depth,
            motion,
        })
    }
}

impl CodingUnits for Observation {
    fn at(&self, x: u32, y: u32) -> Option<CodingUnit> {
        let crop = self.map.crop;
        if x >= crop.width || y >= crop.height {
            return None;
        }
        self.project(self.map.at(x + crop.x, y + crop.y)?)
    }

    fn subblock_at(&self, x: u32, y: u32) -> Option<SpatialSubblock> {
        let crop = area(self.map.crop);
        if x >= crop.width || y >= crop.height {
            return None;
        }
        let (x, y) = (x + crop.x, y + crop.y);
        let motion = self.map.subblock_at(x, y)?;
        let slice = self.slices.get(self.map.at(x, y)?.slice_index)?;
        let coded_rect = SpatialSubblock::coded_rect_at(x, y);
        Some(SpatialSubblock {
            rect: visible(coded_rect, crop)?,
            coded_rect,
            unit_id: slice.sub_unit_id,
            vectors: Self::vectors(slice, motion)?,
        })
    }

    fn visible(&self) -> Box<dyn Iterator<Item = CodingUnit> + '_> {
        Box::new(self.map.units().iter().filter_map(|cu| self.project(cu)))
    }
}

impl BlockProbe for Observation {
    fn picture_geometry(&self) -> PictureGeometry {
        PictureGeometry {
            coded_width: self.map.coded_width,
            coded_height: self.map.coded_height,
            crop: area(self.map.crop),
        }
    }

    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let cu = self.at(x, y)?;
        Some(CodingRegion {
            label: "CTU",
            index: cu.ctu_address,
            rect: cu.ctu,
            unit: Some(cu.unit_id),
        })
    }

    fn coding_units(&self) -> Option<&dyn CodingUnits> {
        Some(self)
    }

    fn same_map(&self, other: &dyn BlockProbe) -> bool {
        (other as &dyn std::any::Any).downcast_ref::<Self>() == Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vvc_clips_rectangular_units_at_each_crop_edge() {
        let r = |x, y, width, height| BlockRect {
            x,
            y,
            width,
            height,
        };
        let crop = r(6, 2, 16, 11);
        assert_eq!(visible(r(0, 0, 16, 8), crop), Some(r(0, 0, 10, 6)));
        assert_eq!(visible(r(16, 8, 16, 8), crop), Some(r(10, 6, 6, 5)));
        assert_eq!(visible(r(0, 0, 6, 4), crop), None);
        assert_eq!(visible(r(6, 13, 16, 8), crop), None);
        assert_eq!(visible(r(16, 8, u32::MAX, 8), crop), None);
    }
}
