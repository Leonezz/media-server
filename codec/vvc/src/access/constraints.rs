//! H.266 §§7.4.4.1–2. Evaluate the SPS PTL only for a picture retained
//! by its own independent single-layer OLS. Delimiting the source does
//! not require reading unused PPSs, complete slice headers or APS lists.
use super::{VvcPictureParameters, VvcSequenceHeader, layers::LayerRules};
use crate::{VvcCodecError, VvcCodecResult, VvcGeneralConstraints, VvcNaluType};

// Cache just the result of checking fixed parameters and the outstanding
// slice conditions. A spare SPS, or a dependent layer borrowing an SPS,
// is not evidence of a violation in the OLS governed by that SPS PTL.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Constraints {
    violation: Option<&'static str>,
    excluded: u16,
    independent: bool,
    no_mixed: bool,
    all_rap: bool,
    embedded: bool,
    pub one_slice: bool,
    pub intra_only: bool,
    pub no_aps: bool,
}

impl Constraints {
    pub fn new(sps: &VvcSequenceHeader, pps: Option<&VvcPictureParameters>) -> Self {
        use VvcNaluType::*;
        let Some(g) = sps
            .prefix
            .profile_tier_level
            .as_ref()
            .and_then(|p| p.known_constraints())
        else {
            return Self::default();
        };
        let mut excluded = 0;
        for (kind, forbidden) in [
            (TrailNut, g.gci_no_trail_constraint_flag),
            (StsaNut, g.gci_no_stsa_constraint_flag),
            (RaslNut, g.gci_no_rasl_constraint_flag),
            (RadlNut, g.gci_no_radl_constraint_flag),
            (IdrWRadl, g.gci_no_idr_constraint_flag),
            (IdrNLp, g.gci_no_idr_constraint_flag),
            (CraNut, g.gci_no_cra_constraint_flag),
        ] {
            if forbidden {
                excluded |= 1 << kind as u8;
            }
        }
        Self {
            violation: violation(g, sps, pps),
            excluded,
            independent: g.gci_all_layers_independent_constraint_flag,
            no_mixed: g.gci_no_mixed_nalu_types_in_pic_constraint_flag,
            all_rap: g
                .additional
                .as_ref()
                .is_some_and(|x| x.gci_all_rap_pictures_constraint_flag),
            embedded: g.gci_pic_header_in_slice_header_constraint_flag,
            one_slice: g.gci_one_slice_per_pic_constraint_flag
                || g.gci_pic_header_in_slice_header_constraint_flag,
            intra_only: g.gci_intra_only_constraint_flag,
            no_aps: g.gci_no_aps_constraint_flag,
        }
    }

    pub fn for_picture(
        mut self,
        rules: &LayerRules,
        tid: u8,
        immediate: bool,
        mixed: bool,
    ) -> Self {
        if !rules.sps_in_scope(tid, immediate) {
            return Self::default();
        }
        if self.independent && !rules.all_independent {
            self.violation = Some("gci_all_layers_independent_constraint_flag");
        } else if self.no_mixed && mixed {
            self.violation = Some("gci_no_mixed_nalu_types_in_pic_constraint_flag");
        } else if self.all_rap && !immediate {
            self.violation = Some("gci_all_rap_pictures_constraint_flag");
        }
        self
    }

    pub fn check_slice(
        &self,
        kind: VvcNaluType,
        embedded: bool,
        first: bool,
    ) -> VvcCodecResult<()> {
        if let Some(reason) = self.violation {
            return Err(VvcCodecError::picture(reason));
        }
        if self.excluded & (1 << kind as u8) != 0 {
            return Err(VvcCodecError::picture(
                "VCL NAL type excluded by general constraints",
            ));
        }
        if self.embedded && !embedded {
            return Err(VvcCodecError::picture(
                "gci_pic_header_in_slice_header_constraint_flag",
            ));
        }
        if self.one_slice && !first {
            return Err(VvcCodecError::picture(
                "gci_one_slice_per_pic_constraint_flag",
            ));
        }
        Ok(())
    }
}

fn violation(
    g: &VvcGeneralConstraints,
    s: &VvcSequenceHeader,
    pps: Option<&VvcPictureParameters>,
) -> Option<&'static str> {
    // Each prohibition below concerns the enabled syntax, even if no CU
    // ultimately selects the corresponding coding tool.
    macro_rules! prohibit {
        ($source:ident, $($flag:ident => $used:expr),+ $(,)?) => {
            $(if $source.$flag && ($used) { return Some(stringify!($flag)); })+
        };
    }
    let p = &s.prefix;
    let depth = p.sample_format.expect("bound SPS").sps_bitdepth_minus8;
    if depth + g.gci_sixteen_minus_max_bitdepth_constraint_idc > 8 {
        return Some("gci_sixteen_minus_max_bitdepth_constraint_idc");
    }
    if p.sps_chroma_format_idc as u8 + g.gci_three_minus_max_chroma_format_constraint_idc > 3 {
        return Some("gci_three_minus_max_chroma_format_constraint_idc");
    }
    if p.sps_log2_ctu_size_minus5 + g.gci_three_minus_max_log2_ctu_size_constraint_idc > 3 {
        return Some("gci_three_minus_max_log2_ctu_size_constraint_idc");
    }
    prohibit!(g,
        gci_no_gdr_constraint_flag => p.sps_gdr_enabled_flag,
        // Fixed luma ALF is still permitted without APSs.
        gci_no_aps_constraint_flag => s.sps_ccalf_enabled_flag == Some(true)
            || s.sps_lmcs_enabled_flag || s.sps_explicit_scaling_list_enabled_flag,
        gci_no_idr_rpl_constraint_flag => s.sps_idr_rpl_present_flag,
        gci_no_subpic_info_constraint_flag => s.subpictures.is_some(),
        gci_no_partition_constraints_override_constraint_flag => s.sps_partition_constraints_override_enabled_flag,
        gci_no_mtt_constraint_flag => s.sps_max_mtt_hierarchy_depth_intra_slice_luma != 0
            || s.sps_max_mtt_hierarchy_depth_intra_slice_chroma.unwrap_or(0) != 0
            || s.sps_max_mtt_hierarchy_depth_inter_slice != 0,
        gci_no_qtbtt_dual_tree_intra_constraint_flag => s.sps_qtbtt_dual_tree_intra_flag == Some(true),
        gci_no_palette_constraint_flag => s.sps_palette_enabled_flag,
        gci_no_ibc_constraint_flag => s.sps_ibc_enabled_flag,
        gci_no_isp_constraint_flag => s.sps_isp_enabled_flag,
        gci_no_mrl_constraint_flag => s.sps_mrl_enabled_flag,
        gci_no_mip_constraint_flag => s.sps_mip_enabled_flag,
        gci_no_cclm_constraint_flag => s.sps_cclm_enabled_flag == Some(true),
        gci_no_ref_pic_resampling_constraint_flag => p.sps_ref_pic_resampling_enabled_flag,
        gci_no_res_change_in_clvs_constraint_flag => p.sps_res_change_in_clvs_allowed_flag == Some(true),
        gci_no_weighted_prediction_constraint_flag => s.sps_weighted_pred_flag || s.sps_weighted_bipred_flag,
        gci_no_ref_wraparound_constraint_flag => s.sps_ref_wraparound_enabled_flag,
        gci_no_temporal_mvp_constraint_flag => s.sps_temporal_mvp_enabled_flag,
        gci_no_sbtmvp_constraint_flag => s.sps_sbtmvp_enabled_flag == Some(true),
        gci_no_amvr_constraint_flag => s.sps_amvr_enabled_flag,
        gci_no_bdof_constraint_flag => s.sps_bdof_enabled_flag,
        gci_no_smvd_constraint_flag => s.sps_smvd_enabled_flag,
        gci_no_dmvr_constraint_flag => s.sps_dmvr_enabled_flag,
        gci_no_mmvd_constraint_flag => s.sps_mmvd_enabled_flag,
        gci_no_affine_motion_constraint_flag => s.sps_affine_enabled_flag,
        gci_no_prof_constraint_flag => s.sps_affine_prof_enabled_flag == Some(true),
        gci_no_bcw_constraint_flag => s.sps_bcw_enabled_flag,
        gci_no_ciip_constraint_flag => s.sps_ciip_enabled_flag,
        gci_no_gpm_constraint_flag => s.sps_gpm_enabled_flag == Some(true),
        gci_no_luma_transform_size_64_constraint_flag => s.sps_max_luma_transform_size_64_flag == Some(true),
        gci_no_transform_skip_constraint_flag => s.sps_transform_skip_enabled_flag,
        gci_no_bdpcm_constraint_flag => s.sps_bdpcm_enabled_flag == Some(true),
        gci_no_mts_constraint_flag => s.sps_mts_enabled_flag,
        gci_no_lfnst_constraint_flag => s.sps_lfnst_enabled_flag,
        gci_no_joint_cbcr_constraint_flag => s.sps_joint_cbcr_enabled_flag == Some(true),
        gci_no_sbt_constraint_flag => s.sps_sbt_enabled_flag,
        gci_no_act_constraint_flag => s.sps_act_enabled_flag == Some(true),
        gci_no_explicit_scaling_list_constraint_flag => s.sps_explicit_scaling_list_enabled_flag,
        gci_no_dep_quant_constraint_flag => s.sps_dep_quant_enabled_flag,
        gci_no_sign_data_hiding_constraint_flag => s.sps_sign_data_hiding_enabled_flag,
        gci_no_sao_constraint_flag => s.sps_sao_enabled_flag,
        gci_no_alf_constraint_flag => s.sps_alf_enabled_flag,
        gci_no_ccalf_constraint_flag => s.sps_ccalf_enabled_flag == Some(true),
        gci_no_lmcs_constraint_flag => s.sps_lmcs_enabled_flag,
        gci_no_ladf_constraint_flag => s.sps_ladf_lowest_interval_qp_offset.is_some(),
        gci_no_virtual_boundaries_constraint_flag => s.sps_virtual_boundaries_enabled_flag,
    );
    if let (Some(a), Some(x)) = (&g.additional, &s.range_extension) {
        prohibit!(a,
            gci_no_extended_precision_processing_constraint_flag => x.sps_extended_precision_flag,
            gci_no_ts_residual_coding_rice_constraint_flag => x.sps_ts_residual_coding_rice_present_in_sh_flag == Some(true),
            gci_no_rrc_rice_extension_constraint_flag => x.sps_rrc_rice_extension_flag,
            gci_no_persistent_rice_adaptation_constraint_flag => x.sps_persistent_rice_adaptation_enabled_flag,
            gci_no_reverse_last_sig_coeff_constraint_flag => x.sps_reverse_last_sig_coeff_enabled_flag,
        );
    }
    if let Some(pps) = pps {
        // §7.4.3.5. No partition implies a rectangular slice and
        // pps_single_slice_per_subpic_flag = 1. Raster mode signals
        // the number of covered tiles in each slice header instead.
        prohibit!(g,
            gci_one_tile_per_pic_constraint_flag => pps.tile_count() != 1,
            gci_one_slice_per_pic_constraint_flag => !pps.raster_scan() && pps.address_count() != 1,
            gci_no_rectangular_slice_constraint_flag => !pps.raster_scan(),
            gci_one_slice_per_subpic_constraint_flag => pps.grid.as_ref().and_then(|grid| grid.pps_single_slice_per_subpic_flag) == Some(false),
            gci_no_cu_qp_delta_constraint_flag => pps.pps_cu_qp_delta_enabled_flag,
            gci_no_chroma_qp_offset_constraint_flag => pps.pps_cu_chroma_qp_offset_list_enabled_flag == Some(true),
        );
    }
    None
}
