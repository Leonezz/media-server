//! Bind decoder observations to the producer's own tile groups and pre-refresh
//! reference list. An SEF releases that picture without supplying new blocks.
use analyzer_core::SubUnitId;
use analyzer_playback::{
    Av2Blocks, BlockError, BlockProbe, CodingRegion,
    model::{
        Av2Block, Av2BlockReference, Av2Prediction, Av2Translation, BlockRect, PictureGeometry,
    },
    reconstruction::Component,
};
use codec_av2::{
    assembly::Av2CodedFrame,
    decode::{
        Picture,
        block_map::{self as native, BlockMapError},
    },
    frame::Av2FrameSources,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

use super::{MAX_BLOCK_BYTES, Record};
use crate::blocks::{visible_rect, visible_square};
use crate::errors::VideoIssue;

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct CaptureError(BlockMapError);

impl Diagnostic for CaptureError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self.0 {
            BlockMapError::Unsupported => reason!("av2.blocks.unsupported"),
            BlockMapError::BudgetExceeded => reason!("av2.blocks.budget"),
            BlockMapError::Inconsistent => reason!("av2.blocks.inconsistent"),
        })
    }
}

pub(super) fn capture(
    input: &Record<'_>,
    frame: &Av2CodedFrame,
    selected: Option<&[usize]>,
    picture: &Picture,
    blocks: Result<native::BlockMap, BlockMapError>,
) -> Result<Observation, BlockError> {
    blocks
        .and_then(|map| Observation::bind(input, frame, selected, picture, map))
        .map_err(|error| {
            let message = match error {
                BlockMapError::Unsupported => "No coding blocks for this AV2 producer",
                BlockMapError::BudgetExceeded => "AV2 block map exceeds its memory budget",
                BlockMapError::Inconsistent => {
                    "AV2 coding blocks disagree with the indexed picture"
                }
            };
            BlockError::new(
                input.assembly.record,
                "av2.blocks",
                message,
                CaptureError(error),
            )
        })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Observation {
    map: native::BlockMap,
    crop: BlockRect,
    tiles: Box<[SubUnitId]>,
    sources: Box<[Option<SubUnitId>]>,
}

#[derive(Clone, Copy)]
pub(super) enum Av2Plan {
    Translation(Av2Translation, native::SamplePlan),
    Affine(native::AffinePlan),
}

impl Observation {
    fn bind(
        input: &Record<'_>,
        frame: &Av2CodedFrame,
        selected: Option<&[usize]>,
        picture: &Picture,
        map: native::BlockMap,
    ) -> Result<Self, BlockMapError> {
        use BlockMapError::{BudgetExceeded, Inconsistent};
        let (x, y, width, height) = picture.visible_rect();
        let crop = BlockRect {
            x,
            y,
            width,
            height,
        };
        if map.sb_size == 0
            || x.checked_add(width).is_none_or(|end| end > map.coded_width)
            || y.checked_add(height)
                .is_none_or(|end| end > map.coded_height)
        {
            return Err(Inconsistent);
        }
        let count = usize::from(frame.tile_grid().ok_or(Inconsistent)?.tile_count());
        let range = &input.assembly.coded;
        let producer = SubUnitId(u32::try_from(range.start).map_err(|_| Inconsistent)?);
        let slots = frame.info().reference_slots().unwrap_or_default();
        let sources = match input.index.av2_sources(producer) {
            Some(Av2FrameSources::References(s)) if s.len() == slots.len() => s.as_slice(),
            None if slots.is_empty() => &[],
            _ => return Err(Inconsistent),
        };
        // Both counts are constrained by the AV2 tile and reference limits.
        if map.retained_bytes()
            + count * size_of::<SubUnitId>()
            + size_of_val(sources)
            + size_of::<Self>()
            > MAX_BLOCK_BYTES
        {
            return Err(BudgetExceeded);
        }

        // The backend can join several OBUs. Use the original TU indices,
        // including gaps for interleaved metadata or padding.
        let groups = &frame.info().tile_groups;
        if groups.len() != frame.continuations().len() + 1 {
            return Err(Inconsistent);
        }
        let indices = std::iter::once(frame.obu_range().start)
            .chain(frame.continuations().iter().map(|&(i, _)| i));
        let mut tiles = Vec::with_capacity(count);
        for (group, index) in groups.iter().zip(indices) {
            // Both the first tile group and continuation indices are in
            // the extracted TU. Map each separately to the original carrier.
            let index = match selected {
                Some(indices) => *indices.get(index).ok_or(Inconsistent)?,
                None => index,
            };
            let physical = input
                .assembly
                .group
                .start
                .checked_add(index)
                .ok_or(Inconsistent)?;
            if !range.contains(&physical)
                || usize::from(group.tg_start) != tiles.len()
                || group.tg_start > group.tg_end
                || usize::from(group.tg_end) >= count
            {
                return Err(Inconsistent);
            }
            let obu = SubUnitId(u32::try_from(physical).map_err(|_| Inconsistent)?);
            tiles.resize(usize::from(group.tg_end) + 1, obu);
        }
        if tiles.len() != count {
            return Err(Inconsistent);
        }
        for block in map.blocks() {
            if block.tile as usize >= count {
                return Err(Inconsistent);
            }
            for r in block.references.iter().flatten() {
                let i = usize::from(r.ref_idx);
                if slots.get(i) != Some(&r.slot) || sources[i].is_none() {
                    return Err(Inconsistent);
                }
            }
        }
        Ok(Self {
            map,
            crop,
            tiles: tiles.into_boxed_slice(),
            sources: sources.into(),
        })
    }

    /// A graph edge describes a selected reference of the coded picture,
    /// including leaves entirely outside the display window. Neither the
    /// presence of a translation nor a non-zero displacement is required.
    pub(super) fn selected_sources(
        &self,
        tip: Option<[SubUnitId; 2]>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<SubUnitId>, VideoIssue> {
        use native::Prediction::*;
        let mut selected = Vec::new();
        let mut select = |source| {
            if !selected.contains(&source) {
                selected.push(source);
            }
        };
        for chunk in self.map.blocks().chunks(256) {
            if stop() {
                return Err(VideoIssue::Cancelled);
            }
            for block in chunk {
                match (block.prediction, block.references) {
                    (Intra | Palette | IntraBlockCopy, [None, None]) => continue,
                    (Inter | Warp, [Some(_), _])
                    | (InterIntra | BruCopy, [Some(_), None])
                    | (Masked | Refined, [Some(_), Some(_)]) => {}
                    // TIP is a derived reference. Its pair is used only when
                    // at least one block actually predicts from it.
                    (Tip, [None, None]) => {
                        for source in tip.ok_or("Unresolved AV2 TIP prediction sources")? {
                            select(source);
                        }
                        continue;
                    }
                    _ => return Err("Inconsistent AV2 block reference selection".into()),
                }
                for r in block.references.into_iter().flatten() {
                    // bind checked the local index and its pre-refresh slot.
                    let source = self.sources[usize::from(r.ref_idx)]
                        .ok_or("Missing AV2 prediction source")?;
                    select(source);
                }
            }
        }
        Ok(selected)
    }

    /// Bind each observed kernel to its original list entry. The kernel
    /// order returned by a mixed query need not be the reference order.
    pub(super) fn sample_at(
        &self,
        component: Component,
        (x, y): (u32, u32),
    ) -> Option<(Av2Block, Av2Plan, Option<Av2Plan>)> {
        use Av2Plan::{Affine, Translation};
        let plane = component as usize;
        let translation = |block: &Av2Block, index: usize, plan: native::SamplePlan| {
            let r = block.references[index]?;
            if r.scaled != plan.scaled_grid().is_some() {
                return None;
            }
            Some(Translation(r.translation?, plan))
        };
        if let Some((leaf, plan)) = self.map.sample_at(plane, x, y) {
            let block = self.project(leaf)?;
            return Some((block, translation(&block, 0, plan)?, None));
        }
        if let Some((leaf, plan)) = self.map.affine_at(plane, x, y) {
            return Some((self.project(leaf)?, Affine(plan), None));
        }
        if let Some((leaf, [a, b])) = self.map.compound_at(plane, x, y) {
            let block = self.project(leaf)?;
            return Some((
                block,
                translation(&block, 0, a)?,
                Some(translation(&block, 1, b)?),
            ));
        }
        if let Some((leaf, [a, b])) = self.map.compound_affine_at(plane, x, y) {
            return Some((self.project(leaf)?, Affine(a), Some(Affine(b))));
        }
        let (leaf, trans, warp) = self.map.mixed_affine_at(plane, x, y)?;
        let block = self.project(leaf)?;
        match (trans.ref_list()?, warp.ref_list()?) {
            (0, 1) => Some((block, translation(&block, 0, trans)?, Some(Affine(warp)))),
            (1, 0) => Some((block, Affine(warp), Some(translation(&block, 1, trans)?))),
            _ => None,
        }
    }

    fn project(&self, block: &native::Block) -> Option<Av2Block> {
        let coded_rect = BlockRect {
            x: block.x,
            y: block.y,
            width: block.width,
            height: block.height,
        };
        let rect = visible_rect(coded_rect, self.crop)?;
        let mut references = [None; 2];
        for (dst, src) in references.iter_mut().zip(block.references) {
            if let Some(r) = src {
                *dst = Some(Av2BlockReference {
                    ref_idx: r.ref_idx,
                    slot: r.slot,
                    source: self.sources[usize::from(r.ref_idx)]?,
                    scaled: r.scaled,
                    translation: r.translation.map(|mv| Av2Translation {
                        dx_8: mv.dx_8,
                        dy_8: mv.dy_8,
                    }),
                });
            }
        }
        let prediction = match block.prediction {
            native::Prediction::Intra => Av2Prediction::Intra,
            native::Prediction::Palette => Av2Prediction::Palette,
            native::Prediction::IntraBlockCopy => Av2Prediction::IntraBlockCopy,
            native::Prediction::Inter => Av2Prediction::Inter,
            native::Prediction::InterIntra => Av2Prediction::InterIntra,
            native::Prediction::Warp => Av2Prediction::Warp,
            native::Prediction::Refined => Av2Prediction::Refined,
            native::Prediction::Masked => Av2Prediction::Masked,
            native::Prediction::Tip => Av2Prediction::Tip,
            native::Prediction::BruCopy => Av2Prediction::BruCopy,
        };
        Some(Av2Block {
            rect,
            coded_rect,
            superblock: visible_square(self.crop, block.x, block.y, self.map.sb_size),
            tile: block.tile,
            unit_id: self.tiles[block.tile as usize],
            segment_id: block.segment_id,
            q_index: block.q_index,
            skip_mode: block.skip_mode,
            skip_txfm: block.skip_txfm,
            prediction,
            intra_mode: block.intra_mode,
            inter_mode: block.inter_mode,
            references,
        })
    }
}

impl Av2Blocks for Observation {
    fn at(&self, x: u32, y: u32) -> Option<Av2Block> {
        if x >= self.crop.width || y >= self.crop.height {
            return None;
        }
        self.project(self.map.at(x + self.crop.x, y + self.crop.y)?)
    }

    fn visible(&self) -> Box<dyn Iterator<Item = Av2Block> + '_> {
        Box::new(
            self.map
                .blocks()
                .iter()
                .filter_map(|block| self.project(block)),
        )
    }
}

impl BlockProbe for Observation {
    fn picture_geometry(&self) -> PictureGeometry {
        PictureGeometry {
            coded_width: self.map.coded_width,
            coded_height: self.map.coded_height,
            crop: self.crop,
        }
    }

    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        let block = self.at(x, y)?;
        let size = self.map.sb_size;
        let stride = self.map.coded_width.div_ceil(size);
        Some(CodingRegion {
            label: "SB",
            index: (block.coded_rect.y / size) * stride + block.coded_rect.x / size,
            rect: block.superblock,
            unit: Some(block.unit_id),
        })
    }

    fn av2_blocks(&self) -> Option<&dyn Av2Blocks> {
        Some(self)
    }

    fn same_map(&self, other: &dyn BlockProbe) -> bool {
        (other as &dyn std::any::Any).downcast_ref::<Self>() == Some(self)
    }
}
