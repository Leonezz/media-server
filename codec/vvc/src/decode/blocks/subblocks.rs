//! H.266 V4 §8.5.5. The prediction flags can vary within one SbTMVP CU.
//! Retain the original spatial field after reconstruction, independently
//! of the collocated field and of any following sample refinements.
use oxideav_h266::inter::MotionField;

use super::{
    BlockMap, BlockMapError, Builder, CELL, CodingUnit, InterMotion, Result, SpatialField,
    Translation, capture::translations, reserve,
};
use crate::output::VvcSliceReferences;

impl BlockMap {
    /// Spatial MvLX for the coded luma 4×4 cell containing (x, y), only for
    /// [InterMotion::Subblock]. An empty list entry means that list was not
    /// selected at this position. A generated reference retains its POC.
    pub fn subblock_at(&self, x: u32, y: u32) -> Option<[Option<Translation>; 2]> {
        let field = self
            .address(x, y)?
            .checked_sub(self.index.addresses.len())?;
        Some(self.index.fields.get(field)?.vectors)
    }
}

impl Builder {
    pub(super) fn record<R: Copy>(
        &mut self,
        cu: CodingUnit,
        field: &MotionField,
        refs: &VvcSliceReferences<R>,
    ) -> Result<()> {
        self.push(cu)?;
        if cu.motion != InterMotion::Subblock {
            return Ok(());
        }
        let rect = cu.rect;
        let index = &mut self.index;
        let cells = index.addresses.len();
        let unit = (index.units.len() - 1) as u32;
        // The original PU and its active lists own all these cells, including
        // projections reconstructed through smaller temporary dispatches.
        for y in (rect.y..rect.y + rect.height).step_by(CELL as usize) {
            for x in (rect.x..rect.x + rect.width).step_by(CELL as usize) {
                let mv = field.get_at_luma(x as i32, y as i32);
                if !mv.available || !mv.mode_inter || !(mv.pred_flag_l0 || mv.pred_flag_l1) {
                    return Err(BlockMapError::Inconsistent);
                }
                let observed = SpatialField {
                    unit,
                    vectors: translations(mv, refs)?,
                };
                // Reuse consecutive identical fields inside this CU only.
                // No grid downsampling or inference from neighbouring cells.
                if index.fields.last() != Some(&observed) {
                    let free = self.budget.saturating_sub(index.retained_bytes());
                    let end = index.fields.len() + 1;
                    reserve(&mut index.fields, end, cells, free)?;
                    index.fields.push(observed);
                }
                let cell = (y / CELL) as usize * index.stride + (x / CELL) as usize;
                index.addresses[cell] = (cells + index.fields.len() - 1) as u32;
            }
        }
        Ok(())
    }
}
