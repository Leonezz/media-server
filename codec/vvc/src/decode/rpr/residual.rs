//! H.266 §§8.7.1–4. The CTU walker exposes decoded levels and the
//! effective QG delta. Its public transform functions operate on one TB.
use super::{Capture, DecodeError, Rect, Result, backend};
use oxideav_h266::{
    ctu::CtuWalker,
    dequant::{
        DequantParams, PredModeKind, dequantize_tb_flat, dequantize_tb_with_scaling_list,
        expand_scaling_matrix, log2_matrix_size, scaling_matrix_id,
    },
    leaf_cu::{LeafCuInfo, LeafCuResidual},
    scaling_list::ScalingListData,
    sps::ChromaQpTable,
    transform::{
        CodedTransform, TrType, TuCResMode, derive_coded_c_idx, mts_idx_to_tr_types,
        sbt_num_fourths_tb0, sbt_tr_types, scaling_and_transformation, transform_tree_tiles,
    },
};

pub(super) struct Residual<'a, 'b, 'c> {
    pub walker: &'a CtuWalker<'b, 'c>,
    pub info: &'a LeafCuInfo,
    pub levels: &'a LeafCuResidual,
    pub joint_sign: bool,
    pub chroma_qps: &'a [Vec<i32>],
    pub scaling: Option<&'a ScalingListData>,
}

/// A transform unit holds one or three transform blocks. Coordinates
/// stay in luma samples until selecting an individual component.
#[derive(Clone, Copy)]
pub(in crate::decode) struct Unit<'a> {
    pub rect: Rect,
    pub(in crate::decode) coded: [bool; 3],
    skip: [bool; 3],
    levels: [&'a [i32]; 3],
    pub(in crate::decode) mode: u8,
}

impl Unit<'_> {
    // §8.5.9 (1080)–(1088). The uncoded side still undergoes LMCS.
    fn split(self, info: &LeafCuInfo) -> [Self; 2] {
        let blank = Self {
            rect: self.rect,
            coded: [false; 3],
            skip: [false; 3],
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
            skip: [
                info.transform_skip_luma,
                info.transform_skip_cb,
                info.transform_skip_cr,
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
            skip: [
                tu.transform_skip_luma,
                tu.transform_skip_cb,
                tu.transform_skip_cr,
            ],
            levels: [&tu.luma_levels, &tu.cb_levels, &tu.cr_levels],
            mode: tu.tu_c_res_mode,
        });
        Ok(parts.into_iter().flatten().chain(tiles))
    }
}

impl<'a> Residual<'a, '_, '_> {
    pub(super) fn units(&self, rect: Rect) -> Result<impl Iterator<Item = Unit<'a>> + Clone> {
        Unit::layout(rect, max_tb_size(self.walker), self.info, self.levels)
    }

    fn qp(&self, coded: u32, joint: bool) -> Result<i32> {
        let sps = self.walker.sps();
        let offset = 6 * sps.sps_bitdepth_minus8 as i32;
        let (_, qp) = Capture::quantizers(self.walker, self.info)
            .map_err(|_| DecodeError::InconsistentPicture)?;
        if coded == 0 {
            return Ok(offset + qp);
        }
        Ok(offset + chroma_qp(self.walker, self.info, self.chroma_qps, qp, coded, joint)?)
    }

    pub(super) fn plane(
        &self,
        unit: &Unit<'_>,
        component: u32,
        w: usize,
        h: usize,
    ) -> Result<Option<Vec<i32>>> {
        let info = self.info;
        let mode = if component == 0 {
            TuCResMode::None
        } else {
            TuCResMode::from_raw(unit.mode).map_err(backend)?
        };
        let coded = derive_coded_c_idx(component, mode);
        let levels = unit.levels[coded as usize];
        let skip = unit.skip[coded as usize];
        if !unit.coded[coded as usize] && levels.is_empty() && mode == TuCResMode::None {
            return Ok(None);
        }
        if levels.len() != w * h {
            return Err(DecodeError::InconsistentPicture);
        }
        let sps = self.walker.sps();
        let params = DequantParams {
            bit_depth: sps.bit_depth_y(),
            log2_transform_range: self.walker.log2_transform_range(),
            n_tb_w: w as u32,
            n_tb_h: h as u32,
            qp: self.qp(coded, mode == TuCResMode::CbCrCoded)?,
            qp_prime_ts_min: 4 + 6 * sps.tool_flags.min_qp_prime_ts as i32,
            dep_quant: self.walker.slice_header().sh_dep_quant_used_flag,
            transform_skip: skip,
            bdpcm: false,
            bdpcm_dir: false,
        };
        let coeffs = dequantize(self.scaling, coded, levels, &params)?;
        let transform = if skip {
            CodedTransform::Skip
        } else {
            // §8.7.4.1, Tables 39–40. A resampled prediction changes
            // neither the coded luma kernel pair nor chroma's DCT-II.
            let (tr_type_hor, tr_type_ver) = if component == 0
                && info.cu_sbt_flag
                && sps.tool_flags.mts_enabled_flag
                && w.max(h) <= 32
            {
                sbt_tr_types(info.cu_sbt_horizontal_flag, info.cu_sbt_pos_flag)
            } else if component == 0 {
                mts_idx_to_tr_types(info.mts_idx).ok_or(DecodeError::InconsistentPicture)?
            } else {
                (TrType::DctII, TrType::DctII)
            };
            CodedTransform::Transform {
                non_zero_w: w.min(if tr_type_hor == TrType::DctII { 32 } else { 16 }),
                non_zero_h: h.min(if tr_type_ver == TrType::DctII { 32 } else { 16 }),
                tr_type_hor,
                tr_type_ver,
            }
        };
        let samples = scaling_and_transformation(
            component,
            mode,
            self.joint_sign,
            w,
            h,
            &coeffs,
            transform,
            params.bit_depth,
            params.log2_transform_range,
        )
        .map_err(backend)?;
        Ok(Some(samples))
    }
}

impl super::Sampler<'_> {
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

/// §8.7.3, Table 38 and (1148)–(1150). These CUs are inter without
/// ACT or LFNST. Joint chroma selects the coded plane's matrix for both
/// output components. Transform skip always uses the flat factor.
fn dequantize(
    scaling: Option<&ScalingListData>,
    coded: u32,
    levels: &[i32],
    params: &DequantParams,
) -> Result<Vec<i32>> {
    let Some(scaling) = scaling.filter(|_| !params.transform_skip) else {
        return dequantize_tb_flat(levels, params).map_err(backend);
    };
    let (w, h) = (params.n_tb_w, params.n_tb_h);
    let id = scaling_matrix_id(PredModeKind::InterOrIbc, coded, w, h)
        .ok_or(DecodeError::InconsistentPicture)?;
    let matrix = scaling
        .scaling_matrix_rec
        .get(id as usize)
        .ok_or(DecodeError::InconsistentPicture)?;
    const FIRST_DC_MATRIX: u32 = 14;
    let dc = id
        .checked_sub(FIRST_DC_MATRIX)
        .map(|index| scaling.scaling_matrix_dc_rec[index as usize]);
    let expanded =
        expand_scaling_matrix(matrix, log2_matrix_size(id), w, h, dc).map_err(backend)?;
    dequantize_tb_with_scaling_list(levels, &expanded, params).map_err(backend)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_scaling_selects_the_coded_plane_and_bypasses_transform_skip() {
        let mut scaling = ScalingListData::flat16();
        // Table 38. An inter 16x8 chroma block selects #18 (Cb) or
        // #19 (Cr). At x=2,y=1 the expanded entry is (1,1).
        scaling.scaling_matrix_rec[18][9] = 32;
        scaling.scaling_matrix_dc_rec[4] = 8;
        let levels = [2; 128];
        let mut params = DequantParams::chroma_8bit(16, 8, 30);
        let flat = dequantize(None, 1, &levels, &params).unwrap();
        let cb = dequantize(Some(&scaling), 1, &levels, &params).unwrap();
        assert!(cb[0] < flat[0]);
        assert_eq!(cb[1], flat[1]);
        assert!(cb[18] > flat[18]);
        assert_eq!(cb[18], cb[19]);
        assert_eq!(
            dequantize(Some(&scaling), 2, &levels, &params).unwrap(),
            flat
        );

        scaling.scaling_matrix_rec.truncate(18);
        assert!(matches!(
            dequantize(Some(&scaling), 1, &levels, &params),
            Err(DecodeError::InconsistentPicture)
        ));
        params.transform_skip = true;
        assert_eq!(
            dequantize(Some(&scaling), 1, &levels, &params).unwrap(),
            dequantize_tb_flat(&levels, &params).unwrap()
        );
    }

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
            skip: [false; 3],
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
