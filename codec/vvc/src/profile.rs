//! Profile-tier-level with profileTierPresentFlag set (VPS, SPS and DCI).

use crate::{VvcCodecError, VvcCodecResult, VvcLevelIdc, VvcProfileIdc};
use wire_codec::{BitCursor, BitWrite, FieldSpec, MsbBitWriter, WireSchema};

const GCI_EXTRA_FLAGS: u8 = 6;

wire_codec::value_table! {
    ChromaFormatConstraint, "vvc.gci_three_minus_max_chroma_format_constraint_idc", media_standards::H266_V4, "7.4.4.2",
    [
        (Exact(0), Assigned, "Unconstrained", "No additional chroma format constraint."),
        (Exact(1), Assigned, "Up to 4:2:2", "The maximum permitted sps_chroma_format_idc is 2."),
        (Exact(2), Assigned, "Up to 4:2:0", "The maximum permitted sps_chroma_format_idc is 1."),
        (Exact(3), Assigned, "Monochrome", "Only sps_chroma_format_idc equal to 0 is permitted."),
    ]
}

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
        #[wire_transient(gci_num_additional_bits, domain = Numeric, doc = "Number of additional constraint bits. V4 defines zero or six and ignores reserved bits beyond six.")]
        pub struct VvcGeneralConstraints {
            $(
                #[doc = $first_doc]
                #[wire(domain = Flag, note = "A clear flag imposes no such constraint.")]
                pub $first: bool,
            )*
            /// Sixteen minus the maximum sample bit depth, or zero for no additional constraint.
            #[wire(domain = Numeric)]
            pub gci_sixteen_minus_max_bitdepth_constraint_idc: u8,
            /// Three minus the maximum chroma format code, or zero for no additional constraint.
            #[wire(values = ChromaFormatConstraint)]
            pub gci_three_minus_max_chroma_format_constraint_idc: u8,
            $(
                #[doc = $second_doc]
                #[wire(domain = Flag, note = "A clear flag imposes no such constraint.")]
                pub $second: bool,
            )*
            /// Three minus the upper bound on sps_log2_ctu_size_minus5, or zero for no additional constraint.
            #[wire(domain = Numeric)]
            pub gci_three_minus_max_log2_ctu_size_constraint_idc: u8,
            $(
                #[doc = $third_doc]
                #[wire(domain = Flag, note = "A clear flag imposes no such constraint.")]
                pub $third: bool,
            )*
            #[wire(skip)]
            pub additional: Option<VvcAdditionalConstraints>,
            /// Reserved constraint bits beyond the defined additional flags.
            #[wire(domain = Reserved)]
            pub gci_reserved_bit: Vec<bool>,
        }

        #[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
        #[wire(name = "additional_constraints", spec = media_standards::H266_V4, syntax = "7.3.3.2", semantics = "7.4.4.2")]
        pub struct VvcAdditionalConstraints {
            $(
                #[doc = $extra_doc]
                #[wire(domain = Flag, note = "A clear flag imposes no such constraint.")]
                pub $extra: bool,
            )*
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
    gci_intra_only_constraint_flag => "Require every slice to be an I slice.",
    gci_all_layers_independent_constraint_flag => "Require all coded layers to be independently decodable.",
    gci_one_au_only_constraint_flag => "Require exactly one access unit in the output layer set.",
    ;
    gci_no_mixed_nalu_types_in_pic_constraint_flag => "Exclude pictures containing multiple VCL NAL unit types.",
    gci_no_trail_constraint_flag => "Exclude trailing pictures with TRAIL NAL units.",
    gci_no_stsa_constraint_flag => "Exclude stepwise temporal sublayer access pictures.",
    gci_no_rasl_constraint_flag => "Exclude random access skipped leading pictures.",
    gci_no_radl_constraint_flag => "Exclude random access decodable leading pictures.",
    gci_no_idr_constraint_flag => "Exclude instantaneous decoding refresh pictures.",
    gci_no_cra_constraint_flag => "Exclude clean random access pictures.",
    gci_no_gdr_constraint_flag => "Require gradual decoding refresh to be disabled in each SPS.",
    gci_no_aps_constraint_flag => "Exclude adaptation parameter sets and tools that reference them. Fixed ALF filters remain permitted.",
    gci_no_idr_rpl_constraint_flag => "Exclude reference picture list signalling for IDR pictures.",
    gci_one_tile_per_pic_constraint_flag => "Require exactly one tile per picture.",
    gci_pic_header_in_slice_header_constraint_flag => "Require a single slice per picture carrying its picture header.",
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
    gci_all_rap_pictures_constraint_flag => "Require IRAP pictures or GDR pictures with zero recovery distance.",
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
#[wire_transient(gci_present_flag, domain = Flag, doc = "Whether general constraint fields follow.")]
#[wire_transient(gci_alignment_zero_bit, domain = Reserved, doc = "Fixed zero alignment.")]
#[wire_transient(
    ptl_sublayer_level_present_flag,
    domain = Flag,
    doc = "Whether a sublayer level is specified."
)]
#[wire_transient(ptl_num_sub_profiles, domain = Numeric, doc = "Number of subprofile identifiers.")]
#[wire_scope(sublayer, doc = "Sublayer in descending temporal identifier order.")]
#[wire_scope(sub_profile, doc = "Additional profile identifier.")]
pub struct VvcProfileTierLevel {
    /// Profile governing the coded sequence or output layer set.
    #[wire(values = VvcProfileIdc)]
    pub general_profile_idc: u8,
    /// Select High tier when set and Main tier when clear. Levels below 4 require Main.
    /// Level 15.5 requires a set flag but ignores the tier.
    #[wire(domain = Flag, semantics = "Annex A.4.1")]
    pub general_tier_flag: bool,
    /// Level signalled for the highest temporal sublayer in scope.
    #[wire(values = VvcLevelIdc)]
    pub general_level_idc: u8,
    /// Restrict the coded pictures to frames.
    #[wire(domain = Flag)]
    pub ptl_frame_only_constraint_flag: bool,
    /// Permit multiple layers within the profile and tier constraints.
    #[wire(domain = Flag)]
    pub ptl_multilayer_enabled_flag: bool,
    #[wire(skip)]
    pub constraints: Option<VvcGeneralConstraints>,
    /// Reserved nonzero values are ignored by V4 decoders.
    #[wire(domain = Reserved)]
    pub ptl_reserved_zero_bit: Vec<bool>,
    /// Indexed by temporal identifier, absent entries are inferred by the decoder.
    #[wire(values = VvcLevelIdc)]
    pub sublayer_level_idc: Vec<Option<u8>>,
    /// T.35-registered interoperability identifier for an additional subprofile.
    #[wire(domain = Identifier)]
    pub general_sub_profile_idc: Vec<u32>,
}

impl VvcProfileTierLevel {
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
        let f = &Self::F;
        let general_profile_idc = b.u8_bits(f.general_profile_idc, 7)?;
        let general_tier_flag = b.bit(f.general_tier_flag)?;
        let general_level_idc = b.u8_bits(f.general_level_idc, 8)?;
        let (ptl_frame_only_constraint_flag, ptl_multilayer_enabled_flag, constraints) =
            Self::decode_constraints(b)?;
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
        let count = b.u8_bits(f.ptl_num_sub_profiles, 8)?;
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
    use wire_codec::{FieldRole, RefOrigin, RefRole, ValueDomain};

    let syntax = H266_V4.reference(RefRole::Syntax, Some("7.3.3.2"));
    let semantics = H266_V4.reference(RefRole::Semantics, Some("7.4.4.2"));
    let f = &VvcGeneralConstraints::F;
    let count = f.gci_num_additional_bits.descriptor();
    let chroma = f
        .gci_three_minus_max_chroma_format_constraint_idc
        .descriptor();
    assert_eq!(GENERAL_FLAGS.len(), 63);
    assert_eq!(ADDITIONAL_FLAGS.len(), usize::from(GCI_EXTRA_FLAGS));
    assert_eq!(
        VvcGeneralConstraints::SCHEMA.items.len(),
        GENERAL_FLAGS.len() + 5
    );
    assert_eq!(
        VvcAdditionalConstraints::SCHEMA.items.len(),
        ADDITIONAL_FLAGS.len()
    );
    for (field, domain) in [
        (count, ValueDomain::Numeric),
        (
            f.gci_sixteen_minus_max_bitdepth_constraint_idc.descriptor(),
            ValueDomain::Numeric,
        ),
        (
            f.gci_three_minus_max_log2_ctu_size_constraint_idc
                .descriptor(),
            ValueDomain::Numeric,
        ),
        (chroma, ValueDomain::Code),
        (f.gci_reserved_bit.descriptor(), ValueDomain::Reserved),
    ] {
        assert_eq!(field.semantics.domain, Some(domain), "{}", field.key);
    }
    let formats = chroma.semantics.values.unwrap();
    for (code, label) in [
        (0, "Unconstrained"),
        (1, "Up to 4:2:2"),
        (2, "Up to 4:2:0"),
        (3, "Monochrome"),
    ] {
        assert_eq!(formats.lookup(code).unwrap().label, label);
    }
    assert!(formats.lookup(4).is_none());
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
            let resolved = field.resolve(None);
            let mut sources = resolved.sources().map(|(origin, source)| (origin, *source));
            if std::ptr::eq(field, chroma) {
                assert_eq!(
                    sources.next(),
                    Some((
                        RefOrigin::Table,
                        H266_V4.reference(RefRole::ValueTable, Some("7.4.4.2"))
                    ))
                );
            }
            assert_eq!(
                sources.collect::<Vec<_>>(),
                [(RefOrigin::Schema, syntax), (RefOrigin::Schema, semantics)],
                "{}",
                field.key
            );
        }
        for &(name, handle, summary) in flags {
            let field = handle.descriptor();
            assert!(schema.items.contains(&field), "{}", field.key);
            assert_eq!(field.name, name);
            assert_eq!(
                field.semantics.domain,
                Some(ValueDomain::Flag),
                "{}",
                field.key
            );
            assert_eq!(field.semantics.summary, Some(summary), "{}", field.key);
            assert_eq!(
                field.semantics.note,
                Some("A clear flag imposes no such constraint."),
                "{}",
                field.key
            );
        }
    }
}
