//! H.266 §§7.3.11.9, 8.5.9 and 8.8.3.6.4. Validate the parsed
//! transform layout and use its coded blocks for deblocking.
use super::{Capture, DecodeError, Rect, Result, VvcChromaFormat, backend};
use oxideav_h266::{
    ctu::CtuWalker,
    leaf_cu::{LeafCuInfo, LeafCuResidual},
    sps::ChromaQpTable,
    transform::{TuCResMode, derive_coded_c_idx, sbt_num_fourths_tb0, transform_tree_tiles},
};

/// A transform unit holds one or three transform blocks. Coordinates
/// stay in luma samples until selecting an individual component.
#[derive(Clone, Copy)]
pub(in crate::decode) struct Unit<'a> {
    pub rect: Rect,
    pub(in crate::decode) coded: [bool; 3],
    levels: [&'a [i32]; 3],
    pub(in crate::decode) mode: u8,
}

impl Unit<'_> {
    // §8.5.9 (1080)–(1088). The uncoded side still undergoes LMCS.
    fn split(self, info: &LeafCuInfo) -> [Self; 2] {
        let blank = Self {
            rect: self.rect,
            coded: [false; 3],
            levels: [&[]; 3],
            mode: 0,
        };
        let mut units = if info.cu_sbt_pos_flag {
            [blank, self]
        } else {
            [self, blank]
        };
        let fourths = sbt_num_fourths_tb0(info.cu_sbt_quad_flag, info.cu_sbt_pos_flag);
        let [a, b] = &mut units;
        if info.cu_sbt_horizontal_flag {
            a.rect.height = self.rect.height * fourths / 4;
            b.rect.y += a.rect.height;
            b.rect.height -= a.rect.height;
        } else {
            a.rect.width = self.rect.width * fourths / 4;
            b.rect.x += a.rect.width;
            b.rect.width -= a.rect.width;
        }
        units
    }
}

pub(in crate::decode) fn max_tb_size(walker: &CtuWalker<'_, '_>) -> u32 {
    if walker
        .sps()
        .partition_constraints
        .max_luma_transform_size_64_flag
    {
        64
    } else {
        32
    }
}

impl<'a> Unit<'a> {
    /// §§8.5.8–9. Prediction covers the entire CU. Residual addition,
    /// chroma scaling and deblocking share these same TU boundaries.
    pub(in crate::decode) fn layout(
        rect: Rect,
        max: u32,
        info: &LeafCuInfo,
        levels: &'a LeafCuResidual,
    ) -> Result<impl Iterator<Item = Self> + Clone> {
        let single = Unit {
            rect,
            coded: [
                info.tu_y_coded_flag,
                info.tu_cb_coded_flag,
                info.tu_cr_coded_flag,
            ],
            levels: [&levels.luma_levels, &levels.cb_levels, &levels.cr_levels],
            mode: info.tu_c_res_mode,
        };
        // §7.3.11.9 splits an oversized transform tree before SBT.
        // A skipped CU without residuals need not carry any TU records.
        if rect.width.max(rect.height) > max
            && (info.cu_sbt_flag || (levels.inter_tus.is_empty() && single.coded.contains(&true)))
        {
            return Err(DecodeError::Unsupported("RPR transform tree"));
        }
        let parts = if !levels.inter_tus.is_empty() {
            let expected = transform_tree_tiles(rect.width, rect.height, max);
            if info.cu_sbt_flag
                || expected.len() < 2
                || expected.len() != levels.inter_tus.len()
                || expected
                    .iter()
                    .zip(&levels.inter_tus)
                    .any(|(t, u)| (t.x, t.y, t.w, t.h) != (u.x, u.y, u.w, u.h))
            {
                return Err(DecodeError::InconsistentPicture);
            }
            [None, None]
        } else if info.cu_sbt_flag {
            single.split(info).map(Some)
        } else {
            [Some(single), None]
        };
        let tiles = levels.inter_tus.iter().map(move |tu| Unit {
            rect: Rect {
                x: rect.x + tu.x,
                y: rect.y + tu.y,
                width: tu.w,
                height: tu.h,
            },
            coded: [tu.tu_y_coded, tu.tu_cb_coded, tu.tu_cr_coded],
            levels: [&tu.luma_levels, &tu.cb_levels, &tu.cr_levels],
            mode: tu.tu_c_res_mode,
        });
        Ok(parts.into_iter().flatten().chain(tiles))
    }
}

impl super::Sampler<'_> {
    // Keep these checks independent of both edge capture and map budgets.
    // A missing coded TB must not silently become prediction-only output.
    pub(super) fn validate_residual(
        &self,
        walker: &CtuWalker<'_, '_>,
        rect: Rect,
        info: &LeafCuInfo,
        levels: &LeafCuResidual,
    ) -> Result<()> {
        let (_, qp) =
            Capture::quantizers(walker, info).map_err(|_| DecodeError::InconsistentPicture)?;
        self.deblock_qps(walker, info, levels, qp)?;
        let (sw, sh) = self.chroma.units();
        for unit in Unit::layout(rect, max_tb_size(walker), info, levels)? {
            let area = unit.rect.width * unit.rect.height;
            let valid = |idx: usize, n: u32| {
                let values = unit.levels[idx];
                if unit.coded[idx] {
                    values.len() == n as usize
                } else {
                    values.is_empty()
                }
            };
            if !valid(0, area) {
                return Err(DecodeError::InconsistentPicture);
            }
            if self.chroma == VvcChromaFormat::Monochrome {
                continue;
            }
            let mode = TuCResMode::from_raw(unit.mode).map_err(backend)?;
            let samples = area / (sw * sh);
            let ok = if mode == TuCResMode::None {
                valid(1, samples) && valid(2, samples)
            } else {
                let idx = derive_coded_c_idx(1, mode) as usize;
                unit.coded[idx] && valid(idx, samples)
            };
            if !ok {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        Ok(())
    }

    /// §8.8.3.6.4 consumes Qp′X minus QpBdOffset. The deblocking kernel
    /// accesses the third slot only for a joint CbCr TB in mode 2.
    pub(in crate::decode) fn deblock_qps(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        levels: &LeafCuResidual,
        qp_y: i32,
    ) -> Result<[i32; 3]> {
        let mut qps = oxideav_h266::deblock::DEBLOCK_QP_C_LEGACY;
        if walker.sps().sps_chroma_format_idc != 0 {
            let qp = |coded, joint| chroma_qp(walker, info, &self.chroma_qps, qp_y, coded, joint);
            qps[0] = qp(1, false)?;
            qps[1] = qp(2, false)?;
            let joint = TuCResMode::CbCrCoded as u8;
            if info.tu_c_res_mode == joint
                || levels.inter_tus.iter().any(|tu| tu.tu_c_res_mode == joint)
            {
                qps[2] = qp(1, true)?;
            }
        }
        Ok(qps)
    }
}

// §8.7.1. Both residual reconstruction and the final filter use the
// same SPS mapping, active picture/slice offsets and per-CU selection.
fn chroma_qp(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    maps: &[Vec<i32>],
    qp: i32,
    coded: u32,
    joint: bool,
) -> Result<i32> {
    let pps = walker.pps();
    let sh = walker.slice_header();
    let offset = 6 * walker.sps().sps_bitdepth_minus8 as i32;
    let (idx, mut delta, list) = match (joint, coded) {
        (true, _) => (
            2,
            pps.pps_joint_cbcr_qp_offset_value + sh.sh_joint_cbcr_qp_offset,
            &pps.pps_joint_cbcr_qp_offset_list,
        ),
        (_, 1) => (
            0,
            pps.pps_cb_qp_offset + sh.sh_cb_qp_offset,
            &pps.pps_cb_qp_offset_list,
        ),
        (_, 2) => (
            1,
            pps.pps_cr_qp_offset + sh.sh_cr_qp_offset,
            &pps.pps_cr_qp_offset_list,
        ),
        _ => return Err(DecodeError::InconsistentPicture),
    };
    // §7.4.3.5. A present Cb/Cr adjustment list may have no joint
    // entries. Infer zero only for that omitted syntax element.
    if info.cu_chroma_qp_offset_flag && (!joint || pps.pps_joint_cbcr_qp_offset_present_flag) {
        delta += *list
            .get(info.cu_chroma_qp_offset_idx as usize)
            .ok_or(DecodeError::InconsistentPicture)?;
    }
    let table = maps
        .get(if maps.len() == 1 { 0 } else { idx })
        .ok_or(DecodeError::InconsistentPicture)?;
    let mapped = ChromaQpTable::map_qp(table, qp, offset);
    Ok((mapped + delta).clamp(-offset, 63))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sbt_splits_the_prediction_once_and_only_one_side_has_coefficients() {
        let rect = Rect {
            x: 48,
            y: 16,
            width: 32,
            height: 16,
        };
        let source = Unit {
            rect,
            coded: [true; 3],
            levels: [&[7]; 3],
            mode: 2,
        };
        for horizontal in [false, true] {
            for second in [false, true] {
                for quad in [false, true] {
                    let info = LeafCuInfo {
                        cu_sbt_flag: true,
                        cu_sbt_horizontal_flag: horizontal,
                        cu_sbt_pos_flag: second,
                        cu_sbt_quad_flag: quad,
                        ..Default::default()
                    };
                    let units = source.split(&info);
                    let coded = units[usize::from(second)];
                    let other = units[usize::from(!second)];
                    let area = rect.width * rect.height;
                    let coded_area = area / if quad { 4 } else { 2 };
                    assert_eq!(coded.rect.width * coded.rect.height, coded_area);
                    assert_eq!(other.rect.width * other.rect.height, area - coded_area);
                    assert_eq!(coded.levels, source.levels);
                    assert_eq!(other.coded, [false; 3]);
                    assert_eq!(other.mode, 0);
                    let [a, b] = units.map(|u| u.rect);
                    assert_eq!((a.x, a.y), (rect.x, rect.y));
                    assert_eq!(
                        (b.x + b.width, b.y + b.height),
                        (rect.x + rect.width, rect.y + rect.height)
                    );
                    if horizontal {
                        assert_eq!(a.y + a.height, b.y);
                    } else {
                        assert_eq!(a.x + a.width, b.x);
                    }
                }
            }
        }
    }
}
