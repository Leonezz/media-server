//! H.266 V4 §§7.4.3.1, 7.4.3.3–6 and 7.4.4.1. Layer ID, VPS index and direct-reference
//! index have different domains. Keep the mapping in the codec.
use super::{
    VvcVideoParameters, VvcVpsProfile, assembler::TimingOls, constraints::MultiLayerLimits,
};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType,
    VvcSpsPrefix, VvcSyntax,
};
use bytes::Bytes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcDirectReference {
    pub layer_id: VvcLayerId,
    /// Exclusive ordinary temporal limit. Zero still permits IRAP and GDR
    /// pictures with ph_recovery_poc_cnt equal to zero (§8.3.2).
    pub max_tid_plus1: u8,
}

pub(super) fn bit(layer: VvcLayerId) -> u64 {
    1u64 << layer.get()
}

// §C.6 step 4. A count of zero still keeps an immediate refresh,
// whereas an absent layer contributes no pictures at all.
pub(super) fn immediate_refresh(kind: VvcNaluType, mixed: bool, recovery: Option<u32>) -> bool {
    !mixed && (kind.is_irap() || (kind == VvcNaluType::GdrNut && recovery == Some(0)))
}

pub(super) fn included(count: Option<u8>, tid: u8, immediate: bool) -> bool {
    count.is_some_and(|n| immediate || tid < n)
}

/// §§7.4.3.1 and 7.4.4.1. The two constraints must be satisfied by
/// one PTL per OLS per CVS. Separate OLSs may use different PTLs.
#[derive(Clone, Copy, Default)]
struct ProfileFeatures {
    fields: bool,
    multilayer: bool,
    together: bool,
}

impl ProfileFeatures {
    fn include(&mut self, fields: bool, multilayer: bool) {
        self.fields |= fields;
        self.multilayer |= multilayer;
        self.together |= fields && multilayer;
    }

    fn check(self, used: Self) -> VvcCodecResult<()> {
        let reason = if used.fields && !self.fields {
            "field picture excluded by every DCI profile"
        } else if used.multilayer && !self.multilayer {
            "multiple layers in one OLS excluded by every DCI profile"
        } else if used.together && !self.together {
            "no DCI profile permits both fields and multiple layers in one OLS"
        } else {
            return Ok(());
        };
        Err(VvcCodecError::picture(reason))
    }
}

/// Keep one bounded DCI and the requirements of already observed OLSs,
/// including those before a repeated DCI at a random-access start.
#[derive(Clone, Default)]
pub(super) struct DciProfiles {
    declared: Option<(Bytes, ProfileFeatures)>,
    used: ProfileFeatures,
}

impl DciProfiles {
    pub fn observe(&mut self, nal: &VvcNalUnit) -> VvcCodecResult<()> {
        // A small NAL may be a slice of a much larger transport record.
        self.observe_with(nal, |payload| Bytes::copy_from_slice(payload))
    }

    pub fn observe_with(
        &mut self,
        nal: &VvcNalUnit,
        retain: impl FnOnce(&Bytes) -> Bytes,
    ) -> VvcCodecResult<()> {
        let VvcSyntax::Dci(dci) = nal.syntax() else {
            return Ok(());
        };
        // §§7.4.2.1–2, 7.4.3.1. Compare the entire validated payload
        // including extensions. DCI nuh_layer_id is unconstrained.
        if let Some((payload, _)) = &self.declared {
            if payload != nal.payload() {
                return Err(VvcCodecError::picture("DCI changed within a bitstream"));
            }
            return Ok(());
        }
        super::config::check_budget(nal.encoded_len())?;
        let mut supported = ProfileFeatures::default();
        for p in &dci.profile_tier_levels {
            supported.include(
                !p.ptl_frame_only_constraint_flag,
                p.ptl_multilayer_enabled_flag,
            );
        }
        supported.check(self.used)?;
        self.declared = Some((retain(nal.payload()), supported));
        Ok(())
    }

    pub fn require(&mut self, fields: bool, multilayer: bool) -> VvcCodecResult<()> {
        self.used.include(fields, multilayer);
        if let Some((_, supported)) = &self.declared {
            supported.check(self.used)?;
        }
        Ok(())
    }
}

/// VCL evidence for one OLS within one CVS. Membership in the VPS
/// alone does not prove any slice in the layer is present (§7.4.4.1).
#[derive(Default, Clone)]
struct OlsPictures {
    first: Option<VvcLayerId>,
    multilayer: bool,
    fields: bool,
}

#[derive(Default)]
pub(super) struct SourceProfiles {
    pub dci: DciProfiles,
    pictures: Vec<OlsPictures>,
}

impl SourceProfiles {
    pub fn start_cvs(&mut self, layers: u64, ols: &TimingOls) {
        self.pictures.clear();
        if !layers.is_power_of_two() {
            // One small entry per OLS, bounded by vps_num_output_layer_sets_minus2.
            self.pictures.resize(ols.count(), OlsPictures::default());
        }
    }

    pub fn check_picture(
        &mut self,
        ols: &TimingOls,
        header: VvcNaluHeader,
        immediate: bool,
        fields: bool,
    ) -> VvcCodecResult<()> {
        let layer = header.nuh_layer_id;
        let mut applicable = ols.picture_profiles(layer, header.temporal_id(), immediate);
        if self.pictures.is_empty() {
            // Single-layer CVS, even when a larger VPS was supplied.
            return self
                .dci
                .require(fields && applicable.next().is_some(), false);
        }
        for (index, multilayer_enabled) in applicable {
            let scope = &mut self.pictures[index];
            scope.multilayer |= *scope.first.get_or_insert(layer) != layer;
            scope.fields |= fields;
            if scope.multilayer && !multilayer_enabled {
                return Err(VvcCodecError::picture(
                    "multiple layers excluded by VPS profile",
                ));
            }
            self.dci.require(scope.fields, scope.multilayer)?;
        }
        Ok(())
    }
}

/// Layer-local part of a VPS. The two masks use physical nuh_layer_id bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LayerRules {
    pub id: VvcLayerId,
    pub direct: Box<[VvcDirectReference]>,
    pub dependencies: u64,
    sources: u64,
    single_layer_sublayers: Option<u8>,
    pub(super) all_independent: bool,
    pub(super) no_mixed_irap: bool,
    frame_only_sublayers: Option<u8>,
    pub(super) multilayer_limits: MultiLayerLimits,
}

impl LayerRules {
    pub fn single(id: VvcLayerId) -> Self {
        Self {
            id,
            direct: Box::new([]),
            dependencies: 0,
            sources: bit(id),
            single_layer_sublayers: Some(crate::params::MAX_TEMPORAL_ID + 1),
            all_independent: true,
            no_mixed_irap: false,
            frame_only_sublayers: None,
            multilayer_limits: MultiLayerLimits::default(),
        }
    }

    pub fn independent(&self) -> bool {
        self.direct.is_empty()
    }

    pub(super) fn sps_in_scope(&self, tid: u8, immediate: bool) -> bool {
        self.independent() && included(self.single_layer_sublayers, tid, immediate)
    }

    // §7.4.4.1. The SPS PTL describes the independent layer's own
    // single-layer OLS, not every PU borrowing its parameter set.
    pub fn check_field_sps(&self, sps: &VvcSpsPrefix) -> VvcCodecResult<()> {
        if self.single_layer_sublayers.is_some()
            && self.independent()
            && sps
                .profile_tier_level
                .as_ref()
                .is_some_and(|p| p.ptl_frame_only_constraint_flag)
        {
            return Err(VvcCodecError::picture(
                "field sequence excluded by SPS profile",
            ));
        }
        Ok(())
    }

    pub fn check_field_picture(&self, tid: u8, immediate: bool) -> VvcCodecResult<()> {
        if included(self.frame_only_sublayers, tid, immediate) {
            return Err(VvcCodecError::picture(
                "field picture excluded by VPS profile",
            ));
        }
        Ok(())
    }

    pub fn permits(&self, source: VvcLayerId) -> bool {
        self.sources & bit(source) != 0
    }

    pub fn allows_aps(&self, source: VvcLayerId, tid: u8) -> bool {
        self.permits(source)
            && self.direct.iter().all(|edge| {
                edge.layer_id != source || edge.max_tid_plus1 == 0 || tid < edge.max_tid_plus1
            })
    }

    pub fn validate(&self, sps: VvcLayerId, pps: VvcLayerId, inter: bool) -> VvcCodecResult<()> {
        if !self.permits(sps) || !self.permits(pps) || (self.independent() && self.id != sps) {
            return Err(VvcCodecError::picture(
                "parameter sets outside referencing layer's OLSs",
            ));
        }
        if self.independent() && inter {
            return Err(VvcCodecError::picture(
                "inter-layer prediction in independent layer",
            ));
        }
        Ok(())
    }
}

// §§7.4.3.3–4. All single-layer OLSs for a layer require the same
// PTL. A conflict matters only if this layer actually references an SPS.
enum SingleProfile {
    Absent,
    Index(u8),
    Conflict,
}

// Index into the active VPS profiles plus the intersection of the DPB
// limits of every multi-layer OLS containing this layer, including as
// a reference. No individual OLS or temporal sublayer is selected here.
pub(super) struct LayerBinding {
    pub rules: LayerRules,
    profile: SingleProfile,
    max_tid: u8,
    width: u32,
    height: u32,
    chroma: u8,
    depth_minus8: u8,
}

impl LayerBinding {
    pub fn check_sps(
        &self,
        profiles: &[VvcVpsProfile],
        sps: &VvcSpsPrefix,
        depth_minus8: u8,
    ) -> VvcCodecResult<()> {
        if sps.sps_max_sublayers_minus1 > self.max_tid {
            return Err(VvcCodecError::picture("VPS/SPS temporal limit mismatch"));
        }
        let matches = match self.profile {
            SingleProfile::Absent => true,
            SingleProfile::Conflict => false,
            SingleProfile::Index(i) => sps
                .profile_tier_level
                .as_deref()
                .is_some_and(|p| p.matches_ols(&profiles[usize::from(i)].profile_tier_level)),
        };
        if !matches {
            return Err(VvcCodecError::picture(
                "VPS and SPS profile-tier-level differ",
            ));
        }
        if sps.sps_pic_width_max_in_luma_samples > self.width
            || sps.sps_pic_height_max_in_luma_samples > self.height
            || sps.sps_chroma_format_idc as u8 > self.chroma
            || depth_minus8 > self.depth_minus8
        {
            return Err(VvcCodecError::picture(
                "SPS exceeds multi-layer OLS DPB limits",
            ));
        }
        Ok(())
    }
}

impl VvcVideoParameters {
    // §7.4.2.2 uses the actual [i][j] limit on any higher layer,
    // not the transitive or maximum sublayer count derived for an OLS.
    // Absent limits infer vps_max_sublayers_minus1 + 1 (§7.4.3.3).
    pub(super) fn forbids_mixed_irap(&self, j: usize) -> bool {
        self.additional_layers[j..].iter().any(|higher| {
            higher.references.get(j).is_some_and(|edge| {
                edge.vps_direct_ref_layer_flag && edge.vps_max_tid_il_ref_pics_plus1 == Some(0)
            })
        })
    }

    pub(super) fn layer_binding(&self, id: VvcLayerId) -> VvcCodecResult<LayerBinding> {
        let index = (0..=self.additional_layers.len())
            .find(|&i| self.layer_id(i) == Some(id))
            .ok_or_else(|| VvcCodecError::picture("picture layer absent from VPS"))?;
        // Eq. (28). Iteration order determines DirectRefLayerIdx. Include
        // transitive dependencies only in the POC inheritance mask.
        let mut dependencies = [0u64; VvcLayerId::MAX_ASSIGNED as usize + 1];
        let mut direct = Vec::new();
        for (i, layer) in self.additional_layers[..index].iter().enumerate() {
            for (j, reference) in layer.references.iter().enumerate() {
                if reference.vps_direct_ref_layer_flag {
                    let layer_id = self.layer_id(j).expect("earlier VPS layer");
                    dependencies[i + 1] |= bit(layer_id) | dependencies[j];
                    if i + 1 == index {
                        direct.push(VvcDirectReference {
                            layer_id,
                            max_tid_plus1: reference
                                .vps_max_tid_il_ref_pics_plus1
                                .unwrap_or(self.prefix.vps_max_sublayers_minus1 + 1),
                        });
                    }
                }
            }
        }
        // A lower parameter-set layer must be included in *every* OLS
        // containing the VCL layer, including OLSs other than the target.
        let mut sources = bit(id);
        for j in 0..index {
            if self
                .output_layer_sets
                .iter()
                .all(|ols| ols.sublayers[index].is_none() || ols.sublayers[j].is_some())
            {
                sources |= bit(self.layer_id(j).expect("earlier VPS layer"));
            }
        }
        // §§7.4.3.3, 7.4.4.1. Frame-only PTLs constrain the union of
        // their OLSs, including reference layers. Temporal limits are
        // nested, so their union only needs the largest applicable count.
        let mut single_layer_sublayers = None;
        let mut frame_only_sublayers = None;
        let mut profile = SingleProfile::Absent;
        let mut multilayer_limits = MultiLayerLimits::default();
        let (mut width, mut height) = (u32::MAX, u32::MAX);
        let (mut chroma, mut depth_minus8) = (u8::MAX, u8::MAX);
        for ols in &self.output_layer_sets {
            if let Some(n) = ols.sublayers[index] {
                let ptl = &self.profiles[usize::from(ols.vps_ols_ptl_idx)].profile_tier_level;
                if let Some(dpb) = ols.dpb {
                    if let Some(g) = ptl.known_constraints() {
                        multilayer_limits.include(n, g);
                    }
                    width = width.min(dpb.vps_ols_dpb_pic_width);
                    height = height.min(dpb.vps_ols_dpb_pic_height);
                    chroma = chroma.min(dpb.vps_ols_dpb_chroma_format as u8);
                    depth_minus8 = depth_minus8.min(dpb.vps_ols_dpb_bitdepth_minus8);
                } else {
                    single_layer_sublayers = single_layer_sublayers.max(Some(n));
                    match profile {
                        SingleProfile::Absent => {
                            profile = SingleProfile::Index(ols.vps_ols_ptl_idx)
                        }
                        SingleProfile::Index(i)
                            if i != ols.vps_ols_ptl_idx
                                && !ptl.matches_ols(
                                    &self.profiles[usize::from(i)].profile_tier_level,
                                ) =>
                        {
                            profile = SingleProfile::Conflict
                        }
                        _ => {}
                    }
                }
                if ptl.ptl_frame_only_constraint_flag {
                    frame_only_sublayers = frame_only_sublayers.max(Some(n));
                }
            }
        }
        let rules = LayerRules {
            id,
            direct: direct.into_boxed_slice(),
            dependencies: dependencies[index],
            sources,
            single_layer_sublayers,
            all_independent: self.prefix.vps_all_independent_layers_flag.unwrap_or(true),
            no_mixed_irap: self.forbids_mixed_irap(index),
            frame_only_sublayers,
            multilayer_limits,
        };
        Ok(LayerBinding {
            rules,
            profile,
            max_tid: self.prefix.vps_max_sublayers_minus1,
            width,
            height,
            chroma,
            depth_minus8,
        })
    }
}
