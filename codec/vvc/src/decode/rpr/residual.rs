//! H.266 §§8.7.1–4. The CTU walker exposes decoded levels and the
//! effective QG delta. Its public transform functions operate on one TB.
use super::{DecodeError, Rect, Result, backend};
use oxideav_h266::{
    ctu::CtuWalker,
    dequant::{DequantParams, dequantize_tb_flat},
    leaf_cu::{LeafCuInfo, LeafCuResidual},
    sps::ChromaQpTable,
    transform::{
        CodedTransform, TrType, TuCResMode, derive_coded_c_idx, sbt_num_fourths_tb0, sbt_tr_types,
        scaling_and_transformation, transform_tree_tiles,
    },
};

pub(super) struct Residual<'a, 'b, 'c> {
    pub walker: &'a CtuWalker<'b, 'c>,
    pub info: &'a LeafCuInfo,
    pub levels: &'a LeafCuResidual,
    pub joint_sign: bool,
    pub chroma_qps: &'a [Vec<i32>],
}

/// A transform unit holds one or three transform blocks. Coordinates
/// stay in luma samples until selecting an individual component.
#[derive(Clone, Copy)]
pub(super) struct Unit<'a> {
    pub rect: Rect,
    coded: [bool; 3],
    skip: [bool; 3],
    levels: [&'a [i32]; 3],
    mode: u8,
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

impl<'a> Residual<'a, '_, '_> {
    /// §§8.5.8–9. Prediction covers the entire CU. Residual addition
    /// and chroma scaling instead use the transform-unit boundaries.
    pub(super) fn units(&self, rect: Rect) -> Result<impl Iterator<Item = Unit<'a>> + Clone> {
        let info = self.info;
        let levels = self.levels;
        let max = if self
            .walker
            .sps()
            .partition_constraints
            .max_luma_transform_size_64_flag
        {
            64
        } else {
            32
        };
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
            skip: [false, tu.transform_skip_cb, tu.transform_skip_cr],
            levels: [&tu.luma_levels, &tu.cb_levels, &tu.cr_levels],
            mode: tu.tu_c_res_mode,
        });
        Ok(parts.into_iter().flatten().chain(tiles))
    }

    fn qp(&self, coded: u32, joint: bool) -> Result<i32> {
        let sps = self.walker.sps();
        let pps = self.walker.pps();
        let sh = self.walker.slice_header();
        let offset = 6 * sps.sps_bitdepth_minus8 as i32;
        let qp = self
            .walker
            .slice_qp_y()
            .0
            .checked_add(self.info.cu_qp_delta_val)
            .ok_or(DecodeError::InconsistentPicture)?;
        if !(-offset..=63).contains(&qp) {
            return Err(DecodeError::InconsistentPicture);
        }
        if coded == 0 {
            return Ok(offset + qp);
        }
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
        if self.info.cu_chroma_qp_offset_flag {
            delta += *list
                .get(self.info.cu_chroma_qp_offset_idx as usize)
                .ok_or(DecodeError::InconsistentPicture)?;
        }
        let maps = self.chroma_qps;
        let table = maps
            .get(if maps.len() == 1 { 0 } else { idx })
            .ok_or(DecodeError::InconsistentPicture)?;
        let mapped = ChromaQpTable::map_qp(table, qp, offset);
        Ok(offset + (mapped + delta).clamp(-offset, 63))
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
        let coeffs = dequantize_tb_flat(levels, &params).map_err(backend)?;
        let transform = if skip {
            CodedTransform::Skip
        } else {
            // §8.7.4.1, Table 40 and (1171)–(1172). Chroma always
            // uses DCT-II even with implicit MTS on the luma block.
            let (tr_type_hor, tr_type_ver) = if component == 0
                && info.cu_sbt_flag
                && sps.tool_flags.mts_enabled_flag
                && w.max(h) <= 32
            {
                sbt_tr_types(info.cu_sbt_horizontal_flag, info.cu_sbt_pos_flag)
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
