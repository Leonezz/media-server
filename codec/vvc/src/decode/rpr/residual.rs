//! H.266 §§8.7.1–4. The CTU walker exposes decoded levels and the
//! effective QG delta. Its public transform functions operate on one TB.
use super::{DecodeError, Result, backend};
use oxideav_h266::{
    ctu::CtuWalker,
    dequant::{DequantParams, dequantize_tb_flat},
    leaf_cu::{LeafCuInfo, LeafCuResidual},
    sps::ChromaQpTable,
    transform::{
        CodedTransform, TrType, TuCResMode, derive_coded_c_idx, scaling_and_transformation,
    },
};

pub(super) struct Residual<'a, 'b, 'c> {
    pub walker: &'a CtuWalker<'b, 'c>,
    pub info: &'a LeafCuInfo,
    pub levels: &'a LeafCuResidual,
    pub joint_sign: bool,
    pub chroma_qps: &'a [Vec<i32>],
}

impl Residual<'_, '_, '_> {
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

    pub(super) fn plane(&self, component: u32, w: usize, h: usize) -> Result<Option<Vec<i32>>> {
        let info = self.info;
        let mode = if component == 0 {
            TuCResMode::None
        } else {
            TuCResMode::from_raw(info.tu_c_res_mode).map_err(backend)?
        };
        let coded = derive_coded_c_idx(component, mode);
        let (levels, skip, flag) = match coded {
            0 => (
                &self.levels.luma_levels,
                info.transform_skip_luma,
                info.tu_y_coded_flag,
            ),
            1 => (
                &self.levels.cb_levels,
                info.transform_skip_cb,
                info.tu_cb_coded_flag,
            ),
            2 => (
                &self.levels.cr_levels,
                info.transform_skip_cr,
                info.tu_cr_coded_flag,
            ),
            _ => return Err(DecodeError::InconsistentPicture),
        };
        if !flag && levels.is_empty() && mode == TuCResMode::None {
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
            CodedTransform::Transform {
                non_zero_w: w.min(32),
                non_zero_h: h.min(32),
                tr_type_hor: TrType::DctII,
                tr_type_ver: TrType::DctII,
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
