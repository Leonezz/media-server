//! §§8.8.3.1, 8.8.3.6. Each slice covers a full-width strip in one
//! tile. Its vertical edges have no dependency outside that strip. A
//! horizontal seam uses the Q-side slice's offsets, with P samples that
//! have already passed the preceding slice's vertical and horizontal
//! filters. Keep just the adjacent transform records across this seam.
use super::{
    super::TileEdges, CELL, CtuWalker, DeblockCu, DeblockMvCell, DecodeError, PictureBuffer,
    Records, Result, TreeType, apply_excluding, motion_grid,
};
use crate::decode::Rect;

impl TileEdges {
    pub(in crate::decode::blocks) fn filter_strip(
        &mut self,
        walker: &CtuWalker<'_, '_>,
        rect: Rect,
        frame: &mut PictureBuffer,
    ) -> Result<()> {
        let Records {
            mut luma,
            chroma,
            motion,
        } = std::mem::take(&mut self.projected).records(true)?;
        let bottom = rect.y + rect.height;
        let cb = chroma.as_deref();
        if rect.x != 0
            || rect.width != self.width
            || bottom > self.height
            || luma.is_empty()
            || luma.iter().chain(cb.unwrap_or_default()).any(|cu| {
                cu.x + cu.w > self.width
                    || cu.y + cu.h > bottom
                    || (cu.y < rect.y && cu.y + cu.h != rect.y)
                    || cu.tu64.is_some()
                    || cu.num_sb.is_some()
                    || cu
                        .tb_split
                        .is_some_and(|t| !cu.intra || !t.luma_only || !matches!(t.n_bounds, 1 | 3))
            })
        {
            return Err(DecodeError::InconsistentPicture);
        }
        if !walker.slice_header().sh_deblocking_filter_disabled_flag {
            let w = self.width.div_ceil(CELL) as usize;
            let h = self.height.div_ceil(CELL) as usize;
            let grid = motion_grid(w, h, luma.iter().zip(motion.iter().copied()))?;
            let previous = luma.partition_point(|cu| cu.y < rect.y);
            if previous == luma.len() || (previous == 0) != (rect.y == 0) {
                return Err(DecodeError::InconsistentPicture);
            }
            // Exclusion lists mask leading edges only. Present each
            // internal ISP edge once, in its own direction.
            let mut vertical = luma[previous..].to_vec();
            for cu in &mut vertical {
                cu.tb_split = cu.tb_split.filter(|s| s.vertical);
            }
            let current_chroma = cb.map(|cc| &cc[cc.partition_point(|cu| cu.y < rect.y)..]);
            let rows = (rect.y..bottom).step_by(CELL as usize).collect::<Vec<_>>();
            apply_excluding(
                walker,
                frame,
                &vertical,
                current_chroma,
                Some(&grid),
                &[],
                &rows,
            );
            drop(vertical);
            for cu in &mut luma {
                cu.tb_split = cu.tb_split.filter(|s| !s.vertical);
            }
            let columns = (0..self.width).step_by(CELL as usize).collect::<Vec<_>>();
            let mut skip = luma[..previous]
                .iter()
                .chain(cb.unwrap_or_default().iter().take_while(|cu| cu.y < rect.y))
                .map(|cu| cu.y)
                .collect::<Vec<_>>();
            skip.sort_unstable();
            skip.dedup();
            apply_excluding(walker, frame, &luma, cb, Some(&grid), &columns, &skip);
        }
        if bottom == self.height {
            return Ok(());
        }
        let border = |cu: &&DeblockCu| cu.y + cu.h == bottom;
        // Chroma retains the original geometry even with split luma.
        let next = &mut self.projected;
        for cu in cb.unwrap_or(&luma).iter().filter(border) {
            next.push(
                TreeType::DualTreeChroma,
                DeblockCu {
                    tb_split: None,
                    ..*cu
                },
            );
            next.motion.push(DeblockMvCell::default());
        }
        for (mut cu, mv) in luma.into_iter().zip(motion).filter(|(cu, _)| border(&cu)) {
            if let Some(split) = cu.tb_split.take().filter(|t| !t.vertical) {
                let index = usize::from(split.n_bounds);
                let last = split.bounds[index - 1];
                if last == 0 || last >= cu.h {
                    return Err(DecodeError::InconsistentPicture);
                }
                cu.y += last;
                cu.h -= last;
                cu.tu_y_coded = split.y_coded[index];
            }
            next.push(TreeType::DualTreeLuma, cu);
            next.motion.push(mv);
        }
        Ok(())
    }
}
