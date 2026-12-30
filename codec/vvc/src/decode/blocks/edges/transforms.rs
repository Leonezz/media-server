//! §8.8.3.3. Keep actual transform boundaries separate from the CU
//! geometry reported in the block map. Each TU carries its own coded
//! flags and joint chroma mode.
use oxideav_h266::{
    coding_tree::TreeType,
    deblock::{TbSplit, Tu64CbfMap},
    isp::iter_isp_partitions,
    leaf_cu::{CuPredMode, IspSplitType, LeafCuInfo, LeafCuResidual},
    transform::TuCResMode,
};

use super::{DecodeError, Rect, Result};
use crate::decode::rpr::TransformUnit;

// Oversized intra TUs require a per-tile walker. A dual-tree SPS
// activates separate luma and chroma grids only in I slices.
pub(super) enum IntraGrid {
    Disabled,
    Joint,
    Dual,
}

impl IntraGrid {
    fn includes(self, tree: TreeType) -> bool {
        match self {
            Self::Disabled => false,
            Self::Joint => tree == TreeType::SingleTree,
            Self::Dual => tree != TreeType::SingleTree,
        }
    }
}

pub(super) enum Layout {
    Single,
    Split(TbSplit),
    Tiled(Tu64CbfMap),
}

impl Layout {
    pub(super) fn derive(
        info: &LeafCuInfo,
        residual: &LeafCuResidual,
        max: u32,
        intra: IntraGrid,
    ) -> Result<Option<Self>> {
        let oversized = info.cb_width.max(info.cb_height) > max;
        match (info.pred_mode, info.tree) {
            (CuPredMode::Intra, _) if !oversized && residual.inter_tus.is_empty() => {
                return Ok(Some(
                    isp_layout(info, residual)?.map_or(Self::Single, Self::Split),
                ));
            }
            // §§7.3.11.9 and 8.4.5.1. Across tiles, intra
            // predictions above MaxTbSizeY use the same grid as inter.
            // Require the complete transform leaves used by intra_tiles.
            // The single-tile SbTMVP pass keeps its own admission limit.
            (CuPredMode::Intra, tree)
                if intra.includes(tree)
                    && oversized
                    && (max == 32 || (max == 64 && tree == TreeType::SingleTree))
                    && !residual.inter_tus.is_empty() => {}
            (CuPredMode::Inter, TreeType::SingleTree) => {}
            _ => return Ok(None),
        }
        if info.isp_split != IspSplitType::NoSplit || !residual.luma_subparts.is_empty() {
            return Err(DecodeError::InconsistentPicture);
        }
        let rect = Rect {
            x: info.x0,
            y: info.y0,
            width: info.cb_width,
            height: info.cb_height,
        };
        if !info.cu_sbt_flag && !oversized && residual.inter_tus.is_empty() {
            return Ok(Some(Self::Single));
        }
        let mut units = TransformUnit::layout(rect, max, info, residual)?;
        if info.cu_sbt_flag {
            let (Some(a), Some(b), None) = (units.next(), units.next(), units.next()) else {
                return Err(DecodeError::InconsistentPicture);
            };
            let vertical = !info.cu_sbt_horizontal_flag;
            let boundary = if vertical {
                a.rect.width
            } else {
                a.rect.height
            };
            let mut split = TbSplit {
                vertical,
                n_bounds: 1,
                bounds: [boundary, 0, 0],
                y_coded: [false; 4],
                cb_coded: [false; 4],
                cr_coded: [false; 4],
                jc2: [false; 4],
                luma_only: false,
            };
            for (i, unit) in [a, b].into_iter().enumerate() {
                [
                    split.y_coded[i],
                    split.cb_coded[i],
                    split.cr_coded[i],
                    split.jc2[i],
                ] = flags(&unit);
            }
            return Ok(Some(Self::Split(split)));
        }
        // §7.3.11.9 still partitions a skipped CU above MaxTbSizeY.
        // Missing TU records in that case mean every CBF is zero.
        let mut map = Tu64CbfMap {
            tile_log2: max.ilog2(),
            ..Default::default()
        };
        for unit in units {
            let x = ((unit.rect.x - rect.x) / max) as usize;
            let y = ((unit.rect.y - rect.y) / max) as usize;
            if x >= map.y[0].len() || y >= map.y.len() {
                return Err(DecodeError::InconsistentPicture);
            }
            let coded = flags(&unit);
            if (info.tree == TreeType::DualTreeLuma && coded[1..].contains(&true))
                || (info.tree == TreeType::DualTreeChroma && coded[0])
            {
                return Err(DecodeError::InconsistentPicture);
            }
            [map.y[y][x], map.cb[y][x], map.cr[y][x], map.jc2[y][x]] = coded;
        }
        Ok(Some(Self::Tiled(map)))
    }
}

fn flags(unit: &TransformUnit<'_>) -> [bool; 4] {
    let joint = unit.mode != TuCResMode::None as u8;
    let [y, cb, cr] = unit.coded;
    [
        y,
        cb || joint,
        cr || joint,
        unit.mode == TuCResMode::CbCrCoded as u8,
    ]
}

// §§8.4.5.1 and 8.8.3.3. ISP partitions cover luma only. Validate
// the transform layout and carry each partition's own coded flag.
fn isp_layout(info: &LeafCuInfo, residual: &LeafCuResidual) -> Result<Option<TbSplit>> {
    let parts = &residual.luma_subparts;
    if info.isp_split == IspSplitType::NoSplit {
        if !parts.is_empty() {
            return Err(DecodeError::InconsistentPicture);
        }
        return Ok(None);
    }
    let layout = iter_isp_partitions(info.isp_split, info.cb_width, info.cb_height);
    if info.pred_mode != CuPredMode::Intra
        || info.tree == TreeType::DualTreeChroma
        || !matches!(parts.len(), 2 | 4)
        || layout.len() != parts.len()
    {
        return Err(DecodeError::InconsistentPicture);
    }
    let vertical = info.isp_split == IspSplitType::VerSplit;
    let mut bounds = [0; 3];
    let mut y_coded = [false; 4];
    for (i, (tb, expected)) in parts.iter().zip(layout).enumerate() {
        if (tb.x_offset, tb.y_offset, tb.n_w, tb.n_h)
            != (
                expected.x_offset,
                expected.y_offset,
                expected.n_w,
                expected.n_h,
            )
        {
            return Err(DecodeError::InconsistentPicture);
        }
        if i > 0 {
            bounds[i - 1] = if vertical { tb.x_offset } else { tb.y_offset };
        }
        y_coded[i] = tb.tu_y_coded_flag;
    }
    Ok(Some(TbSplit {
        vertical,
        n_bounds: (parts.len() - 1) as u8,
        bounds,
        y_coded,
        cb_coded: [false; 4],
        cr_coded: [false; 4],
        jc2: [false; 4],
        luma_only: true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_h266::leaf_cu::{InterTu, LeafCuLumaSubpart};

    #[test]
    fn isp_matches_each_luma_partition_without_splitting_chroma() {
        let info = LeafCuInfo {
            cb_width: 8,
            cb_height: 8,
            isp_split: IspSplitType::HorSplit,
            ..Default::default()
        };
        let mut levels = LeafCuResidual {
            luma_subparts: (0..4)
                .map(|i| LeafCuLumaSubpart {
                    n_w: 8,
                    n_h: 2,
                    y_offset: i * 2,
                    tu_y_coded_flag: i % 2 == 0,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let Some(Layout::Split(split)) =
            Layout::derive(&info, &levels, 64, IntraGrid::Disabled).unwrap()
        else {
            panic!("ISP")
        };
        assert!(split.luma_only && !split.vertical);
        assert_eq!(split.bounds, [2, 4, 6]);
        assert_eq!(split.y_coded, [true, false, true, false]);
        levels.luma_subparts[2].y_offset = 2;
        assert!(matches!(
            Layout::derive(&info, &levels, 64, IntraGrid::Disabled),
            Err(DecodeError::InconsistentPicture)
        ));
    }

    #[test]
    fn sbt_keeps_joint_residual_on_the_last_quarter_only() {
        let info = LeafCuInfo {
            pred_mode: CuPredMode::Inter,
            cb_width: 32,
            cb_height: 16,
            cu_sbt_flag: true,
            cu_sbt_quad_flag: true,
            cu_sbt_pos_flag: true,
            tu_y_coded_flag: true,
            tu_cb_coded_flag: true,
            tu_cr_coded_flag: true,
            tu_joint_cbcr_residual_flag: true,
            tu_c_res_mode: TuCResMode::CbCrCoded.raw(),
            ..Default::default()
        };
        let Some(Layout::Split(split)) =
            Layout::derive(&info, &LeafCuResidual::default(), 64, IntraGrid::Disabled).unwrap()
        else {
            panic!("SBT")
        };
        assert!(split.vertical && !split.luma_only);
        assert_eq!(split.n_bounds, 1);
        assert_eq!(split.bounds[0], 24);
        for flags in [split.y_coded, split.cb_coded, split.cr_coded, split.jc2] {
            assert_eq!(flags, [false, true, false, false]);
        }
    }

    #[test]
    fn tiled_intra_requires_the_actual_single_tree_grid() {
        let info = LeafCuInfo {
            x0: 128,
            y0: 64,
            cb_width: 16,
            cb_height: 64,
            pred_mode: CuPredMode::Intra,
            ..Default::default()
        };
        let mut levels = LeafCuResidual {
            inter_tus: vec![
                InterTu {
                    w: 16,
                    h: 32,
                    tu_y_coded: true,
                    ..Default::default()
                },
                InterTu {
                    w: 16,
                    h: 32,
                    y: 32,
                    tu_cb_coded: true,
                    tu_cr_coded: true,
                    joint_cbcr: true,
                    tu_c_res_mode: TuCResMode::CbCrCoded.raw(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let Some(Layout::Tiled(map)) =
            Layout::derive(&info, &levels, 32, IntraGrid::Joint).unwrap()
        else {
            panic!("missing intra transform grid")
        };
        assert_eq!(map.tile(), 32);
        assert!(map.y[0][0] && !map.y[1][0]);
        for component in [map.cb, map.cr, map.jc2] {
            assert!(!component[0][0] && component[1][0]);
        }
        assert!(
            Layout::derive(&info, &levels, 32, IntraGrid::Disabled)
                .unwrap()
                .is_none()
        );
        assert!(
            Layout::derive(&info, &LeafCuResidual::default(), 32, IntraGrid::Joint)
                .unwrap()
                .is_none()
        );
        for tree in [TreeType::DualTreeLuma, TreeType::DualTreeChroma] {
            let dual = LeafCuInfo { tree, ..info };
            assert!(
                Layout::derive(&dual, &levels, 32, IntraGrid::Joint)
                    .unwrap()
                    .is_none()
            );
        }
        let isp = LeafCuInfo {
            isp_split: IspSplitType::HorSplit,
            ..info
        };
        assert!(matches!(
            Layout::derive(&isp, &levels, 32, IntraGrid::Joint),
            Err(DecodeError::InconsistentPicture)
        ));
        levels.inter_tus.pop();
        assert!(matches!(
            Layout::derive(&info, &levels, 32, IntraGrid::Joint),
            Err(DecodeError::InconsistentPicture)
        ));
    }

    #[test]
    fn global_dual_intra_uses_only_the_components_coded_in_each_tree() {
        let mut cu = LeafCuInfo {
            tree: TreeType::DualTreeLuma,
            pred_mode: CuPredMode::Intra,
            cb_width: 64,
            cb_height: 32,
            ..Default::default()
        };
        let mut levels = LeafCuResidual {
            inter_tus: vec![
                InterTu {
                    w: 32,
                    h: 32,
                    tu_y_coded: true,
                    ..Default::default()
                },
                InterTu {
                    x: 32,
                    w: 32,
                    h: 32,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let derive = |cu: &LeafCuInfo, levels: &LeafCuResidual| {
            Layout::derive(cu, levels, 32, IntraGrid::Dual)
        };
        let Some(Layout::Tiled(y)) = derive(&cu, &levels).unwrap() else {
            panic!("missing luma transform grid")
        };
        assert!(y.y[0][0] && !y.y[0][1]);
        cu.tree = TreeType::DualTreeChroma;
        assert!(matches!(
            derive(&cu, &levels),
            Err(DecodeError::InconsistentPicture)
        ));
        levels.inter_tus[0].tu_y_coded = false;
        levels.inter_tus[1].tu_cb_coded = true;
        levels.inter_tus[1].tu_cr_coded = true;
        levels.inter_tus[1].joint_cbcr = true;
        levels.inter_tus[1].tu_c_res_mode = TuCResMode::CbCrCoded.raw();
        let Some(Layout::Tiled(c)) = derive(&cu, &levels).unwrap() else {
            panic!("missing chroma transform grid")
        };
        for component in [c.cb, c.cr, c.jc2] {
            assert!(!component[0][0] && component[0][1]);
        }
        cu.tree = TreeType::DualTreeLuma;
        assert!(matches!(
            derive(&cu, &levels),
            Err(DecodeError::InconsistentPicture)
        ));
        cu.tree = TreeType::SingleTree;
        assert!(derive(&cu, &levels).unwrap().is_none());
    }

    #[test]
    fn implicit_grid_checks_offsets_and_selects_joint_qp_per_tu() {
        let info = LeafCuInfo {
            x0: 128,
            y0: 64,
            pred_mode: CuPredMode::Inter,
            cb_width: 128,
            cb_height: 32,
            ..Default::default()
        };
        let mut levels = LeafCuResidual {
            inter_tus: vec![
                InterTu {
                    w: 64,
                    h: 32,
                    tu_y_coded: true,
                    tu_cb_coded: true,
                    joint_cbcr: true,
                    tu_c_res_mode: TuCResMode::CbCoded.raw(),
                    ..Default::default()
                },
                InterTu {
                    x: 64,
                    w: 64,
                    h: 32,
                    tu_cb_coded: true,
                    tu_cr_coded: true,
                    joint_cbcr: true,
                    tu_c_res_mode: TuCResMode::CbCrCoded.raw(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let Some(Layout::Tiled(map)) =
            Layout::derive(&info, &levels, 64, IntraGrid::Disabled).unwrap()
        else {
            panic!("implicit split")
        };
        assert_eq!(map.tile(), 64);
        assert_eq!(map.y[0], [true, false, false, false]);
        assert_eq!(map.cb[0], [true, true, false, false]);
        assert_eq!(map.cr[0], map.cb[0]);
        assert_eq!(map.jc2[0], [false, true, false, false]);
        levels.inter_tus[1].x = 0;
        assert!(matches!(
            Layout::derive(&info, &levels, 64, IntraGrid::Disabled),
            Err(DecodeError::InconsistentPicture)
        ));
    }
}
