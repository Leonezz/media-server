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

// The backend builds at most two Option<u32> lookup grids. Each axis
// spans at least ten 4x4 cells (one CTU and at least eight samples).
// For w,h >= 10, the masks including up to three narrow ISP edges
// cost 4*(w+h+3) <= w*h bytes. See deblocking::column_limits.
const _: () = {
    let record = size_of::<DeblockCu>() + size_of::<DeblockMvCell>() + size_of::<TreeType>();
    let lookups = 2 * size_of::<Option<u32>>() + 1;
    assert!(record >= ColumnLimits::INTER_CELLS * (size_of::<DeblockMvCell>() + lookups));
    assert!(record >= ColumnLimits::INTRA_CELLS * lookups);
};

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

// §§8.4.5.1 and 8.8.3.3. The exclusion lists affect leading
// edges only. Expose internal ISP edges solely in their own pass.
// For an already filtered column the crossing edge still needs
// the actual width of the adjacent P-side luma transform block.
fn vertical_luma(mut cu: DeblockCu, completed: u32) -> Result<DeblockCu> {
    let Some(split) = cu.tb_split else {
        return Ok(cu);
    };
    if !cu.intra || !split.luma_only || !matches!(split.n_bounds, 1 | 3) {
        return Err(DecodeError::InconsistentPicture);
    }
    if !split.vertical {
        cu.tb_split = None;
    } else if cu.x < completed {
        cu.tb_split = None;
        if cu.x + cu.w == completed {
            let last = split.bounds[usize::from(split.n_bounds - 1)];
            if last == 0 || last >= cu.w {
                return Err(DecodeError::InconsistentPicture);
            }
            cu.x += last;
            cu.w -= last;
            cu.tu_y_coded = split.y_coded[usize::from(split.n_bounds)];
        }
    }
    Ok(cu)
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
        if join == 0 || !join.is_multiple_of(CELL) || !width.is_multiple_of(CELL) {
            return Err(DecodeError::InconsistentPicture);
        }
        let last = end == self.width;
        let n = records.trees.len();
        let isp = records.cus.iter().any(|cu| cu.tb_split.is_some());
        let completed = if origin == 0 { 0 } else { join };
        let luma_len = records
            .trees
            .iter()
            .filter(|&&t| t != TreeType::DualTreeChroma)
            .count();
        let chroma_len = if isp || records.trees.iter().any(|&t| t != TreeType::SingleTree) {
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
            // Only validated ISP can still have interior edges here.
            if cu.x < origin
                || cu.x + cu.w > end
                || cu.y + cu.h > self.height
                || (!window.limits.motion && !cu.intra)
                || cu.tu64.is_some()
                || (tree == TreeType::DualTreeChroma && cu.tb_split.is_some())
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
                luma.push(vertical_luma(cu, completed)?);
            }
            if tree != TreeType::DualTreeLuma
                && let Some(grid) = &mut chroma
            {
                grid.push(DeblockCu {
                    tb_split: None,
                    ..cu
                });
            }
        }
        // §8.8.3.5 settles every intra edge before considering motion.
        // The projection above checked each CU, including chroma leaves.
        let grid = if window.limits.motion {
            let field = records
                .trees
                .iter()
                .zip(&records.motion)
                .filter_map(|(&tree, &cell)| (tree != TreeType::DualTreeChroma).then_some(cell));
            Some(motion_grid(
                (width / CELL) as usize,
                (self.height / CELL) as usize,
                luma.iter().zip(field),
            )?)
        } else {
            None
        };
        // The exposed P-side transform may be narrower than one
        // 4x4 cell. Its leading edge also belongs to the completed
        // column. Keep the original chroma blocks on their own grid.
        let horizontal = if last && isp { width } else { join };
        let narrow = if isp { completed.min(CELL - 1) } else { 0 };
        let mut columns = Vec::with_capacity((horizontal / CELL + narrow) as usize);
        columns.extend((0..completed).step_by(CELL as usize));
        columns.extend(completed - narrow..completed);
        let prefix = columns.len();
        columns.extend((completed..horizontal).step_by(CELL as usize));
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
            grid.as_ref(),
            &columns[..prefix],
            if last && !isp { &[] } else { &rows },
        );
        if !last || isp {
            // Horizontal filtering needs every original CU, including
            // the full width of a P-side vertical ISP block. The right
            // column waits for the next vertical boundary unless last.
            if isp {
                let source = records
                    .cus
                    .iter()
                    .zip(&records.trees)
                    .filter_map(|(cu, &tree)| (tree != TreeType::DualTreeChroma).then_some(cu));
                for (dst, &cu) in luma.iter_mut().zip(source) {
                    if cu.tb_split.is_some() {
                        *dst = DeblockCu {
                            x: cu.x - origin,
                            tb_split: cu.tb_split.filter(|s| !s.vertical),
                            ..cu
                        };
                    }
                }
            }
            let left = |cus: &[DeblockCu]| cus.partition_point(|cu| cu.x < horizontal);
            apply_excluding(
                walker,
                scratch,
                &luma[..left(&luma)],
                chroma.as_deref().map(|cus| &cus[..left(cus)]),
                grid.as_ref(),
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
