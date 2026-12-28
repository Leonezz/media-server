//! §8.8.3.1. Once column N has been reconstructed, vertical filtering
//! can finish N−1, including the shared boundary. Later vertical edges
//! cannot reach back into N−1. Its horizontal pass is then independent:
//! every sample it reads and writes lies in the same column.
use std::collections::VecDeque;

use oxideav_h266::leaf_cu::InterTu;

use super::{
    super::TileEdges, CELL, CtuWalker, DeblockCu, DeblockMvCell, DeblockMvGrid, DecodeError,
    PictureBuffer, ProjectedTiles, Result, TreeType, apply_excluding, motion_grid,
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
    // At most one direction-change index per two luma cells.
    let indices = size_of::<u16>().div_ceil(2);
    assert!(record >= ColumnLimits::INTRA_CELLS * (lookups + indices));
    assert!(crate::decode::deblocking::MAX_CUS <= u16::MAX as usize + 1);
};

#[derive(Default)]
struct Components {
    luma: Vec<DeblockCu>,
    chroma: Vec<DeblockCu>,
}

// One typed allocation. Chroma grows at the front (in reverse coding
// order), luma at the back. Every ISP leaf also reserves a back slot
// for its second directional view. Never grow this buffer on demand.
#[derive(Default)]
struct Direct {
    records: VecDeque<DeblockCu>,
    chroma: usize,
    splits: usize,
}

impl Direct {
    fn push(&mut self, leaf: DeblockCu, luma: bool, chroma: bool) {
        if luma {
            self.records.push_back(leaf);
            self.splits += usize::from(leaf.tb_split.is_some());
        }
        if chroma {
            self.records.push_front(DeblockCu {
                tb_split: None,
                ..leaf
            });
            self.chroma += 1;
        }
    }

    // The previous right column becomes the next left one. Discard
    // the saved ISP views, then return the retained chroma prefix to
    // reverse order for insertion of the next column.
    fn advance(&mut self, join: u32) {
        self.records.truncate(self.records.len() - self.splits);
        let chroma = &self.records.make_contiguous()[..self.chroma];
        self.chroma -= chroma.partition_point(|cu| cu.x < join);
        self.records.retain_mut(|cu| {
            if cu.x < join {
                self.splits -= usize::from(cu.tb_split.is_some());
                return false;
            }
            cu.x -= join;
            true
        });
        self.records.make_contiguous()[..self.chroma].reverse();
    }
}

pub(super) struct Window {
    limits: ColumnLimits,
    isolated: bool,
    origin: u32,
    direct: Direct,
}

impl ProjectedTiles {
    // §§8.8.3.3–5. A transform group must fit both component budgets
    // before appending its first record. Only luma transforms carry
    // ISP. A joint block still has one unsplit chroma record.
    pub(super) fn push_column(
        &mut self,
        tree: TreeType,
        mut cu: DeblockCu,
        tus: &[InterTu],
    ) -> Result<()> {
        let window = self
            .columns
            .as_mut()
            .ok_or(DecodeError::InconsistentPicture)?;
        let count = if let Some(map) = cu.tu64 {
            if !cu.intra || !matches!(map.tile(), 32 | 64) || tus.is_empty() {
                return Err(DecodeError::InconsistentPicture);
            }
            tus.len()
        } else {
            1
        };
        let luma = tree != TreeType::DualTreeChroma;
        let chroma = tree != TreeType::DualTreeLuma;
        match window.limits {
            ColumnLimits::Intra {
                luma: y,
                chroma: c,
                isp,
                capacity,
            } => {
                if !cu.intra
                    || cu.num_sb.is_some()
                    || (cu.tb_split.is_some()
                        && (!luma
                            || isp == 0
                            || cu.tu64.is_some()
                            || u64::from(cu.w) * u64::from(cu.h) <= u64::from(CELL * CELL)))
                {
                    return Err(DecodeError::InconsistentPicture);
                }
                let direct = &window.direct;
                let slots = direct.records.len() + direct.splits;
                let per_tu =
                    usize::from(luma) + usize::from(chroma) + usize::from(cu.tb_split.is_some());
                let used_y = slots - direct.chroma;
                if count > capacity.saturating_sub(slots) / per_tu
                    || (luma
                        && count > y.saturating_sub(used_y + usize::from(cu.tb_split.is_some())))
                    || (chroma && count > c.saturating_sub(direct.chroma))
                    || (cu.tb_split.is_some() && direct.splits >= isp)
                {
                    return Err(DecodeError::Limit);
                }
                cu.x =
                    cu.x.checked_sub(window.origin)
                        .ok_or(DecodeError::InconsistentPicture)?;
            }
            ColumnLimits::Projected { raw, .. } => {
                if count > raw.saturating_sub(self.cus.len()) {
                    return Err(DecodeError::Limit);
                }
            }
        }
        let mut append = |leaf| match window.limits {
            ColumnLimits::Intra { .. } => window.direct.push(leaf, luma, chroma),
            ColumnLimits::Projected { .. } => {
                self.trees.push(tree);
                self.cus.push(leaf);
            }
        };
        if cu.tu64.is_none() {
            append(cu);
            return Ok(());
        }
        // Layout::derive checked these exact rectangles against the
        // implicit transform tree before producing the per-TB map.
        for tu in tus {
            append(DeblockCu {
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
            });
        }
        Ok(())
    }

    fn project_pair(
        &self,
        pair: Rect,
        completed: u32,
        projected: usize,
        motion: bool,
        rows: &mut [u32],
    ) -> Result<(Components, Option<DeblockMvGrid>, bool)> {
        let isp = self.cus.iter().any(|cu| cu.tb_split.is_some());
        let luma_len = self
            .trees
            .iter()
            .filter(|&&t| t != TreeType::DualTreeChroma)
            .count();
        let chroma_len = if isp || self.trees.iter().any(|&t| t != TreeType::SingleTree) {
            self.trees
                .iter()
                .filter(|&&t| t != TreeType::DualTreeLuma)
                .count()
        } else {
            0
        };
        if luma_len + chroma_len > projected {
            return Err(DecodeError::Limit);
        }
        let mut luma = Vec::with_capacity(luma_len);
        let mut chroma = Vec::with_capacity(chroma_len);
        for (&cu, &tree) in self.cus.iter().zip(&self.trees) {
            // Only validated ISP can still have interior edges here.
            if cu.x < pair.x
                || cu.x + cu.w > pair.x + pair.width
                || cu.y + cu.h > pair.height
                || (!motion && !cu.intra)
                || cu.tu64.is_some()
                || (tree == TreeType::DualTreeChroma && cu.tb_split.is_some())
                || cu.num_sb.is_some()
            {
                return Err(DecodeError::InconsistentPicture);
            }
            let cu = DeblockCu {
                x: cu.x - pair.x,
                ..cu
            };
            rows[(cu.y / CELL) as usize] = cu.y;
            if tree != TreeType::DualTreeChroma {
                luma.push(vertical_luma(cu, completed)?);
            }
            if tree != TreeType::DualTreeLuma && chroma_len > 0 {
                chroma.push(DeblockCu {
                    tb_split: None,
                    ..cu
                });
            }
        }
        // §8.8.3.5 settles every intra edge before considering motion.
        // The projection above checked each CU, including chroma leaves.
        let grid = if motion {
            let field = self
                .trees
                .iter()
                .zip(&self.motion)
                .filter_map(|(&tree, &cell)| (tree != TreeType::DualTreeChroma).then_some(cell));
            Some(motion_grid(
                (pair.width / CELL) as usize,
                (pair.height / CELL) as usize,
                luma.iter().zip(field),
            )?)
        } else {
            None
        };

        Ok((Components { luma, chroma }, grid, isp))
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

// Use only the tail slots reserved by actual ISP leaves. A u16
// index suffices even at MAX_CUS. Validate all views before swapping
// any live record. make_contiguous never allocates a second buffer.
fn direct_isp(direct: &mut Direct, completed: u32) -> Result<Vec<u16>> {
    let visible = direct.records.len();
    if visible > crate::decode::deblocking::MAX_CUS
        || direct.splits > direct.records.capacity() - visible
    {
        return Err(DecodeError::Limit);
    }
    let mut indices = Vec::with_capacity(direct.splits);
    for index in direct.chroma..visible {
        let cu = direct.records[index];
        if cu.tb_split.is_none() {
            continue;
        }
        if indices.len() == direct.splits {
            direct.records.truncate(visible);
            return Err(DecodeError::InconsistentPicture);
        }
        let view = match vertical_luma(cu, completed) {
            Ok(cu) => cu,
            Err(error) => {
                direct.records.truncate(visible);
                return Err(error);
            }
        };
        indices.push((index - direct.chroma) as u16);
        direct.records.push_back(view);
    }
    if indices.len() != direct.splits {
        direct.records.truncate(visible);
        return Err(DecodeError::InconsistentPicture);
    }
    let (active, saved) = direct.records.make_contiguous().split_at_mut(visible);
    let (chroma, luma) = active.split_at_mut(direct.chroma);
    for (&index, cu) in indices.iter().zip(saved) {
        std::mem::swap(&mut luma[usize::from(index)], cu);
    }
    chroma.reverse();
    Ok(indices)
}

fn horizontal_luma(cu: DeblockCu) -> DeblockCu {
    DeblockCu {
        tb_split: cu.tb_split.filter(|s| !s.vertical),
        ..cu
    }
}

impl TileEdges {
    pub(in crate::decode::blocks) fn start_columns(
        &mut self,
        limits: ColumnLimits,
        isolated: bool,
    ) {
        // The directional projection is mandatory here, including
        // all-skip pictures. Release the zero-bS fallback's edge lists
        // before allocating its replacement.
        self.left = Vec::new();
        self.above = Vec::new();
        self.needs_filter = true;
        let (raw, direct) = match limits {
            ColumnLimits::Intra { capacity, .. } => (
                0,
                Direct {
                    records: VecDeque::with_capacity(capacity),
                    ..Direct::default()
                },
            ),
            ColumnLimits::Projected { raw, .. } => (raw, Direct::default()),
        };
        self.projected = ProjectedTiles {
            cus: Vec::with_capacity(raw),
            trees: Vec::with_capacity(raw),
            motion: Vec::with_capacity(raw),
            failed: None,
            columns: Some(Window {
                limits,
                isolated,
                origin: 0,
                direct,
            }),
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
        let isolated = window.isolated;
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
        let completed = if origin == 0 { 0 } else { join };
        let mut rows = vec![0; (self.height / CELL) as usize];
        let mut temporary;
        let mut indices = Vec::new();
        let (luma, chroma, saved, grid, isp) = match window.limits {
            ColumnLimits::Intra { .. } => {
                let direct = &mut window.direct;
                let visible = direct.records.len();
                if direct.chroma == 0 || direct.chroma >= visible || !records.cus.is_empty() {
                    return Err(DecodeError::InconsistentPicture);
                }
                for cu in &direct.records {
                    if cu.x + cu.w > width || cu.y + cu.h > self.height {
                        return Err(DecodeError::InconsistentPicture);
                    }
                    rows[(cu.y / CELL) as usize] = cu.y;
                }
                indices = direct_isp(direct, completed)?;
                let (active, saved) = direct.records.make_contiguous().split_at_mut(visible);
                let (chroma, luma) = active.split_at_mut(direct.chroma);
                (luma, &*chroma, &*saved, None, !indices.is_empty())
            }
            ColumnLimits::Projected {
                projected, motion, ..
            } => {
                let pair = Rect {
                    x: origin,
                    width,
                    ..rect
                };
                let (views, grid, isp) =
                    records.project_pair(pair, completed, projected, motion, &mut rows)?;
                temporary = views;
                (
                    temporary.luma.as_mut_slice(),
                    temporary.chroma.as_slice(),
                    &[][..],
                    grid,
                    isp,
                )
            }
        };
        let originals = indices
            .iter()
            .map(|&index| usize::from(index))
            .zip(saved.iter().copied());
        let chroma = (!chroma.is_empty()).then_some(chroma);
        // The exposed P-side transform may be narrower than one
        // 4x4 cell. Its leading edge also belongs to the completed
        // column. Keep the original chroma blocks on their own grid.
        let horizontal = if last && isp { width } else { join };
        let narrow = if isp { completed.min(CELL - 1) } else { 0 };
        let mut columns = Vec::with_capacity((width / CELL + narrow) as usize);
        columns.extend((0..completed).step_by(CELL as usize));
        columns.extend(completed - narrow..completed);
        let prefix = columns.len();
        // §8.8.3.2. A closed tile or slice boundary excludes the
        // leading luma and chroma edges of the new column. It always
        // fits: the right column contains at least one 4x4 cell.
        if isolated {
            columns.push(join);
        }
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
            luma,
            chroma,
            grid.as_ref(),
            &columns,
            if last && !isp { &[] } else { &rows },
        );
        if !last || isp {
            columns.truncate(prefix);
            columns.extend((completed..horizontal).step_by(CELL as usize));
            // Horizontal filtering needs every original CU, including
            // the full width of a P-side vertical ISP block. The right
            // column waits for the next vertical boundary unless last.
            if isp {
                for (index, cu) in originals.clone() {
                    luma[index] = horizontal_luma(cu);
                }
                let source = records
                    .cus
                    .iter()
                    .zip(&records.trees)
                    .filter_map(|(cu, &tree)| (tree != TreeType::DualTreeChroma).then_some(cu));
                for (dst, &cu) in luma.iter_mut().zip(source) {
                    if cu.tb_split.is_some() {
                        *dst = horizontal_luma(DeblockCu {
                            x: cu.x - origin,
                            ..cu
                        });
                    }
                }
            }
            let left = |cus: &[DeblockCu]| cus.partition_point(|cu| cu.x < horizontal);
            apply_excluding(
                walker,
                scratch,
                &luma[..left(luma)],
                chroma.map(|cus| &cus[..left(cus)]),
                grid.as_ref(),
                &columns,
                &[],
            );
        }
        // The next vertical seam still needs the original P-side
        // transform width and its coded-block flag.
        for (index, cu) in originals {
            luma[index] = cu;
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
        if last {
            records.columns = None;
        } else {
            let window = records
                .columns
                .as_mut()
                .ok_or(DecodeError::InconsistentPicture)?;
            window.direct.advance(join);
            window.origin = rect.x;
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

#[cfg(test)]
mod tests {
    use oxideav_h266::{
        deblock::{TbSplit, Tu64CbfMap},
        leaf_cu::LeafCuInfo,
    };

    use super::{
        super::{Layout, record},
        *,
    };

    #[test]
    fn only_valid_isp_records_change_direction_and_a_failed_stage_changes_none() {
        let split = TbSplit {
            vertical: true,
            n_bounds: 1,
            bounds: [4, 0, 0],
            y_coded: [false, true, false, false],
            cb_coded: [false; 4],
            cr_coded: [false; 4],
            jc2: [false; 4],
            luma_only: true,
        };
        let left = record(
            &LeafCuInfo {
                x0: 56,
                cb_width: 8,
                cb_height: 4,
                ..Default::default()
            },
            30,
            [31, 32, 33],
            Layout::Split(split),
        );
        let right = DeblockCu {
            x: 64,
            w: 4,
            h: 8,
            tb_split: Some(TbSplit {
                vertical: false,
                ..split
            }),
            ..left
        };
        let mut edges = TileEdges::new(128, 64);
        edges.start_columns(
            ColumnLimits::Intra {
                capacity: 6,
                luma: 4,
                chroma: 3,
                isp: 2,
            },
            false,
        );
        let records = &mut edges.projected;
        assert!(matches!(
            records.push_column(TreeType::DualTreeChroma, left, &[]),
            Err(DecodeError::InconsistentPicture)
        ));
        assert!(matches!(
            records.push_column(TreeType::SingleTree, DeblockCu { w: 4, ..left }, &[]),
            Err(DecodeError::InconsistentPicture)
        ));
        for cu in [left, right] {
            records.push_column(TreeType::SingleTree, cu, &[]).unwrap();
        }
        // Both backup slots are already charged. A chroma leaf fits
        // the component limit, but cannot take either reserved slot.
        assert!(matches!(
            records.push_column(
                TreeType::DualTreeChroma,
                DeblockCu {
                    tb_split: None,
                    ..left
                },
                &[]
            ),
            Err(DecodeError::Limit)
        ));
        let direct = &mut records.columns.as_mut().unwrap().direct;
        let capacity = direct.records.capacity();
        assert_eq!(
            (direct.records.len(), direct.chroma, direct.splits),
            (4, 2, 2)
        );
        assert!(
            direct
                .records
                .iter()
                .take(2)
                .all(|cu| cu.tb_split.is_none())
        );
        direct.records[3].tb_split = Some(TbSplit {
            luma_only: false,
            ..split
        });
        assert!(matches!(
            direct_isp(direct, 64),
            Err(DecodeError::InconsistentPicture)
        ));
        assert_eq!(direct.records.len(), 4);
        assert_eq!(
            (
                direct.records[2].x,
                direct.records[2].w,
                direct.records[2].tb_split
            ),
            (56, 8, Some(split))
        );
        direct.records[3] = right;
        let indices = direct_isp(direct, 64).unwrap();
        assert_eq!(direct.records.capacity(), capacity);
        assert_eq!(indices, [0, 1]);
        let (active, saved) = direct.records.make_contiguous().split_at_mut(4);
        let (chroma, luma) = active.split_at_mut(2);
        assert_eq!((chroma[0].x, chroma[1].x), (56, 64));
        assert_eq!((luma[0].x, luma[0].w, luma[0].tu_y_coded), (60, 4, true));
        assert!(luma.iter().all(|cu| cu.tb_split.is_none()));
        assert_eq!(saved[0].tb_split, Some(split));
        assert_eq!(horizontal_luma(saved[1]).tb_split, right.tb_split);
        luma.copy_from_slice(saved);
        direct.advance(64);
        assert_eq!(
            (direct.records.len(), direct.chroma, direct.splits),
            (2, 1, 1)
        );
        assert!(direct.records.iter().all(|cu| cu.x == 0));
        assert_eq!(direct.records[1].tb_split, right.tb_split);
    }

    #[test]
    fn either_component_can_stop_a_joint_group_before_it_is_written() {
        let cu = LeafCuInfo {
            cb_width: 64,
            cb_height: 32,
            ..Default::default()
        };
        let leaf = record(
            &cu,
            30,
            [31, 32, 33],
            Layout::Tiled(Tu64CbfMap {
                tile_log2: 5,
                ..Default::default()
            }),
        );
        let first = InterTu {
            w: 32,
            h: 32,
            ..Default::default()
        };
        let units = [first.clone(), InterTu { x: 32, ..first }];
        for (luma, chroma, capacity) in [(3, 4, 7), (4, 3, 7), (4, 4, 7)] {
            let mut edges = TileEdges::new(128, 64);
            edges.start_columns(
                ColumnLimits::Intra {
                    capacity,
                    luma,
                    chroma,
                    isp: 0,
                },
                false,
            );
            let records = &mut edges.projected;
            records
                .push_column(TreeType::SingleTree, leaf, &units)
                .unwrap();
            assert!(matches!(
                records.push_column(TreeType::SingleTree, DeblockCu { y: 32, ..leaf }, &units),
                Err(DecodeError::Limit)
            ));
            assert!(matches!(
                records.push_column(
                    TreeType::DualTreeLuma,
                    DeblockCu {
                        intra: false,
                        ibc: true,
                        ..leaf
                    },
                    &units
                ),
                Err(DecodeError::InconsistentPicture)
            ));
            records.finish_tile(|_, _| unreachable!()).unwrap();
            assert_eq!(
                (
                    records.cus.capacity(),
                    records.trees.capacity(),
                    records.motion.capacity()
                ),
                (0, 0, 0)
            );
            let direct = &records.columns.as_ref().unwrap().direct;
            assert_eq!(direct.chroma, 2);
            assert_eq!(
                direct.records.iter().map(|cu| cu.x).collect::<Vec<_>>(),
                [32, 0, 0, 32]
            );
        }
    }
}
