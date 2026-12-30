//! Complete VPS inspection (H.266 V4 §§7.3.2.3 and 7.4.3.3). A valid
//! multi-layer description does not enable multi-layer AU assembly.
mod layers;
pub use layers::{VvcLayerReference, VvcOlsMode, VvcOutputLayerSet, VvcVpsLayer};

use super::{VvcDpbParameters, VvcGeneralTimingHrd, VvcHrdSublayer, extension_bits};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcProfileTierLevel, VvcVpsPrefix,
    params::{bounded_bits, bounded_ue, ue32},
    profile::zero,
    syntax::trailing_bits,
};
use wire_codec::{
    BitCursor, ByteCursor, FieldSpec, RbspByteCursor, StructSchema, WireInspect, WireSchema,
};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "profile", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
pub struct VvcVpsProfile {
    /// Signal profile and tier explicitly, inferred true for the first PTL.
    #[wire(domain = Flag)]
    pub vps_pt_present_flag: bool,
    /// Highest temporal sublayer covered by this PTL.
    #[wire(domain = Numeric)]
    pub vps_ptl_max_tid: u8,
    #[wire(skip)]
    pub profile_tier_level: VvcProfileTierLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dpb", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
pub struct VvcVpsDpb {
    /// Highest temporal sublayer covered by this DPB table.
    #[wire(domain = Numeric)]
    pub vps_dpb_max_tid: u8,
    #[wire(skip)]
    pub sublayers: Vec<VvcDpbParameters>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ols_dpb", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
pub struct VvcOlsDpb {
    /// Maximum coded picture width in luma samples.
    #[wire(domain = Numeric)]
    pub vps_ols_dpb_pic_width: u32,
    /// Maximum coded picture height in luma samples.
    #[wire(domain = Numeric)]
    pub vps_ols_dpb_pic_height: u32,
    /// Highest permitted chroma format.
    #[wire(values = VvcChromaFormat)]
    pub vps_ols_dpb_chroma_format: VvcChromaFormat,
    /// Highest permitted sample depth minus eight.
    #[wire(domain = Numeric)]
    pub vps_ols_dpb_bitdepth_minus8: u8,
    /// Effective index into the VPS DPB tables.
    #[wire(domain = Numeric)]
    pub vps_ols_dpb_params_idx: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "timing", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
#[wire_scope(
    ols_timing_hrd_parameters,
    doc = "Sublayer timing and CPB schedules.",
    syntax = "7.3.5.2",
    semantics = "7.4.6.2"
)]
pub struct VvcVpsTiming {
    /// Highest temporal sublayer covered by these timing parameters.
    #[wire(domain = Numeric)]
    pub vps_hrd_max_tid: u8,
    #[wire(skip)]
    pub sublayers: Vec<VvcHrdSublayer>,
}

/// A VPS holds at most 56 layers, 257 output layer sets, and 256 PTL,
/// DPB or timing records. No storage is sized from picture dimensions.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "video_parameter_set_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
#[wire_scope(rbsp, doc = "Video parameter set RBSP.")]
#[wire_scope(ols_profile, doc = "Explicit PTL index in OLS order.")]
#[wire_scope(ols_timing, doc = "Explicit timing index in multi-layer OLS order.")]
#[wire_transient(
    vps_num_output_layer_sets_minus2,
    domain = Numeric,
    doc = "Number of output layer sets minus two."
)]
#[wire_transient(
    vps_num_ptls_minus1,
    domain = Numeric,
    doc = "Number of profile-tier-level structures minus one."
)]
#[wire_transient(
    vps_ptl_alignment_zero_bit,
    domain = Reserved,
    doc = "Zero padding before profile-tier-level."
)]
#[wire_transient(
    vps_num_dpb_params_minus1,
    domain = Numeric,
    doc = "Number of DPB parameter tables minus one."
)]
#[wire_transient(
    vps_timing_hrd_params_present_flag,
    domain = Flag,
    doc = "Timing and HRD parameters follow."
)]
#[wire_transient(
    vps_num_ols_timing_hrd_params_minus1,
    domain = Numeric,
    doc = "Number of OLS timing tables minus one."
)]
#[wire_opaque(vps_extension_data_flag, doc = "Reserved VPS extension data bits.")]
pub struct VvcVideoParameters {
    #[wire(skip)]
    pub prefix: VvcVpsPrefix,
    /// Layers 1 through vps_max_layers_minus1. Layer 0 is in the prefix.
    #[wire(skip)]
    pub additional_layers: Vec<VvcVpsLayer>,
    /// Effective flag selecting a separate output layer set for every layer.
    #[wire(domain = Flag)]
    pub vps_each_layer_is_an_ols_flag: bool,
    /// Output layer selection mode when layers are grouped.
    #[wire(values = VvcOlsMode)]
    pub vps_ols_mode_idc: Option<VvcOlsMode>,
    #[wire(skip)]
    pub output_layer_sets: Vec<VvcOutputLayerSet>,
    #[wire(skip)]
    pub profiles: Vec<VvcVpsProfile>,
    /// All temporal sublayers carry explicit DPB parameters.
    #[wire(domain = Flag)]
    pub vps_sublayer_dpb_params_present_flag: Option<bool>,
    #[wire(skip)]
    pub dpb_parameters: Vec<VvcVpsDpb>,
    #[wire(skip)]
    pub general_timing_hrd: Option<VvcGeneralTimingHrd>,
    /// All temporal sublayers carry explicit HRD timing.
    #[wire(domain = Flag)]
    pub vps_sublayer_cpb_params_present_flag: Option<bool>,
    #[wire(skip)]
    pub timing_parameters: Vec<VvcVpsTiming>,
    /// VPS extension syntax is present.
    #[wire(domain = Flag)]
    pub vps_extension_flag: bool,
    #[wire(skip)]
    pub extension_data_bits: u32,
}

fn max_tid(b: &mut impl BitCursor, f: FieldSpec, p: VvcVpsPrefix) -> VvcCodecResult<u8> {
    if p.vps_default_ptl_dpb_hrd_max_tid_flag == Some(false) {
        bounded_bits(b, f, 3, p.vps_max_sublayers_minus1)
    } else {
        Ok(p.vps_max_sublayers_minus1)
    }
}

// The same inference rule applies to PTL, DPB and HRD. PTL uses u(8),
// whereas the DPB and HRD table indices use ue(v).
fn inferred_index(index: usize, count: usize, sets: usize) -> Option<u8> {
    if count == 1 {
        Some(0)
    } else if count == sets {
        Some(index as u8)
    } else {
        None
    }
}

fn require_all_used(used: &[bool]) -> VvcCodecResult<()> {
    if used.contains(&false) {
        return Err(VvcCodecError::picture("unreferenced VPS parameter table"));
    }
    Ok(())
}

impl VvcVpsProfile {
    fn decode(
        b: &mut impl BitCursor,
        p: VvcVpsPrefix,
        ols_count: usize,
    ) -> VvcCodecResult<Vec<Self>> {
        let f = &Self::F;
        let v = &VvcVideoParameters::F;
        let count = if p.vps_max_layers_minus1 == 0 {
            1
        } else {
            let max = (ols_count - 1).min(usize::from(u8::MAX)) as u8;
            usize::from(bounded_bits(b, v.vps_num_ptls_minus1, 8, max)?) + 1
        };
        let mut details = Vec::with_capacity(count);
        for i in 0..count {
            if i == 0 && p.vps_default_ptl_dpb_hrd_max_tid_flag != Some(false) {
                details.push((true, p.vps_max_sublayers_minus1));
                continue;
            }
            details.push(b.scope_indexed(Self::SCHEMA.root, i as u32, |b| {
                let present = i == 0 || b.bit(f.vps_pt_present_flag)?;
                let tid = max_tid(b, f.vps_ptl_max_tid, p)?;
                Ok::<_, VvcCodecError>((present, tid))
            })?);
        }
        while !b.is_byte_aligned() {
            zero(b, v.vps_ptl_alignment_zero_bit)?;
        }
        let mut profiles: Vec<Self> = Vec::with_capacity(count);
        for (i, (present, tid)) in details.into_iter().enumerate() {
            let previous = if present {
                None
            } else {
                profiles.last().map(|v| &v.profile_tier_level)
            };
            let ptl = b.scope_indexed(VvcProfileTierLevel::SCHEMA.root, i as u32, |b| {
                VvcProfileTierLevel::decode_or_inherit(b, tid, previous)
            })?;
            profiles.push(Self {
                vps_pt_present_flag: present,
                vps_ptl_max_tid: tid,
                profile_tier_level: ptl,
            });
        }
        Ok(profiles)
    }
}

impl VvcOlsDpb {
    fn decode(
        b: &mut impl BitCursor,
        index: usize,
        sets: usize,
        tables: &[VvcVpsDpb],
        ptl_tid: u8,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let width = ue32(b, f.vps_ols_dpb_pic_width)?;
        let height = ue32(b, f.vps_ols_dpb_pic_height)?;
        let chroma = VvcChromaFormat::decode(b, f.vps_ols_dpb_chroma_format)?;
        let depth = bounded_ue(b, f.vps_ols_dpb_bitdepth_minus8, 8)?;
        let field = f.vps_ols_dpb_params_idx;
        let table = match inferred_index(index, tables.len(), sets) {
            Some(i) => i,
            None => bounded_ue(b, field, (tables.len() - 1) as u8)?,
        };
        if tables[usize::from(table)].vps_dpb_max_tid < ptl_tid {
            return Err(VvcCodecError::picture(
                "VPS DPB temporal limit below OLS PTL",
            ));
        }
        Ok(Self {
            vps_ols_dpb_pic_width: width,
            vps_ols_dpb_pic_height: height,
            vps_ols_dpb_chroma_format: chroma,
            vps_ols_dpb_bitdepth_minus8: depth,
            vps_ols_dpb_params_idx: table,
        })
    }
}

impl VvcVideoParameters {
    /// Resolve a VPS layer index to its actual NAL layer identifier.
    pub fn layer_id(&self, index: usize) -> Option<VvcLayerId> {
        if index == 0 {
            Some(self.prefix.vps_layer_id)
        } else {
            self.additional_layers
                .get(index - 1)
                .map(|v| v.vps_layer_id)
        }
    }

    /// Select the profile-tier-level applicable to a particular OLS.
    pub fn profile_for_ols(&self, index: usize) -> Option<&VvcProfileTierLevel> {
        let profile = self.output_layer_sets.get(index)?.vps_ols_ptl_idx;
        self.profiles
            .get(usize::from(profile))
            .map(|v| &v.profile_tier_level)
    }

    fn decode(b: &mut impl RbspByteCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let prefix = b.scope(VvcVpsPrefix::SCHEMA.root, VvcVpsPrefix::decode)?;
        let additional_layers = VvcVpsLayer::decode(b, &prefix)?;
        let independent = prefix.vps_all_independent_layers_flag.unwrap_or(true);
        let each = prefix.vps_max_layers_minus1 == 0
            || (independent && b.bit(f.vps_each_layer_is_an_ols_flag)?);
        let mode = if each {
            None
        } else if independent {
            Some(VvcOlsMode::Explicit)
        } else {
            Some(b.try_map_bits(f.vps_ols_mode_idc, 2, |v| match v {
                0 => Ok(VvcOlsMode::Highest),
                1 => Ok(VvcOlsMode::All),
                2 => Ok(VvcOlsMode::Explicit),
                _ => Err(VvcCodecError::unsupported(
                    "reserved VPS output layer set mode",
                )),
            })?)
        };
        let layers = additional_layers.len() + 1;
        let count = if mode == Some(VvcOlsMode::Explicit) {
            usize::from(b.u8_bits(f.vps_num_output_layer_sets_minus2, 8)?) + 2
        } else {
            layers
        };
        let outputs = (0..count)
            .map(|i| VvcOutputLayerSet::outputs(b, i, layers, mode))
            .collect::<VvcCodecResult<Vec<_>>>()?;
        let profiles = VvcVpsProfile::decode(b, prefix, count)?;
        let mut covered = vec![false; layers];
        let mut used = vec![false; profiles.len()];
        let mut output_layer_sets = Vec::with_capacity(count);
        for (i, flags) in outputs.into_iter().enumerate() {
            let idx = match inferred_index(i, profiles.len(), count) {
                Some(id) => id,
                None => b.scope_indexed(f.ols_profile, i as u32, |b| {
                    bounded_bits(
                        b,
                        VvcOutputLayerSet::F.vps_ols_ptl_idx,
                        8,
                        (profiles.len() - 1) as u8,
                    )
                })?,
            };
            let tid = profiles[usize::from(idx)].vps_ptl_max_tid;
            used[usize::from(idx)] = true;
            let ols = VvcOutputLayerSet::resolve(flags, mode, &additional_layers, i, idx, tid);
            for (seen, n) in covered.iter_mut().zip(&ols.sublayers) {
                *seen |= n.is_some();
            }
            output_layer_sets.push(ols);
        }
        require_all_used(&used)?;
        if covered.contains(&false) {
            return Err(VvcCodecError::picture(
                "VPS layer excluded from all output layer sets",
            ));
        }
        let mut vps = Self {
            prefix,
            additional_layers,
            vps_each_layer_is_an_ols_flag: each,
            vps_ols_mode_idc: mode,
            output_layer_sets,
            profiles,
            vps_sublayer_dpb_params_present_flag: None,
            dpb_parameters: Vec::new(),
            general_timing_hrd: None,
            vps_sublayer_cpb_params_present_flag: None,
            timing_parameters: Vec::new(),
            vps_extension_flag: false,
            extension_data_bits: 0,
        };
        if !each {
            vps.multi_layer(b)?;
        }
        vps.vps_extension_flag = b.bit(f.vps_extension_flag)?;
        if vps.vps_extension_flag {
            vps.extension_data_bits = extension_bits(b, f.vps_extension_data_flag)?;
        }
        trailing_bits(b)?;
        Ok(vps)
    }

    fn multi_layer(&mut self, b: &mut impl BitCursor) -> VvcCodecResult<()> {
        let f = &Self::F;
        let p = self.prefix;
        let sets = self
            .output_layer_sets
            .iter()
            .filter(|s| s.is_multilayer())
            .count();
        if sets == 0 {
            return Err(VvcCodecError::picture("no multi-layer OLS in grouped VPS"));
        }
        let count = usize::from(bounded_ue(
            b,
            f.vps_num_dpb_params_minus1,
            (sets - 1) as u8,
        )?) + 1;
        let all = (p.vps_max_sublayers_minus1 > 0)
            .then(|| b.bit(f.vps_sublayer_dpb_params_present_flag))
            .transpose()?;
        self.vps_sublayer_dpb_params_present_flag = all;
        for i in 0..count {
            self.dpb_parameters
                .push(b.scope_indexed(VvcVpsDpb::SCHEMA.root, i as u32, |b| {
                    let tid = max_tid(b, VvcVpsDpb::F.vps_dpb_max_tid, p)?;
                    Ok::<_, VvcCodecError>(VvcVpsDpb {
                        vps_dpb_max_tid: tid,
                        sublayers: VvcDpbParameters::decode(b, tid, all == Some(true))?,
                    })
                })?);
        }
        let mut used = vec![false; count];
        for (i, set) in self
            .output_layer_sets
            .iter_mut()
            .filter(|s| s.is_multilayer())
            .enumerate()
        {
            let tid = self.profiles[usize::from(set.vps_ols_ptl_idx)].vps_ptl_max_tid;
            let dpb = b.scope_indexed(VvcOlsDpb::SCHEMA.root, i as u32, |b| {
                VvcOlsDpb::decode(b, i, sets, &self.dpb_parameters, tid)
            })?;
            used[usize::from(dpb.vps_ols_dpb_params_idx)] = true;
            set.dpb = Some(dpb);
        }
        require_all_used(&used)?;
        if b.bit(f.vps_timing_hrd_params_present_flag)? {
            self.timing(b, sets)?;
        }
        Ok(())
    }

    fn timing(&mut self, b: &mut impl BitCursor, sets: usize) -> VvcCodecResult<()> {
        let f = &Self::F;
        let p = self.prefix;
        let (general, cpbs) = b.scope(
            VvcGeneralTimingHrd::SCHEMA.root,
            VvcGeneralTimingHrd::decode,
        )?;
        let all = (p.vps_max_sublayers_minus1 > 0)
            .then(|| b.bit(f.vps_sublayer_cpb_params_present_flag))
            .transpose()?;
        self.vps_sublayer_cpb_params_present_flag = all;
        let count = usize::from(bounded_ue(
            b,
            f.vps_num_ols_timing_hrd_params_minus1,
            (sets - 1) as u8,
        )?) + 1;
        for i in 0..count {
            self.timing_parameters.push(b.scope_indexed(
                VvcVpsTiming::SCHEMA.root,
                i as u32,
                |b| {
                    let tid = max_tid(b, VvcVpsTiming::F.vps_hrd_max_tid, p)?;
                    let sublayers = b.scope(VvcVpsTiming::F.ols_timing_hrd_parameters, |b| {
                        VvcHrdSublayer::decode_ols(b, &general, cpbs, tid, all == Some(true))
                    })?;
                    Ok::<_, VvcCodecError>(VvcVpsTiming {
                        vps_hrd_max_tid: tid,
                        sublayers,
                    })
                },
            )?);
        }
        self.general_timing_hrd = Some(general);
        let mut used = vec![false; count];
        for (i, set) in self
            .output_layer_sets
            .iter_mut()
            .filter(|s| s.is_multilayer())
            .enumerate()
        {
            let idx = match inferred_index(i, count, sets) {
                Some(id) => id,
                None => b.scope_indexed(f.ols_timing, i as u32, |b| {
                    bounded_ue(
                        b,
                        VvcOutputLayerSet::F.vps_ols_timing_hrd_idx,
                        (count - 1) as u8,
                    )
                })?,
            };
            if self.timing_parameters[usize::from(idx)].vps_hrd_max_tid
                < self.profiles[usize::from(set.vps_ols_ptl_idx)].vps_ptl_max_tid
            {
                return Err(VvcCodecError::picture(
                    "VPS HRD temporal limit below OLS PTL",
                ));
            }
            used[usize::from(idx)] = true;
            set.vps_ols_timing_hrd_idx = Some(idx);
        }
        require_all_used(&used)
    }
}

impl WireInspect for VvcVideoParameters {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), Self::decode)
    }
}
