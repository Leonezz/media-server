//! §8.8.3.1. Once column N has been reconstructed, vertical filtering
//! can finish N−1, including the shared boundary. Later vertical edges
//! cannot reach back into N−1. Its horizontal pass is then independent:
//! every sample it reads and writes lies in the same column.
use oxideav_h266::leaf_cu::InterTu;

use super::{
    super::TileEdges, CELL, CtuWalker, DeblockCu, DeblockMvCell, DecodeError, PictureBuffer,
    ProjectedTiles, Result, TreeType, apply_excluding, motion_grid,
};
use crate::decode::{Rect, deblocking::ColumnLimits};

// The backend builds at most two Option<u32> lookup grids. One row
// and one column mask need at most one extra byte per 4x4 cell for
// these windows (both dimensions >= 32). See deblocking::column_limits.
const _: () = assert!(
    size_of::<DeblockCu>() + size_of::<DeblockMvCell>() + size_of::<TreeType>()
        >= 4 * (size_of::<DeblockMvCell>() + 2 * size_of::<Option<u32>>() + 1)
);

pub(super) struct Window {
    pub(super) limits: ColumnLimits,
    origin: u32,
}

impl ProjectedTiles {
    // §§8.8.3.3–5. Directional exclusions act on leading edges only.
    // An intra transform boundary has bS 2 with the adjacent TB sizes
    // on both sides. Use the validated TU records as filter geometry,
    // retaining CU quantizers, component flags and per-TU joint mode.
    // The original prediction, motion and observation keep CU geometry.
    pub(super) fn push_intra_transforms(
        &mut self,
        tree: TreeType,
        cu: DeblockCu,
        tus: &[InterTu],
    ) -> Result<()> {
        let Some(window) = &self.columns else {
            return Err(DecodeError::InconsistentPicture);
        };
        if !cu.intra || cu.tu64.is_none_or(|map| map.tile() != 32) || tus.is_empty() {
            return Err(DecodeError::InconsistentPicture);
        }
        if tus.len() > window.limits.raw.saturating_sub(self.cus.len()) {
            return Err(DecodeError::Limit);
        }
        // Layout::derive checked these exact rectangles against the
        // implicit transform tree before producing the per-TB map.
        for tu in tus {
            self.push(
                tree,
                DeblockCu {
                    x: cu.x + tu.x,
                    y: cu.y + tu.y,
                    w: tu.w,
                    h: tu.h,
                    tu_y_coded: tu.tu_y_coded,
                    tu_cb_coded: tu.tu_cb_coded,
                    tu_cr_coded: tu.tu_cr_coded,
                    tu_c_res_mode: tu.tu_c_res_mode,
                    tu64: None,
                    ..cu
                },
            );
        }
        Ok(())
    }
}

impl TileEdges {
    pub(in crate::decode::blocks) fn start_columns(&mut self, limits: ColumnLimits) {
        // The directional projection is mandatory here, including
        // all-skip pictures. Release the zero-bS fallback's edge lists
        // before allocating its replacement.
        self.left = Vec::new();
        self.above = Vec::new();
        self.needs_filter = true;
        self.projected = ProjectedTiles {
            cus: Vec::with_capacity(limits.raw),
            trees: Vec::with_capacity(limits.raw),
            motion: Vec::with_capacity(limits.raw),
            failed: None,
            columns: Some(Window { limits, origin: 0 }),
        };
    }

    pub(in crate::decode::blocks) fn filter_column(
        &mut self,
        walker: &CtuWalker<'_, '_>,
        rect: Rect,
        scratch: &mut PictureBuffer,
        frame: &mut PictureBuffer,
    ) -> Result<()> {
        let records = &mut self.projected;
        if let Some(error) = records.failed.take() {
            return Err(error);
        }
        let window = records
            .columns
            .as_mut()
            .ok_or(DecodeError::InconsistentPicture)?;
        let end = rect.x + rect.width;
        if rect.y != 0
            || rect.height != self.height
            || end > self.width
            || records.cus.len() != records.trees.len()
            || records.cus.len() != records.motion.len()
        {
            return Err(DecodeError::InconsistentPicture);
        }
        // The first column still needs the left edge of the next one.
        if rect.x == 0 {
            return Ok(());
        }
        let origin = window.origin;
        let join = rect
            .x
            .checked_sub(origin)
            .ok_or(DecodeError::InconsistentPicture)?;
        let width = end - origin;
        let last = end == self.width;
        let n = records.trees.len();
        let luma_len = records
            .trees
            .iter()
            .filter(|&&t| t != TreeType::DualTreeChroma)
            .count();
        let chroma_len = if records.trees.iter().any(|&t| t != TreeType::SingleTree) {
            records
                .trees
                .iter()
                .filter(|&&t| t != TreeType::DualTreeLuma)
                .count()
        } else {
            0
        };
        if luma_len + chroma_len > window.limits.projected {
            return Err(DecodeError::Limit);
        }
        let mut luma = Vec::with_capacity(luma_len);
        let mut chroma = (chroma_len > 0).then(|| Vec::with_capacity(chroma_len));
        let mut rows = vec![0; (self.height / CELL) as usize];
        for (&cu, &tree) in records.cus.iter().zip(&records.trees) {
            // Exclusion lists only disable CU boundaries. Never use them
            // for a projection with an interior transform or subblock edge.
            if cu.x < origin
                || cu.x + cu.w > end
                || cu.y + cu.h > self.height
                || cu.tu64.is_some()
                || cu.tb_split.is_some()
                || cu.num_sb.is_some()
            {
                return Err(DecodeError::InconsistentPicture);
            }
            let cu = DeblockCu {
                x: cu.x - origin,
                ..cu
            };
            rows[(cu.y / CELL) as usize] = cu.y;
            if tree != TreeType::DualTreeChroma {
                luma.push(cu);
            }
            if tree != TreeType::DualTreeLuma
                && let Some(grid) = &mut chroma
            {
                grid.push(cu);
            }
        }
        let field = records
            .trees
            .iter()
            .zip(&records.motion)
            .filter_map(|(&tree, &cell)| (tree != TreeType::DualTreeChroma).then_some(cell));
        let grid = motion_grid(
            (width / CELL) as usize,
            (self.height / CELL) as usize,
            luma.iter().zip(field),
        )?;
        let columns: Vec<_> = (0..join).step_by(CELL as usize).collect();
        rows.retain(|&y| y != 0);

        // Region decoding has already copied its native planes out of
        // scratch. Reuse that allocation and stride with the two columns
        // at x=0, so the backend grids scale with the window only.
        copy_columns(frame, scratch, origin, 0, width)?;
        scratch.luma.width = width as usize;
        scratch.cb.width = (width as usize / 2).min(frame.cb.width);
        scratch.cr.width = (width as usize / 2).min(frame.cr.width);
        apply_excluding(
            walker,
            scratch,
            &luma,
            chroma.as_deref(),
            &grid,
            if origin == 0 { &[] } else { &columns },
            if last { &[] } else { &rows },
        );
        if !last {
            // Finish horizontal edges only in the left column. The
            // right column must wait for the next vertical boundary.
            let left = |cus: &[DeblockCu]| cus.partition_point(|cu| cu.x < join);
            apply_excluding(
                walker,
                scratch,
                &luma[..left(&luma)],
                chroma.as_deref().map(|cus| &cus[..left(cus)]),
                &grid,
                &columns,
                &[],
            );
        }
        scratch.luma.width = frame.luma.width;
        scratch.cb.width = frame.cb.width;
        scratch.cr.width = frame.cr.width;
        copy_columns(scratch, frame, 0, origin, width)?;

        let release = if last {
            n
        } else {
            records.cus.partition_point(|cu| cu.x < rect.x)
        };
        records.cus.drain(..release);
        records.trees.drain(..release);
        records.motion.drain(..release);
        window.origin = rect.x;
        if last {
            records.columns = None;
        }
        Ok(())
    }
}

// The only admitted formats are monochrome and 4:2:0. The backend
// allocates unused half-resolution chroma planes for monochrome too.
fn copy_columns(
    src: &PictureBuffer,
    dst: &mut PictureBuffer,
    from: u32,
    to: u32,
    width: u32,
) -> Result<()> {
    for (a, b, scale) in [
        (&src.luma, &mut dst.luma, 1),
        (&src.cb, &mut dst.cb, 2),
        (&src.cr, &mut dst.cr, 2),
    ] {
        let from = (from / scale) as usize;
        let to = (to / scale) as usize;
        let width = (width / scale) as usize;
        if a.height != b.height || from + width > a.width || to + width > b.width {
            return Err(DecodeError::InconsistentPicture);
        }
        for y in 0..a.height {
            let x = y * a.stride + from;
            let dest = y * b.stride + to;
            b.samples[dest..dest + width].copy_from_slice(&a.samples[x..x + width]);
        }
    }
    Ok(())
}
