//! H.266 §§7.4.4.1–2 and A.3. Check each actual picture against all OLSs
//! retaining it. The source splitter needs no additional PPS or slice
//! parsing. Full PPS and slice checks follow on the selected path.
use super::{
    VvcPictureParameters, VvcSequenceHeader, VvcVideoParameters, assembler::TimingOls,
    layers::LayerRules,
};
use crate::{
    VvcCodecError, VvcCodecResult, VvcGeneralConstraints, VvcNaluHeader, VvcNaluType,
    VvcProfileTierLevel,
    params::MAX_TEMPORAL_ID,
    profile::{ProfileFormat, ProfileMode},
};
use std::sync::Arc;
pub(super) mod dci;
pub(super) mod level;

// One bit per enabled SPS/PPS tool, paired with its prohibiting GCI flag.
// Keep the mapping in one place. An SPS can be borrowed by several layers
// with different constraints, or outlive a VPS change.
macro_rules! tools {
    ($s:ident, $p:ident, $x:ident, $pps:ident;
        $($flag:ident => $used:expr,)* ;
        $($extra:ident => $extended:expr,)* ;
        $($grid:ident => $partition:expr,)*
    ) => {
        const NAMES: &[&str] = &[$(stringify!($flag),)* $(stringify!($extra),)* $(stringify!($grid),)*];

        // Annex A.3 also constrains some of these tools, even in the
        // absence of GCI. Both checks use exactly the same enabled bits.
        #[allow(non_camel_case_types)]
        #[repr(u8)]
        enum Tool { $($flag,)* $($extra,)* $($grid,)* SpsMultilayer, FieldSequence, InterSlice }

        impl Tool {
            const fn bit(self, enabled: bool) -> u64 {
                (enabled as u64) << self as u8
            }
        }

        // Keep additional profile facts in the spare bits of the
        // same word. They never occur in the GCI prohibited() mask.
        const _: () = assert!((Tool::InterSlice as usize) < u64::BITS as usize);
        const FIELDS: u64 = Tool::FieldSequence.bit(true);
        const INTER: u64 = Tool::InterSlice.bit(true);
        const SPS_MULTILAYER: u64 = Tool::SpsMultilayer.bit(true);
        const PALETTE: u64 = Tool::gci_no_palette_constraint_flag.bit(true);
        const RANGE_TOOLS: u64 = 0 $(| Tool::$extra.bit(true))*;

        fn enabled($s: &VvcSequenceHeader, picture: Option<&VvcPictureParameters>) -> u64 {
            let $p = &$s.prefix;
            0 $(| Tool::$flag.bit($used))*
                $(| Tool::$extra.bit($s.range_extension.as_ref().is_some_and(|$x| $extended)))*
                $(| Tool::$grid.bit(picture.is_some_and(|$pps| $partition)))*
                | Tool::FieldSequence.bit($s.sps_field_seq_flag)
                | Tool::SpsMultilayer.bit($p.profile_tier_level.as_ref().is_some_and(|ptl| ptl.ptl_multilayer_enabled_flag))
        }

        fn prohibited(g: &VvcGeneralConstraints) -> u64 {
            0 $(| Tool::$flag.bit(g.$flag))*
                $(| Tool::$extra.bit(g.additional.as_ref().is_some_and(|a| a.$extra)))*
                $(| Tool::$grid.bit(g.$grid))*
        }
    };
}

tools! {
    s, p, x, pps;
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
    ;
    gci_no_extended_precision_processing_constraint_flag => x.sps_extended_precision_flag,
    gci_no_ts_residual_coding_rice_constraint_flag => x.sps_ts_residual_coding_rice_present_in_sh_flag == Some(true),
    gci_no_rrc_rice_extension_constraint_flag => x.sps_rrc_rice_extension_flag,
    gci_no_persistent_rice_adaptation_constraint_flag => x.sps_persistent_rice_adaptation_enabled_flag,
    gci_no_reverse_last_sig_coeff_constraint_flag => x.sps_reverse_last_sig_coeff_enabled_flag,
    ;
    // §7.4.3.5. No partition implies a rectangular slice and
    // pps_single_slice_per_subpic_flag = 1. Raster mode signals
    // the number of covered tiles in each slice header instead.
    gci_one_tile_per_pic_constraint_flag => pps.tile_count() != 1,
    gci_one_slice_per_pic_constraint_flag => !pps.raster_scan() && pps.address_count() != 1,
    gci_no_rectangular_slice_constraint_flag => !pps.raster_scan(),
    gci_one_slice_per_subpic_constraint_flag => pps.grid.as_ref().and_then(|grid| grid.pps_single_slice_per_subpic_flag) == Some(false),
    gci_no_cu_qp_delta_constraint_flag => pps.pps_cu_qp_delta_enabled_flag,
    gci_no_chroma_qp_offset_constraint_flag => pps.pps_cu_chroma_qp_offset_list_enabled_flag == Some(true),
}

// Annex A.1, A.3.1–2 and A.3.5 refer to the operation point. A
// decoder's obligation to decode the first picture of some ordinary
// video streams does not make those streams Still Picture streams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PictureLimit {
    #[default]
    Unlimited,
    OneAu,
    Still,
}

impl PictureLimit {
    pub fn for_profile(profile: Option<&VvcProfileTierLevel>) -> Self {
        let Some(ptl) = profile else {
            return Self::Unlimited;
        };
        if matches!(ptl.profile(), Some((_, ProfileMode::Still))) {
            Self::Still
        } else if ptl
            .known_constraints()
            .is_some_and(|g| g.gci_one_au_only_constraint_flag)
        {
            Self::OneAu
        } else {
            Self::Unlimited
        }
    }
}

// Only the checks remaining for a particular picture or slice.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Constraints {
    violation: Option<&'static str>,
    excluded: u16,
    independent: bool,
    no_mixed: bool,
    no_partial_irap: bool,
    all_rap: bool,
    intra_profile: bool,
    embedded: bool,
    pub one_slice: bool,
    pub intra_only: bool,
    pub no_aps: bool,
}

impl Constraints {
    fn new(g: &VvcGeneralConstraints) -> Self {
        use VvcNaluType::*;
        let mut excluded = 0;
        for (kind, forbidden) in [
            (TrailNut, g.gci_no_trail_constraint_flag),
            (StsaNut, g.gci_no_stsa_constraint_flag),
            (RaslNut, g.gci_no_rasl_constraint_flag),
            (RadlNut, g.gci_no_radl_constraint_flag),
            (IdrWRadl, g.gci_no_idr_constraint_flag),
            (IdrNLp, g.gci_no_idr_constraint_flag),
            (CraNut, g.gci_no_cra_constraint_flag),
            // §7.4.3.8. A GDR picture requires sps_gdr_enabled_flag.
            (GdrNut, g.gci_no_gdr_constraint_flag),
        ] {
            if forbidden {
                excluded |= 1 << kind as u8;
            }
        }
        Self {
            violation: None,
            excluded,
            independent: g.gci_all_layers_independent_constraint_flag,
            no_mixed: g.gci_no_mixed_nalu_types_in_pic_constraint_flag,
            no_partial_irap: false,
            intra_profile: false,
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

    fn combine(&mut self, other: Self) {
        self.violation = self.violation.or(other.violation);
        self.excluded |= other.excluded;
        self.independent |= other.independent;
        self.no_mixed |= other.no_mixed;
        self.no_partial_irap |= other.no_partial_irap;
        self.all_rap |= other.all_rap;
        self.intra_profile |= other.intra_profile;
        self.embedded |= other.embedded;
        self.one_slice |= other.one_slice;
        self.intra_only |= other.intra_only;
        self.no_aps |= other.no_aps;
    }

    fn for_picture(mut self, all_independent: bool, immediate: Option<bool>, mixed: bool) -> Self {
        if self.independent && !all_independent {
            self.violation = Some("gci_all_layers_independent_constraint_flag");
        } else if self.no_mixed && mixed {
            self.violation = Some("gci_no_mixed_nalu_types_in_pic_constraint_flag");
        } else if immediate == Some(false) {
            if self.all_rap {
                self.violation = Some("gci_all_rap_pictures_constraint_flag");
            } else if self.intra_profile {
                self.violation = Some("Intra profile requires an IRAP or immediate GDR picture");
            }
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
        check_mixed_irap(self.no_partial_irap, kind.is_irap())?;
        self.check_types(1 << kind as u8, embedded, first)
    }

    fn check_types(&self, kinds: u16, embedded: bool, first: bool) -> VvcCodecResult<()> {
        if self.excluded & kinds != 0 {
            return Err(VvcCodecError::picture(
                if self.excluded & kinds & (1 << VvcNaluType::GdrNut as u8) != 0 {
                    "gci_no_gdr_constraint_flag"
                } else {
                    "VCL NAL type excluded by general constraints"
                },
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

// Limits are coded as reductions. The maximum reduction and the union
// of prohibitions enforce every applicable PTL, regardless of OLS order.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    prohibited: u64,
    depth: u8,
    chroma: u8,
    ctu: u8,
    slice: Constraints,
    // Keep the Annex A constraints separate so failures do not name
    // GCI fields that are absent or satisfy the signalled limits.
    profile_depth: u8,
    simple_chroma: bool,
    no_range_tools: bool,
    single_layer_sps: bool,
}

impl Limits {
    fn for_profile(ptl: &VvcProfileTierLevel) -> Option<Self> {
        let (format, mode) = ptl.profile()?;
        Some(Self::new(format, mode, ptl.constraints.as_ref()))
    }

    fn new(format: ProfileFormat, mode: ProfileMode, gci: Option<&VvcGeneralConstraints>) -> Self {
        use ProfileFormat::*;
        let mut limits = Self::default();
        if let Some(g) = gci {
            limits.prohibited = prohibited(g);
            limits.depth = g.gci_sixteen_minus_max_bitdepth_constraint_idc;
            limits.chroma = g.gci_three_minus_max_chroma_format_constraint_idc;
            limits.ctu = g.gci_three_minus_max_log2_ctu_size_constraint_idc;
            limits.slice = Constraints::new(g);
        }
        // §§A.3.1–5, Table A.1. The multilayer flag here belongs
        // to each referenced SPS, not to the VPS or DCI candidate.
        limits.single_layer_sps = mode != ProfileMode::Multilayer;
        limits.profile_depth = match format {
            Main10 | Main10_444 => 16 - 10,
            Main12 | Main12_444 => 16 - 12,
            Main16_444 => 0,
        };
        limits.simple_chroma = matches!(format, Main10 | Main12);
        limits.no_range_tools = format == Main12;
        limits.slice.intra_profile = mode == ProfileMode::Intra;
        limits
    }

    fn combine(&mut self, other: Self) {
        self.prohibited |= other.prohibited;
        self.depth = self.depth.max(other.depth);
        self.chroma = self.chroma.max(other.chroma);
        self.ctu = self.ctu.max(other.ctu);
        self.slice.combine(other.slice);
        self.profile_depth = self.profile_depth.max(other.profile_depth);
        self.simple_chroma |= other.simple_chroma;
        self.no_range_tools |= other.no_range_tools;
        self.single_layer_sps |= other.single_layer_sps;
    }
}

// §C.6 steps 2–4. Index zero covers immediate refresh even when the
// layer has no ordinary sublayers. Index t+1 covers ordinary TID t.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub(super) struct MultiLayerLimits(Scope);

#[derive(Default, Debug, Clone, PartialEq, Eq)]
enum Scope {
    #[default]
    None,
    // A shared profile with no GCI needs only the union of its
    // temporal cutoffs, even when it applies to several OLSs.
    Profile(ProfileFormat, ProfileMode, u8),
    Indexed(Box<[Limits; MAX_TEMPORAL_ID as usize + 2]>),
}

impl MultiLayerLimits {
    pub fn include(&mut self, sublayers: u8, ptl: &VvcProfileTierLevel) {
        let Some((format, mode)) = ptl.profile() else {
            return;
        };
        let gci = ptl.constraints.as_ref();
        let include = |slots: &mut [Limits]| {
            let limits = Limits::new(format, mode, gci);
            for slot in slots.iter_mut().take(usize::from(sublayers) + 1) {
                slot.combine(limits);
            }
        };
        match &mut self.0 {
            Scope::None if gci.is_none() => {
                self.0 = Scope::Profile(format, mode, sublayers);
            }
            Scope::Profile(f, m, n) if gci.is_none() && (*f, *m) == (format, mode) => {
                *n = (*n).max(sublayers);
            }
            Scope::Indexed(slots) => include(slots.as_mut()),
            _ => {
                let mut slots = Box::new(std::array::from_fn(|i| self.get(i).unwrap_or_default()));
                include(slots.as_mut());
                self.0 = Scope::Indexed(slots);
            }
        }
    }

    fn get(&self, index: usize) -> Option<Limits> {
        match &self.0 {
            Scope::Profile(f, m, n) if index <= usize::from(*n) => Some(Limits::new(*f, *m, None)),
            Scope::Indexed(slots) => slots.get(index).copied(),
            _ => None,
        }
    }

    pub fn retained_bytes(&self) -> usize {
        match &self.0 {
            Scope::Indexed(slots) => size_of_val(slots.as_ref()),
            _ => 0,
        }
    }
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct BoundConstraints {
    pub single: Constraints,
    levels: level::SingleLayer,
    evidence: dci::Evidence,
}

impl BoundConstraints {
    pub fn new(s: &VvcSequenceHeader, pps: Option<&VvcPictureParameters>) -> Self {
        let own = s
            .prefix
            .profile_tier_level
            .as_deref()
            .and_then(Limits::for_profile);
        // A DCI may arrive after this SPS is first used, even in a
        // single-layer stream without a VPS or explicit SPS constraints.
        let partition = level::Partition::bound(s, pps);
        let mut bound = Self {
            single: Constraints::default(),
            levels: level::SingleLayer::bound(s, &partition),
            evidence: dci::Evidence::bound(s, pps, partition.minimum()),
        };
        if let Some(limits) = own {
            bound.single = bound.evidence.check(&limits);
        }
        bound
    }

    pub fn evidence(&self, tid: u8) -> dci::Evidence {
        self.evidence.with_level(self.levels.required(tid))
    }

    pub fn check_selected_level(&self, htid: u8, external: bool) -> VvcCodecResult<()> {
        if let Some(reason) = self.levels.selected(htid, external) {
            return Err(VvcCodecError::picture(reason));
        }
        Ok(())
    }

    pub fn for_picture(
        &self,
        rules: &LayerRules,
        tid: u8,
        immediate: bool,
        mixed: bool,
    ) -> Constraints {
        let mut result = if rules.sps_in_scope(tid, immediate) {
            let mut single = self.single;
            single.violation = single.violation.or_else(|| self.levels.witnessed(tid));
            single
        } else {
            Constraints::default()
        };
        let index = if immediate { 0 } else { usize::from(tid) + 1 };
        if let Some(limits) = rules.multilayer_limits.get(index) {
            result.combine(self.evidence.check(&limits));
        }
        result.no_partial_irap = mixed && rules.no_mixed_irap;
        result.for_picture(rules.all_independent, Some(immediate), mixed)
    }
}

fn check_mixed_irap(forbidden: bool, has_irap: bool) -> VvcCodecResult<()> {
    if forbidden && has_irap {
        return Err(VvcCodecError::picture(
            "mixed IRAP slice at a zero inter-layer temporal limit",
        ));
    }
    Ok(())
}

// External §C.6 extraction knows the active VPS but not the referenced
// SPS/PPS. Retain only slice restrictions, not parameter sets or GCI
// extensions. Cloning a plan shares this one bounded entry per OLS.
#[derive(Default, Debug, Clone)]
pub(super) struct ExternalLimits {
    profiles: Option<Arc<[Constraints]>>,
    no_mixed_irap: u64,
    dependent: bool,
}

impl ExternalLimits {
    pub fn new(video: &VvcVideoParameters) -> Self {
        let mut no_mixed_irap = 0;
        for j in 0..video.additional_layers.len() {
            if video.forbids_mixed_irap(j) {
                no_mixed_irap |= super::layers::bit(video.layer_id(j).expect("VPS layer index"));
            }
        }
        let dependent = video.prefix.vps_all_independent_layers_flag == Some(false);
        if !video.profiles.iter().any(|p| {
            p.profile_tier_level.known_constraints().is_some()
                || matches!(
                    p.profile_tier_level.profile(),
                    Some((_, ProfileMode::Intra))
                )
        }) {
            return Self {
                no_mixed_irap,
                dependent,
                ..Self::default()
            };
        }
        let profiles = (0..video.output_layer_sets.len())
            .map(|i| {
                video
                    .profile_for_ols(i)
                    .and_then(Limits::for_profile)
                    .map(|limits| limits.slice)
                    .unwrap_or_default()
            })
            .collect();
        Self {
            profiles: Some(profiles),
            no_mixed_irap,
            dependent,
        }
    }

    // Without an active PPS the second distinct type is the first proof
    // of mixing. The IRAP slice may come on either side of that boundary.
    pub fn check_mixed(&self, h: VvcNaluHeader, other: VvcNaluType) -> VvcCodecResult<()> {
        check_mixed_irap(
            self.no_mixed_irap & super::layers::bit(h.nuh_layer_id) != 0,
            h.nal_unit_type.is_irap() || other.is_irap(),
        )
    }

    // Fold once per PU, even if many slices alternate between TRAIL and
    // IRAP. §C.6 step 4 keeps an IRAP NAL at a zero sublayer threshold.
    pub fn picture(&self, ols: &TimingOls, h: VvcNaluHeader) -> ExternalPicture {
        let checks = |immediate| {
            let mut c = Constraints::default();
            let Some(profiles) = self.profiles.as_deref() else {
                return c;
            };
            for (i, _) in ols.picture_profiles(h.nuh_layer_id, h.temporal_id(), immediate) {
                c.combine(profiles[i]);
            }
            c
        };
        let ordinary = checks(false);
        ExternalPicture {
            ordinary,
            irap: if h.temporal_id() == 0 {
                checks(true)
            } else {
                ordinary
            },
            all_independent: !self.dependent,
        }
    }
}

pub(super) struct ExternalPicture {
    ordinary: Constraints,
    irap: Constraints,
    all_independent: bool,
}

impl ExternalPicture {
    pub fn check(
        &self,
        kind: VvcNaluType,
        embedded: bool,
        previous: Option<VvcNaluType>,
    ) -> VvcCodecResult<dci::Evidence> {
        let mixed = previous.is_some_and(|last| last != kind);
        // A GDR header alone cannot establish ph_recovery_poc_cnt. Check
        // only OLSs retaining it even for a nonzero recovery count.
        let (limits, immediate) = match kind {
            VvcNaluType::GdrNut => (self.ordinary, None),
            _ if kind.is_irap() => (self.irap, Some(!mixed)),
            _ => (self.ordinary, Some(false)),
        };
        limits
            .for_picture(self.all_independent, immediate, mixed)
            .check_slice(kind, embedded, previous.is_none())?;
        Ok(dci::Evidence::default().picture(self.all_independent, mixed, immediate))
    }
}
