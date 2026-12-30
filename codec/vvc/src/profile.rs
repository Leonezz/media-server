//! H.266 V4 §7.3.3.1. Shared PTL syntax for SPS, VPS and DCI.

use crate::{VvcCodecError, VvcCodecResult, access::VvcNalHrdLimits, params::MAX_TEMPORAL_ID};
use codec_h26x::VvcLevelIdc;
use wire_codec::{BitCursor, BitWrite, FieldSpec, MsbBitWriter, WireSchema};

const GCI_EXTRA_FLAGS: u8 = 6;

pub(crate) fn zero(b: &mut impl BitCursor, field: FieldSpec) -> VvcCodecResult<()> {
    b.try_map_bit(field, |v| {
        if v {
            Err(VvcCodecError::invalid(field, v))
        } else {
            Ok(())
        }
    })
}

// The order below is the wire order. Generate the stored fields and their
// matching reads together, so a new constraint cannot shift only one path.
macro_rules! general_constraints {
    (
        $($first:ident => $first_doc:literal,)* ;
        $($second:ident => $second_doc:literal,)* ;
        $($third:ident => $third_doc:literal,)* ;
        $($extra:ident => $extra_doc:literal,)*
    ) => {
        #[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
        #[wire(name = "general_constraints_info", spec = media_standards::H266_V4, syntax = "7.3.3.2", semantics = "7.4.4.2")]
        #[wire_transient(gci_num_additional_bits, doc = "Size of the additional flags and reserved suffix.")]
        pub struct VvcGeneralConstraints {
            $(#[doc = $first_doc] pub $first: bool,)*
            /// Sixteen minus the maximum permitted sample bit depth.
            pub gci_sixteen_minus_max_bitdepth_constraint_idc: u8,
            /// Three minus the largest permitted chroma format identifier.
            pub gci_three_minus_max_chroma_format_constraint_idc: u8,
            $(#[doc = $second_doc] pub $second: bool,)*
            /// Three minus the maximum allowed value of sps_log2_ctu_size_minus5.
            pub gci_three_minus_max_log2_ctu_size_constraint_idc: u8,
            $(#[doc = $third_doc] pub $third: bool,)*
            #[wire(skip)]
            pub additional: Option<VvcAdditionalConstraints>,
            /// Reserved constraint bits beyond the defined additional flags.
            pub gci_reserved_bit: Vec<bool>,
        }

        #[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
        #[wire(name = "additional_constraints", spec = media_standards::H266_V4, syntax = "7.3.3.2", semantics = "7.4.4.2")]
        pub struct VvcAdditionalConstraints {
            $(#[doc = $extra_doc] pub $extra: bool,)*
        }

        #[cfg(test)]
        const GENERAL_FLAGS: &[(&str, FieldSpec, &str)] = &[
            $((stringify!($first), VvcGeneralConstraints::F.$first, $first_doc),)*
            $((stringify!($second), VvcGeneralConstraints::F.$second, $second_doc),)*
            $((stringify!($third), VvcGeneralConstraints::F.$third, $third_doc),)*
        ];
        #[cfg(test)]
        const ADDITIONAL_FLAGS: &[(&str, FieldSpec, &str)] = &[
            $((stringify!($extra), VvcAdditionalConstraints::F.$extra, $extra_doc),)*
        ];

        impl VvcGeneralConstraints {
            // §7.4.4.2. Compare the signalled extension length and all the
            // known flags, never the values of gci_reserved_bit.
            fn matches_ols(&self, other: &Self) -> bool {
                self.gci_sixteen_minus_max_bitdepth_constraint_idc == other.gci_sixteen_minus_max_bitdepth_constraint_idc
                    && self.gci_three_minus_max_chroma_format_constraint_idc == other.gci_three_minus_max_chroma_format_constraint_idc
                    && self.gci_three_minus_max_log2_ctu_size_constraint_idc == other.gci_three_minus_max_log2_ctu_size_constraint_idc
                    $(&& self.$first == other.$first)*
                    $(&& self.$second == other.$second)*
                    $(&& self.$third == other.$third)*
                    && self.additional == other.additional
                    && self.gci_reserved_bit.len() == other.gci_reserved_bit.len()
            }

            fn encode(&self, w: &mut impl BitWrite) -> VvcCodecResult<()> {
                let f = &Self::F;
                let depth = self.gci_sixteen_minus_max_bitdepth_constraint_idc;
                if depth > 8 {
                    return Err(VvcCodecError::invalid(f.gci_sixteen_minus_max_bitdepth_constraint_idc, depth));
                }
                let reserved = self.gci_reserved_bit.len();
                if (self.additional.is_none() && reserved != 0)
                    || reserved > usize::from(u8::MAX - GCI_EXTRA_FLAGS)
                {
                    return Err(VvcCodecError::invalid(f.gci_num_additional_bits, reserved as u64));
                }
                $(w.write_bit(self.$first);)*
                w.write_bits(4, u64::from(depth))?;
                w.write_bits(2, u64::from(self.gci_three_minus_max_chroma_format_constraint_idc))?;
                $(w.write_bit(self.$second);)*
                w.write_bits(2, u64::from(self.gci_three_minus_max_log2_ctu_size_constraint_idc))?;
                $(w.write_bit(self.$third);)*
                if let Some(extra) = &self.additional {
                    w.write_bits(8, u64::from(GCI_EXTRA_FLAGS) + reserved as u64)?;
                    $(w.write_bit(extra.$extra);)*
                    for &bit in &self.gci_reserved_bit {
                        w.write_bit(bit);
                    }
                } else {
                    w.write_bits(8, 0)?;
                }
                Ok(())
            }

            fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
                let f = &Self::F;
                $(let $first = b.bit(f.$first)?;)*
                let depth = f.gci_sixteen_minus_max_bitdepth_constraint_idc;
                let gci_sixteen_minus_max_bitdepth_constraint_idc = b.try_map_bits(depth, 4, |n| {
                    if n > 8 { Err(VvcCodecError::invalid(depth, n)) } else { Ok(n as u8) }
                })?;
                let gci_three_minus_max_chroma_format_constraint_idc =
                    b.u8_bits(f.gci_three_minus_max_chroma_format_constraint_idc, 2)?;
                $(let $second = b.bit(f.$second)?;)*
                let gci_three_minus_max_log2_ctu_size_constraint_idc =
                    b.u8_bits(f.gci_three_minus_max_log2_ctu_size_constraint_idc, 2)?;
                $(let $third = b.bit(f.$third)?;)*
                let n = b.try_map_bits(f.gci_num_additional_bits, 8, |n| {
                    if n != 0 && n < u64::from(GCI_EXTRA_FLAGS) {
                        return Err(VvcCodecError::invalid(f.gci_num_additional_bits, n));
                    }
                    Ok(n as u8)
                })?;
                let additional = if n >= GCI_EXTRA_FLAGS {
                    Some(VvcAdditionalConstraints {
                        $($extra: b.bit(VvcAdditionalConstraints::F.$extra)?,)*
                    })
                } else { None };
                let mut gci_reserved_bit = Vec::new();
                for _ in GCI_EXTRA_FLAGS..n {
                    gci_reserved_bit.push(b.bit(f.gci_reserved_bit)?);
                }
                Ok(Self {
                    $($first,)*
                    gci_sixteen_minus_max_bitdepth_constraint_idc,
                    gci_three_minus_max_chroma_format_constraint_idc,
                    $($second,)*
                    gci_three_minus_max_log2_ctu_size_constraint_idc,
                    $($third,)*
                    additional,
                    gci_reserved_bit,
                })
            }
        }
    };
}

general_constraints! {
    gci_intra_only_constraint_flag => "Restrict all coded slices to intra prediction.",
    gci_all_layers_independent_constraint_flag => "Require all coded layers to be independently decodable.",
    gci_one_au_only_constraint_flag => "Limit the bitstream to a single access unit.",
    ;
    gci_no_mixed_nalu_types_in_pic_constraint_flag => "Exclude pictures containing multiple VCL NAL unit types.",
    gci_no_trail_constraint_flag => "Exclude trailing pictures with TRAIL NAL units.",
    gci_no_stsa_constraint_flag => "Exclude stepwise temporal sublayer access pictures.",
    gci_no_rasl_constraint_flag => "Exclude random access skipped leading pictures.",
    gci_no_radl_constraint_flag => "Exclude random access decodable leading pictures.",
    gci_no_idr_constraint_flag => "Exclude instantaneous decoding refresh pictures.",
    gci_no_cra_constraint_flag => "Exclude clean random access pictures.",
    gci_no_gdr_constraint_flag => "Exclude gradual decoding refresh pictures.",
    gci_no_aps_constraint_flag => "Exclude adaptation parameter sets.",
    gci_no_idr_rpl_constraint_flag => "Exclude reference picture list signalling for IDR pictures.",
    gci_one_tile_per_pic_constraint_flag => "Require exactly one tile per picture.",
    gci_pic_header_in_slice_header_constraint_flag => "Require picture headers to be carried in slice headers.",
    gci_one_slice_per_pic_constraint_flag => "Require exactly one slice per picture.",
    gci_no_rectangular_slice_constraint_flag => "Exclude rectangular slice mode.",
    gci_one_slice_per_subpic_constraint_flag => "Require exactly one slice per subpicture.",
    gci_no_subpic_info_constraint_flag => "Exclude explicit subpicture information.",
    ;
    gci_no_partition_constraints_override_constraint_flag => "Disallow overriding the sequence partition constraints.",
    gci_no_mtt_constraint_flag => "Disable multi-type tree partitioning.",
    gci_no_qtbtt_dual_tree_intra_constraint_flag => "Disable separate luma and chroma partition trees in intra slices.",
    gci_no_palette_constraint_flag => "Disable palette coding.",
    gci_no_ibc_constraint_flag => "Disable intra block copy.",
    gci_no_isp_constraint_flag => "Disable intra subpartitions.",
    gci_no_mrl_constraint_flag => "Disable multiple reference lines for intra prediction.",
    gci_no_mip_constraint_flag => "Disable matrix-based intra prediction.",
    gci_no_cclm_constraint_flag => "Disable cross-component linear model prediction.",
    gci_no_ref_pic_resampling_constraint_flag => "Disable reference picture resampling.",
    gci_no_res_change_in_clvs_constraint_flag => "Require constant resolution within a coded layer video sequence.",
    gci_no_weighted_prediction_constraint_flag => "Disable weighted prediction.",
    gci_no_ref_wraparound_constraint_flag => "Disable horizontal wraparound motion compensation.",
    gci_no_temporal_mvp_constraint_flag => "Disable temporal motion vector prediction.",
    gci_no_sbtmvp_constraint_flag => "Disable subblock temporal motion vector prediction.",
    gci_no_amvr_constraint_flag => "Disable adaptive motion vector resolution.",
    gci_no_bdof_constraint_flag => "Disable bidirectional optical flow.",
    gci_no_smvd_constraint_flag => "Disable symmetric motion vector differences.",
    gci_no_dmvr_constraint_flag => "Disable decoder-side motion vector refinement.",
    gci_no_mmvd_constraint_flag => "Disable merge mode with motion vector differences.",
    gci_no_affine_motion_constraint_flag => "Disable affine motion compensation.",
    gci_no_prof_constraint_flag => "Disable prediction refinement with optical flow.",
    gci_no_bcw_constraint_flag => "Disable bi-prediction with coding unit weights.",
    gci_no_ciip_constraint_flag => "Disable combined inter and intra prediction.",
    gci_no_gpm_constraint_flag => "Disable geometric partitioning mode.",
    gci_no_luma_transform_size_64_constraint_flag => "Exclude luma transform blocks with a dimension of 64 samples.",
    gci_no_transform_skip_constraint_flag => "Disable transform skip.",
    gci_no_bdpcm_constraint_flag => "Disable block-based differential pulse code modulation.",
    gci_no_mts_constraint_flag => "Disable multiple transform selection.",
    gci_no_lfnst_constraint_flag => "Disable low-frequency non-separable transforms.",
    gci_no_joint_cbcr_constraint_flag => "Disable joint coding of Cb and Cr residuals.",
    gci_no_sbt_constraint_flag => "Disable subblock transforms.",
    gci_no_act_constraint_flag => "Disable adaptive colour transform.",
    gci_no_explicit_scaling_list_constraint_flag => "Disable explicitly signalled scaling lists.",
    gci_no_dep_quant_constraint_flag => "Disable dependent quantization.",
    gci_no_sign_data_hiding_constraint_flag => "Disable sign data hiding.",
    gci_no_cu_qp_delta_constraint_flag => "Exclude coding unit quantization parameter deltas.",
    gci_no_chroma_qp_offset_constraint_flag => "Exclude coding unit chroma quantization parameter offsets.",
    gci_no_sao_constraint_flag => "Disable sample adaptive offset filtering.",
    gci_no_alf_constraint_flag => "Disable adaptive loop filtering.",
    gci_no_ccalf_constraint_flag => "Disable cross-component adaptive loop filtering.",
    gci_no_lmcs_constraint_flag => "Disable luma mapping with chroma scaling.",
    gci_no_ladf_constraint_flag => "Disable luma-adaptive deblocking.",
    gci_no_virtual_boundaries_constraint_flag => "Disable virtual boundaries for in-loop filtering.",
    ;
    gci_all_rap_pictures_constraint_flag => "Restrict the stream to random access pictures.",
    gci_no_extended_precision_processing_constraint_flag => "Disable extended precision processing.",
    gci_no_ts_residual_coding_rice_constraint_flag => "Exclude explicit Rice parameters for transform skip residual coding.",
    gci_no_rrc_rice_extension_constraint_flag => "Disable the Rice parameter extension for regular residual coding.",
    gci_no_persistent_rice_adaptation_constraint_flag => "Disable persistent adaptation of Rice parameters.",
    gci_no_reverse_last_sig_coeff_constraint_flag => "Disable reverse coding of the last significant coefficient position.",
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "profile_tier_level", spec = media_standards::H266_V4, syntax = "7.3.3.1", semantics = "7.4.4.1")]
#[wire_scope(
    general_constraints_info,
    doc = "General constraints on streams in scope.",
    syntax = "7.3.3.2",
    semantics = "7.4.4.2"
)]
#[wire_transient(gci_present_flag, doc = "Whether general constraint fields follow.")]
#[wire_transient(gci_alignment_zero_bit, doc = "Fixed zero alignment.")]
#[wire_transient(
    ptl_sublayer_level_present_flag,
    doc = "Whether a sublayer level is specified."
)]
#[wire_transient(ptl_num_sub_profiles, doc = "Number of subprofile identifiers.")]
#[wire_scope(sublayer, doc = "Sublayer in descending temporal identifier order.")]
#[wire_scope(sub_profile, doc = "Additional profile identifier.")]
pub struct VvcProfileTierLevel {
    /// Profile governing the coded sequence or output layer set.
    pub general_profile_idc: u8,
    /// Select the high tier when set and the main tier otherwise.
    pub general_tier_flag: bool,
    /// Level signalled for the highest temporal sublayer in scope.
    #[wire(values = VvcLevelIdc)]
    pub general_level_idc: u8,
    /// Restrict the coded pictures to frames.
    pub ptl_frame_only_constraint_flag: bool,
    /// Permit multiple layers within the profile and tier constraints.
    pub ptl_multilayer_enabled_flag: bool,
    #[wire(skip)]
    pub constraints: Option<VvcGeneralConstraints>,
    /// Reserved nonzero values are ignored by V4 decoders.
    pub ptl_reserved_zero_bit: Vec<bool>,
    /// Indexed by temporal identifier, absent entries are inferred by the decoder.
    #[wire(values = VvcLevelIdc)]
    pub sublayer_level_idc: Vec<Option<u8>>,
    /// Identifier of an additional subprofile to which the stream conforms.
    pub general_sub_profile_idc: Vec<u32>,
}

// Annex A.3. The declared profile, independent of profile sets which
// a decoder at a particular tier and level must also be able to decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileFormat {
    Main10,
    Main10_444,
    Main12,
    Main12_444,
    Main16_444,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileMode {
    Video,
    Multilayer,
    Intra,
    Still,
}

enum ProfileClass {
    Video(u64, u64),
    Still,
    Reserved,
}

impl VvcProfileTierLevel {
    // §§7.4.3.3 and 7.4.4.1. Compare the effective PTLs after inheritance.
    // Reserved alignment bit values remain observable in the wire type.
    pub(crate) fn matches_ols(&self, other: &Self) -> bool {
        self.general_profile_idc == other.general_profile_idc
            && self.general_tier_flag == other.general_tier_flag
            && self.general_level_idc == other.general_level_idc
            && self.ptl_frame_only_constraint_flag == other.ptl_frame_only_constraint_flag
            && self.ptl_multilayer_enabled_flag == other.ptl_multilayer_enabled_flag
            && self.sublayer_level_idc == other.sublayer_level_idc
            && self.general_sub_profile_idc == other.general_sub_profile_idc
            && match (&self.constraints, &other.constraints) {
                (Some(a), Some(b)) => a.matches_ols(b),
                (None, None) => true,
                _ => false,
            }
    }

    // §7.4.4.1. Retain the original GCI even on a reserved profile,
    // but do not enforce that OLS's constraints on another OLS.
    pub(crate) fn known_constraints(&self) -> Option<&VvcGeneralConstraints> {
        self.profile().and(self.constraints.as_ref())
    }

    pub(crate) fn profile(&self) -> Option<(ProfileFormat, ProfileMode)> {
        use ProfileFormat::*;
        use ProfileMode::*;
        Some(match self.general_profile_idc {
            1 => (Main10, Video),
            17 => (Main10, Multilayer),
            65 => (Main10, Still),
            33 => (Main10_444, Video),
            49 => (Main10_444, Multilayer),
            97 => (Main10_444, Still),
            2 => (Main12, Video),
            10 => (Main12, Intra),
            66 => (Main12, Still),
            34 => (Main12_444, Video),
            42 => (Main12_444, Intra),
            98 => (Main12_444, Still),
            35 => (Main16_444, Video),
            43 => (Main16_444, Intra),
            99 => (Main16_444, Still),
            _ => return None,
        })
    }

    fn profile_class(&self) -> ProfileClass {
        use ProfileFormat::*;
        let Some((format, mode)) = self.profile() else {
            return ProfileClass::Reserved;
        };
        if mode == ProfileMode::Still {
            return ProfileClass::Still;
        }
        // §§A.3, A.4.2. High tier doubles the bit rate factor only for
        // range extension profiles. Table A.2 and §A.4.1 g) still bound
        // the CPB by CpbNalFactor. Still-picture profiles have no
        // BrNalFactor in §A.4.2, so cannot supply a transport rate.
        let high_rate = if self.general_tier_flag { 2 } else { 1 };
        match (format, mode == ProfileMode::Intra) {
            (Main10, _) => ProfileClass::Video(1_100, 1),
            (Main10_444, _) => ProfileClass::Video(2_750, 1),
            (Main12, false) => ProfileClass::Video(1_320, high_rate),
            (Main12, true) => ProfileClass::Video(2_640, high_rate),
            (Main12_444, false) => ProfileClass::Video(3_300, high_rate),
            (Main12_444, true) => ProfileClass::Video(6_600, high_rate),
            (Main16_444, false) => ProfileClass::Video(4_400, high_rate),
            (Main16_444, true) => ProfileClass::Video(8_800, high_rate),
        }
    }

    /// H.266 V4 §7.4.4.1. An omitted level is inferred from the next
    /// higher sublayer, ultimately from general_level_idc.
    pub fn level_for_sublayer(&self, tid: u8) -> u8 {
        self.sublayer_level_idc
            .iter()
            .skip(usize::from(tid))
            .flatten()
            .next()
            .copied()
            .unwrap_or(self.general_level_idc)
    }

    /// H.266 V4 Annex A, Tables A.2–A.4. NAL HRD bounds for this PTL
    /// without an explicit CPB schedule. Level 15.5 has no finite limits.
    pub fn nal_hrd_limits(&self, tid: u8) -> VvcCodecResult<VvcNalHrdLimits> {
        if tid > MAX_TEMPORAL_ID {
            return Err(VvcCodecError::picture("HRD sublayer out of range"));
        }
        // general_level_idc -> (MaxBR, MaxCPB), in profile-specific units.
        use VvcLevelIdc::*;
        let level = VvcLevelIdc::try_from(self.level_for_sublayer(tid))
            .map_err(|_| VvcCodecError::unsupported("unbounded or unknown VVC tier/level"))?;
        let (max_br, max_cpb) = match (level, self.general_tier_flag) {
            (L1, false) => (128, 350),
            (L2, false) => (1_500, 1_500),
            (L2_1, false) => (3_000, 3_000),
            (L3, false) => (6_000, 6_000),
            (L3_1, false) => (10_000, 10_000),
            (L4, false) => (12_000, 12_000),
            (L4_1, false) => (20_000, 20_000),
            (L5, false) => (25_000, 25_000),
            (L5_1, false) => (40_000, 40_000),
            (L5_2, false) => (60_000, 60_000),
            (L6, false) => (60_000, 80_000),
            (L6_1, false) => (120_000, 120_000),
            (L6_2, false) => (240_000, 180_000),
            (L6_3, false) => (320_000, 240_000),
            (L4, true) => (30_000, 30_000),
            (L4_1, true) => (50_000, 50_000),
            (L5, true) => (100_000, 100_000),
            (L5_1, true) => (160_000, 160_000),
            (L5_2 | L6, true) => (240_000, 240_000),
            (L6_1, true) => (480_000, 480_000),
            (L6_2, true) => (800_000, 800_000),
            (L6_3, true) => (1_600_000, 1_600_000),
            _ => {
                return Err(VvcCodecError::unsupported(
                    "unbounded or unknown VVC tier/level",
                ));
            }
        };
        let (cpb_factor, hbr_factor) = match self.profile_class() {
            ProfileClass::Video(cpb, hbr) => (cpb, hbr),
            ProfileClass::Still => {
                return Err(VvcCodecError::unsupported(
                    "no bit rate factor for VVC still profile",
                ));
            }
            ProfileClass::Reserved => {
                return Err(VvcCodecError::unsupported("unknown VVC HRD profile"));
            }
        };
        Ok(VvcNalHrdLimits::from_profile(
            hbr_factor * cpb_factor * max_br,
            cpb_factor * max_cpb,
        ))
    }

    /// Encode the raw byte-aligned constraint block used by interop-constraints,
    /// without NAL emulation prevention or transport-specific Base64 encoding.
    pub fn encode_constraints(&self) -> VvcCodecResult<bytes::Bytes> {
        let mut w = MsbBitWriter::new();
        w.write_bit(self.ptl_frame_only_constraint_flag);
        w.write_bit(self.ptl_multilayer_enabled_flag);
        w.write_bit(self.constraints.is_some());
        if let Some(constraints) = &self.constraints {
            constraints.encode(&mut w)?;
        }
        w.byte_align_zero();
        Ok(w.into_bytes())
    }

    /// The byte-aligned PTL constraint block shared by profile_tier_level()
    /// and the RFC 9328 interop-constraints parameter.
    pub fn decode_constraints(
        b: &mut impl BitCursor,
    ) -> VvcCodecResult<(bool, bool, Option<VvcGeneralConstraints>)> {
        let f = &Self::F;
        let ptl_frame_only_constraint_flag = b.bit(f.ptl_frame_only_constraint_flag)?;
        let ptl_multilayer_enabled_flag = b.bit(f.ptl_multilayer_enabled_flag)?;
        let constraints = b.scope(f.general_constraints_info, |b| {
            let constraints = b
                .bit(f.gci_present_flag)?
                .then(|| VvcGeneralConstraints::decode(b))
                .transpose()?;
            while !b.is_byte_aligned() {
                zero(b, f.gci_alignment_zero_bit)?;
            }
            Ok::<_, VvcCodecError>(constraints)
        })?;
        Ok((
            ptl_frame_only_constraint_flag,
            ptl_multilayer_enabled_flag,
            constraints,
        ))
    }

    pub(crate) fn decode(b: &mut impl BitCursor, max_tid: u8) -> VvcCodecResult<Self> {
        Self::decode_or_inherit(b, max_tid, None)
    }

    /// §7.4.3.3 omits the profile, tier, constraints and subprofile syntax
    /// when a VPS PTL inherits profile information from its predecessor.
    pub(crate) fn decode_or_inherit(
        b: &mut impl BitCursor,
        max_tid: u8,
        previous: Option<&Self>,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let (general_profile_idc, general_tier_flag) = if let Some(p) = previous {
            (p.general_profile_idc, p.general_tier_flag)
        } else {
            (
                b.u8_bits(f.general_profile_idc, 7)?,
                b.bit(f.general_tier_flag)?,
            )
        };
        let general_level_idc = b.u8_bits(f.general_level_idc, 8)?;
        let (ptl_frame_only_constraint_flag, ptl_multilayer_enabled_flag, constraints) =
            if let Some(p) = previous {
                (
                    b.bit(f.ptl_frame_only_constraint_flag)?,
                    b.bit(f.ptl_multilayer_enabled_flag)?,
                    p.constraints.clone(),
                )
            } else {
                Self::decode_constraints(b)?
            };
        let mut sublayer_level_idc = vec![None; usize::from(max_tid)];
        for i in (0..max_tid).rev() {
            let present = b.scope_indexed(f.sublayer, u32::from(i), |b| {
                b.bit(f.ptl_sublayer_level_present_flag)
            })?;
            if present {
                sublayer_level_idc[usize::from(i)] = Some(0);
            }
        }
        let mut ptl_reserved_zero_bit = Vec::new();
        while !b.is_byte_aligned() {
            ptl_reserved_zero_bit.push(b.bit(f.ptl_reserved_zero_bit)?);
        }
        for (i, level) in sublayer_level_idc.iter_mut().enumerate().rev() {
            if level.is_some() {
                *level =
                    Some(b.scope_indexed(f.sublayer, i as u32, |b| {
                        b.u8_bits(f.sublayer_level_idc, 8)
                    })?);
            }
        }
        let mut general_sub_profile_idc = Vec::new();
        let count = if previous.is_none() {
            b.u8_bits(f.ptl_num_sub_profiles, 8)?
        } else {
            0
        };
        for i in 0..count {
            general_sub_profile_idc.push(b.scope_indexed(f.sub_profile, u32::from(i), |b| {
                b.u32_bits(f.general_sub_profile_idc, 32)
            })?);
        }
        Ok(Self {
            general_profile_idc,
            general_tier_flag,
            general_level_idc,
            ptl_frame_only_constraint_flag,
            ptl_multilayer_enabled_flag,
            constraints,
            ptl_reserved_zero_bit,
            sublayer_level_idc,
            general_sub_profile_idc,
        })
    }
}

#[test]
fn constraint_fields_retain_their_schema_and_summaries() {
    use media_standards::H266_V4;
    use wire_codec::{FieldRole, RefOrigin, RefRole};

    let syntax = H266_V4.reference(RefRole::Syntax, Some("7.3.3.2"));
    let semantics = H266_V4.reference(RefRole::Semantics, Some("7.4.4.2"));
    let count = VvcGeneralConstraints::F
        .gci_num_additional_bits
        .descriptor();
    assert_eq!(ADDITIONAL_FLAGS.len(), usize::from(GCI_EXTRA_FLAGS));
    for (schema, key, flags) in [
        (
            VvcGeneralConstraints::SCHEMA,
            "codec-vvc/general_constraints_info@1",
            GENERAL_FLAGS,
        ),
        (
            VvcAdditionalConstraints::SCHEMA,
            "codec-vvc/additional_constraints@1",
            ADDITIONAL_FLAGS,
        ),
    ] {
        let root = schema.root.descriptor();
        eprintln!("{}: {} generated fields", root.key, schema.items.len());
        assert_eq!(root.key, key);
        assert!(!flags.is_empty());
        for &field in schema.items {
            let role = if std::ptr::eq(field, count) {
                FieldRole::Transient
            } else {
                FieldRole::Stored
            };
            assert_eq!(field.owner, Some(root));
            assert_eq!(field.role, role);
            assert_eq!(field.name, field.rust_name);
            assert_eq!(field.key, format!("{key}.{}", field.name));
            assert!(
                field
                    .semantics
                    .summary
                    .is_some_and(|s| !s.trim().is_empty()),
                "{}",
                field.key
            );
            assert_eq!(
                field
                    .resolve(None)
                    .sources()
                    .map(|(origin, source)| (origin, *source))
                    .collect::<Vec<_>>(),
                [(RefOrigin::Schema, syntax), (RefOrigin::Schema, semantics)],
                "{}",
                field.key
            );
        }
        for &(name, handle, summary) in flags {
            let field = handle.descriptor();
            assert!(schema.items.contains(&field), "{}", field.key);
            assert_eq!(field.name, name);
            assert_eq!(field.semantics.summary, Some(summary), "{}", field.key);
        }
    }
}
