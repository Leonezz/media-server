//! §8.8.3.1. Once column N has been reconstructed, vertical filtering
//! can finish N−1, including the shared boundary. Later vertical edges
//! cannot reach back into N−1. Its horizontal pass is then independent:
//! every sample it reads and writes lies in the same column.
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

impl Components {
    // The previous right column becomes the next left one. Translate
    // just the retained filter records, never the observed CU geometry.
    fn advance(&mut self, join: u32) {
        for plane in [&mut self.luma, &mut self.chroma] {
            plane.retain_mut(|cu| {
                if cu.x < join {
                    return false;
                }
                cu.x -= join;
                true
            });
        }
    }
}

pub(super) struct Window {
    limits: ColumnLimits,
    origin: u32,
    direct: Components,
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
                if (luma && count > y.saturating_sub(window.direct.luma.len()))
                    || (chroma && count > c.saturating_sub(window.direct.chroma.len()))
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
            ColumnLimits::Intra { .. } => {
                if luma {
                    window.direct.luma.push(leaf);
                }
                if chroma {
                    window.direct.chroma.push(DeblockCu {
                        tb_split: None,
                        ..leaf
                    });
                }
            }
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

// Each ISP CU covers at least two 4x4 luma cells. Stage its second
// view in the unused tail of the same cell allocation. A u16 index
// suffices even at MAX_CUS. Validate all views before swapping any.
fn direct_isp(
    luma: &mut Vec<DeblockCu>,
    completed: u32,
    cells: usize,
    limit: usize,
) -> Result<Vec<u16>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let split = luma
        .iter()
        .enumerate()
        .filter(|(_, cu)| cu.tb_split.is_some());
    let count = split.clone().count();
    let visible = luma.len();
    if count > limit || count > cells.min(luma.capacity()).saturating_sub(visible) {
        return Err(DecodeError::Limit);
    }
    let mut indices = Vec::with_capacity(count);
    for (index, _) in split {
        indices.push(u16::try_from(index).map_err(|_| DecodeError::Limit)?);
    }
    for &index in &indices {
        match vertical_luma(luma[usize::from(index)], completed) {
            Ok(cu) => luma.push(cu),
            Err(error) => {
                luma.truncate(visible);
                return Err(error);
            }
        }
    }
    let (active, saved) = luma.split_at_mut(visible);
    for (&index, cu) in indices.iter().zip(saved) {
        std::mem::swap(&mut active[usize::from(index)], cu);
    }
    Ok(indices)
}

fn horizontal_luma(cu: DeblockCu) -> DeblockCu {
    DeblockCu {
        tb_split: cu.tb_split.filter(|s| !s.vertical),
        ..cu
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
        let (raw, direct) = match limits {
            ColumnLimits::Intra { luma, chroma, .. } => (
                0,
                Components {
                    luma: Vec::with_capacity(luma),
                    chroma: Vec::with_capacity(chroma),
                },
            ),
            ColumnLimits::Projected { raw, .. } => (raw, Components::default()),
        };
        self.projected = ProjectedTiles {
            cus: Vec::with_capacity(raw),
            trees: Vec::with_capacity(raw),
            motion: Vec::with_capacity(raw),
            failed: None,
            columns: Some(Window {
                limits,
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
        let (planes, grid, isp) = match window.limits {
            ColumnLimits::Intra {
                luma: cells, isp, ..
            } => {
                let planes = &mut window.direct;
                if planes.luma.is_empty() || planes.chroma.is_empty() || !records.cus.is_empty() {
                    return Err(DecodeError::InconsistentPicture);
                }
                for cu in planes.luma.iter().chain(&planes.chroma) {
                    if cu.x + cu.w > width || cu.y + cu.h > self.height {
                        return Err(DecodeError::InconsistentPicture);
                    }
                    rows[(cu.y / CELL) as usize] = cu.y;
                }
                indices = direct_isp(&mut planes.luma, completed, cells, isp)?;
                (planes, None, !indices.is_empty())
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
                (&mut temporary, grid, isp)
            }
        };
        let visible = planes.luma.len() - indices.len();
        let (luma, saved) = planes.luma.split_at_mut(visible);
        let originals = indices
            .iter()
            .map(|&index| usize::from(index))
            .zip(saved.iter().copied());
        let chroma = (!planes.chroma.is_empty()).then_some(planes.chroma.as_slice());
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
            luma,
            chroma,
            grid.as_ref(),
            &columns[..prefix],
            if last && !isp { &[] } else { &rows },
        );
        if !last || isp {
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
        planes.luma.truncate(visible);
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
        edges.start_columns(ColumnLimits::Intra {
            luma: 4,
            chroma: 2,
            isp: 2,
        });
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
        let direct = &mut records.columns.as_mut().unwrap().direct;
        assert!(direct.chroma.iter().all(|cu| cu.tb_split.is_none()));
        let luma = &mut direct.luma;
        let capacity = luma.capacity();
        assert!(matches!(
            direct_isp(luma, 64, 4, 1),
            Err(DecodeError::Limit)
        ));
        assert!(matches!(
            direct_isp(luma, 64, 3, 2),
            Err(DecodeError::Limit)
        ));
        luma[1].tb_split = Some(TbSplit {
            luma_only: false,
            ..split
        });
        assert!(matches!(
            direct_isp(luma, 64, 4, 2),
            Err(DecodeError::InconsistentPicture)
        ));
        assert_eq!(
            (luma[0].x, luma[0].w, luma[0].tb_split),
            (56, 8, Some(split))
        );
        luma[1] = right;
        assert_eq!(luma.len(), 2);
        let indices = direct_isp(luma, 64, 4, 2).unwrap();
        assert_eq!(luma.capacity(), capacity);
        assert_eq!(indices, [0, 1]);
        let (luma, saved) = luma.split_at(2);
        assert_eq!((luma[0].x, luma[0].w, luma[0].tu_y_coded), (60, 4, true));
        assert!(luma.iter().all(|cu| cu.tb_split.is_none()));
        assert_eq!(saved[0].tb_split, Some(split));
        assert_eq!(horizontal_luma(saved[1]).tb_split, right.tb_split);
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
        for (luma, chroma) in [(3, 4), (4, 3)] {
            let mut edges = TileEdges::new(128, 64);
            edges.start_columns(ColumnLimits::Intra {
                luma,
                chroma,
                isp: 0,
            });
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
            for plane in [&direct.luma, &direct.chroma] {
                assert_eq!(plane.len(), 2);
                assert_eq!((plane[0].x, plane[1].x), (0, 32));
            }
        }
    }
}
