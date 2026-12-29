//! Single-layer SPS syntax needed to locate the picture and slice headers.
//! The cursor here starts at the first EBSP byte (after the NAL header).
use super::{VvcTimingHrd, disabled, se_range, ue_max};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcSpsPrefix,
    params::{bounded_ue, ue32},
    profile::zero,
    syntax::trailing_bits,
};
use wire_codec::{
    BitCursor, BitRead, ByteCursor, RbspBitCursor, StructSchema, WireInspect, WireSchema,
};

const MAX_DPB_PICTURES: u8 = 16; // §A.4.2, Eq. (1595)
const MAX_RPL_ENTRIES: u8 = MAX_DPB_PICTURES + 13; // §7.4.11
const MAX_RPL_COUNT: u8 = 64;
const MAX_VUI_BYTES: u32 = 1024;
const MAX_ABS_DELTA_POC_ST: u32 = (1 << 15) - 1;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dpb_parameters", spec = media_standards::H266_V4, syntax = "7.3.4", semantics = "7.4.5")]
pub struct VvcDpbParameters {
    /// Decoded picture buffer capacity minus one.
    #[wire(domain = Numeric)]
    pub dpb_max_dec_pic_buffering_minus1: u8,
    /// Maximum number of reordered pictures.
    #[wire(domain = Numeric)]
    pub dpb_max_num_reorder_pics: u8,
    /// Additional latency allowance plus one, or zero if unspecified.
    #[wire(domain = Numeric)]
    pub dpb_max_latency_increase_plus1: u32,
}

impl VvcDpbParameters {
    fn decode(b: &mut impl BitCursor, max_tid: u8, all: bool) -> VvcCodecResult<Vec<Self>> {
        let f = &Self::F;
        let mut params: Vec<Self> = Vec::new();
        for i in (if all { 0 } else { max_tid })..=max_tid {
            let dpb = b.scope_indexed(Self::SCHEMA.root, u32::from(i), |b| {
                let size = bounded_ue(b, f.dpb_max_dec_pic_buffering_minus1, MAX_DPB_PICTURES - 1)?;
                let reorder = bounded_ue(b, f.dpb_max_num_reorder_pics, size)?;
                if let Some(previous) = params.last()
                    && (size < previous.dpb_max_dec_pic_buffering_minus1
                        || reorder < previous.dpb_max_num_reorder_pics)
                {
                    return Err(VvcCodecError::picture("decreasing DPB sublayer limits"));
                }
                Ok(Self {
                    dpb_max_dec_pic_buffering_minus1: size,
                    dpb_max_num_reorder_pics: reorder,
                    dpb_max_latency_increase_plus1: ue32(b, f.dpb_max_latency_increase_plus1)?,
                })
            })?;
            params.push(dpb);
        }
        Ok(params)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "chroma_qp_table", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
#[wire_transient(sps_num_points_in_qp_table_minus1, domain = Numeric, doc = "Number of points minus one.")]
#[wire_scope(point, doc = "One chroma QP mapping point.")]
pub struct VvcChromaQpTable {
    /// Initial QP minus 26.
    #[wire(domain = Numeric)]
    pub sps_qp_table_start_minus26: i32,
    /// Horizontal increments minus one.
    #[wire(domain = Numeric)]
    pub sps_delta_qp_in_val_minus1: Vec<u32>,
    /// XOR with sps_delta_qp_in_val_minus1 at the same pivot to obtain the output QP increment.
    #[wire(domain = Contextual)]
    pub sps_delta_qp_diff_val: Vec<u32>,
}

impl VvcChromaQpTable {
    fn decode(b: &mut impl BitCursor, depth_minus8: u8) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let start = se_range(
            b,
            f.sps_qp_table_start_minus26,
            -26 - 6 * i32::from(depth_minus8),
            36,
        )?;
        let count = ue_max(b, f.sps_num_points_in_qp_table_minus1, (36 - start) as u32)?;
        let mut x = Vec::new();
        let mut y = Vec::new();
        for i in 0..=count {
            b.scope_indexed(f.point, i, |b| {
                x.push(ue32(b, f.sps_delta_qp_in_val_minus1)?);
                y.push(ue32(b, f.sps_delta_qp_diff_val)?);
                Ok::<_, VvcCodecError>(())
            })?;
        }
        Ok(Self {
            sps_qp_table_start_minus26: start,
            sps_delta_qp_in_val_minus1: x,
            sps_delta_qp_diff_val: y,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ref_pic_list_struct", spec = media_standards::H266_V4, syntax = "7.3.10", semantics = "7.4.11")]
#[wire_transient(num_ref_entries, domain = Numeric, doc = "Number of reference picture list entries.")]
pub struct VvcRefPicList {
    /// Long-term picture order counts are signalled in the picture or slice header.
    #[wire(domain = Flag)]
    pub ltrp_in_header_flag: Option<bool>,
    #[wire(skip)]
    pub entries: Vec<VvcReference>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "reference", spec = media_standards::H266_V4, syntax = "7.3.10", semantics = "7.4.11")]
pub struct VvcReference {
    /// Select a short-term reference when set and a long-term reference when clear.
    #[wire(domain = Flag)]
    pub st_ref_pic_flag: Option<bool>,
    /// Add one to obtain the POC magnitude except after the first entry when the SPS enables weighted prediction.
    #[wire(domain = Contextual)]
    pub abs_delta_poc_st: Option<u32>,
    /// Set for a negative short-term POC difference and clear for a nonnegative one.
    #[wire(domain = Flag)]
    pub strp_entry_sign_flag: Option<bool>,
    /// Long-term picture order count low bits when included in this list.
    #[wire(domain = Numeric)]
    pub rpls_poc_lsb_lt: Option<u16>,
}

impl VvcRefPicList {
    pub(super) fn decode(
        b: &mut impl BitCursor,
        long_term: bool,
        weighted: bool,
        poc_bits: u32,
        in_sps: bool,
    ) -> VvcCodecResult<Self> {
        let n = bounded_ue(b, Self::F.num_ref_entries, MAX_RPL_ENTRIES)?;
        let ltrp_in_header_flag = (in_sps && long_term && n > 0)
            .then(|| b.bit(Self::F.ltrp_in_header_flag))
            .transpose()?;
        let mut entries = Vec::new();
        let f = &VvcReference::F;
        for i in 0..n {
            entries.push(
                b.scope_indexed(VvcReference::SCHEMA.root, u32::from(i), |b| {
                    let st_ref_pic_flag =
                        long_term.then(|| b.bit(f.st_ref_pic_flag)).transpose()?;
                    let short = st_ref_pic_flag.unwrap_or(true);
                    let abs_delta_poc_st = short
                        .then(|| ue_max(b, f.abs_delta_poc_st, MAX_ABS_DELTA_POC_ST))
                        .transpose()?;
                    // Eq. (150) adds one except for weighted entries after the first.
                    let sign_present =
                        short && (!(weighted && i != 0) || abs_delta_poc_st != Some(0));
                    let strp_entry_sign_flag = sign_present
                        .then(|| b.bit(f.strp_entry_sign_flag))
                        .transpose()?;
                    let rpls_poc_lsb_lt = (in_sps && !short && ltrp_in_header_flag != Some(true))
                        .then(|| b.u16_bits(f.rpls_poc_lsb_lt, poc_bits))
                        .transpose()?;
                    Ok::<_, VvcCodecError>(VvcReference {
                        st_ref_pic_flag,
                        abs_delta_poc_st,
                        strp_entry_sign_flag,
                        rpls_poc_lsb_lt,
                    })
                })?,
            );
        }
        Ok(Self {
            ltrp_in_header_flag,
            entries,
        })
    }
}

/// Complete SPS header for the supported single-layer subset. Each field
/// follows the wire order in §7.3.2.4. Explicitly unsupported tools stop
/// parsing before any dependent field is consumed.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "seq_parameter_set_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
#[wire_scope(rbsp, doc = "Sequence parameter set RBSP.")]
#[wire_scope(list, doc = "Reference picture list index.")]
#[wire_transient(sps_poc_msb_cycle_flag, domain = Flag, doc = "The POC MSB cycle length is present.")]
#[wire_transient(
    sps_num_ref_pic_lists,
    domain = Numeric,
    doc = "Number of reference picture list candidates."
)]
#[wire_transient(
    sps_timing_hrd_params_present_flag,
    domain = Flag,
    doc = "Timing and HRD parameters follow."
)]
#[wire_transient(sps_vui_parameters_present_flag, domain = Flag, doc = "A VUI payload follows.")]
#[wire_transient(sps_vui_alignment_zero_bit, domain = Reserved, doc = "Zero padding to byte alignment.")]
#[wire_opaque(vui_payload, doc = "H.274 VUI payload in its declared byte range.")]
pub struct VvcSequenceHeader {
    #[wire(skip)]
    pub prefix: VvcSpsPrefix,
    /// Number of bits in the POC MSB cycle minus one.
    #[wire(domain = Numeric)]
    pub sps_poc_msb_cycle_len_minus1: Option<u8>,
    /// Number of extra picture-header presence bytes, zero in V4.
    #[wire(domain = Numeric)]
    pub sps_num_extra_ph_bytes: u8,
    /// Number of extra slice-header presence bytes, zero in V4.
    #[wire(domain = Numeric)]
    pub sps_num_extra_sh_bytes: u8,
    /// DPB parameters are present for every sublayer.
    #[wire(domain = Flag)]
    pub sps_sublayer_dpb_params_flag: Option<bool>,
    #[wire(skip)]
    /// Decoded picture buffer limits.
    pub dpb_parameters: Vec<VvcDpbParameters>,
    /// Minimum log2 coding block size minus two.
    #[wire(domain = Numeric)]
    pub sps_log2_min_luma_coding_block_size_minus2: u8,
    /// Allow the PH to override partition constraints.
    #[wire(domain = Flag)]
    pub sps_partition_constraints_override_enabled_flag: bool,
    /// Minimum luma intra quadtree size relative to the minimum coding block.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_min_qt_min_cb_intra_slice_luma: u32,
    /// Maximum intra luma multi-type tree depth.
    #[wire(domain = Numeric)]
    pub sps_max_mtt_hierarchy_depth_intra_slice_luma: u32,
    /// Maximum intra luma binary split relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_max_bt_min_qt_intra_slice_luma: Option<u32>,
    /// Maximum intra luma ternary split relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_max_tt_min_qt_intra_slice_luma: Option<u32>,
    /// Separate intra partition trees for chroma.
    #[wire(domain = Flag)]
    pub sps_qtbtt_dual_tree_intra_flag: Option<bool>,
    /// Minimum chroma intra quadtree relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_min_qt_min_cb_intra_slice_chroma: Option<u32>,
    /// Maximum intra chroma multi-type tree depth.
    #[wire(domain = Numeric)]
    pub sps_max_mtt_hierarchy_depth_intra_slice_chroma: Option<u32>,
    /// Maximum intra chroma binary split relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_max_bt_min_qt_intra_slice_chroma: Option<u32>,
    /// Maximum intra chroma ternary split relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_max_tt_min_qt_intra_slice_chroma: Option<u32>,
    /// Minimum inter quadtree relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_min_qt_min_cb_inter_slice: u32,
    /// Maximum inter multi-type tree depth.
    #[wire(domain = Numeric)]
    pub sps_max_mtt_hierarchy_depth_inter_slice: u32,
    /// Maximum inter binary split relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_max_bt_min_qt_inter_slice: Option<u32>,
    /// Maximum inter ternary split relative size.
    #[wire(domain = Numeric)]
    pub sps_log2_diff_max_tt_min_qt_inter_slice: Option<u32>,
    /// Maximum luma transform size is 64 samples when set and 32 when clear.
    #[wire(domain = Flag)]
    pub sps_max_luma_transform_size_64_flag: Option<bool>,
    /// Allow transform skip.
    #[wire(domain = Flag)]
    pub sps_transform_skip_enabled_flag: bool,
    /// Largest skipped transform log2 size minus two.
    #[wire(domain = Numeric)]
    pub sps_log2_transform_skip_max_size_minus2: Option<u8>,
    /// Allow block differential pulse-code modulation.
    #[wire(domain = Flag)]
    pub sps_bdpcm_enabled_flag: Option<bool>,
    /// Allow multiple transform selection.
    #[wire(domain = Flag)]
    pub sps_mts_enabled_flag: bool,
    /// Explicit transform selection for intra blocks.
    #[wire(domain = Flag)]
    pub sps_explicit_mts_intra_enabled_flag: Option<bool>,
    /// Explicit transform selection for inter blocks.
    #[wire(domain = Flag)]
    pub sps_explicit_mts_inter_enabled_flag: Option<bool>,
    /// Allow low-frequency non-separable transforms.
    #[wire(domain = Flag)]
    pub sps_lfnst_enabled_flag: bool,
    /// Allow joint CbCr coding.
    #[wire(domain = Flag)]
    pub sps_joint_cbcr_enabled_flag: Option<bool>,
    /// Use one QP table for all chroma components.
    #[wire(domain = Flag)]
    pub sps_same_qp_table_for_chroma_flag: Option<bool>,
    #[wire(skip)]
    /// Chroma QP mapping tables.
    pub chroma_qp_tables: Vec<VvcChromaQpTable>,
    /// Allow sample adaptive offsets.
    #[wire(domain = Flag)]
    pub sps_sao_enabled_flag: bool,
    /// Allow adaptive loop filtering.
    #[wire(domain = Flag)]
    pub sps_alf_enabled_flag: bool,
    /// Allow cross-component adaptive loop filtering.
    #[wire(domain = Flag)]
    pub sps_ccalf_enabled_flag: Option<bool>,
    /// Allow luma mapping and chroma scaling.
    #[wire(domain = Flag)]
    pub sps_lmcs_enabled_flag: bool,
    /// Allow weighted prediction in P slices.
    #[wire(domain = Flag)]
    pub sps_weighted_pred_flag: bool,
    /// Allow weighted prediction in B slices.
    #[wire(domain = Flag)]
    pub sps_weighted_bipred_flag: bool,
    /// Long-term references may appear in lists.
    #[wire(domain = Flag)]
    pub sps_long_term_ref_pics_flag: bool,
    /// Enable inter-layer prediction.
    #[wire(domain = Flag)]
    pub sps_inter_layer_prediction_enabled_flag: Option<bool>,
    /// Include reference picture lists in IDR pictures.
    #[wire(domain = Flag)]
    pub sps_idr_rpl_present_flag: bool,
    /// Infer list one from list zero.
    #[wire(domain = Flag)]
    pub sps_rpl1_same_as_rpl0_flag: bool,
    #[wire(skip)]
    /// Reference picture list candidates.
    pub ref_pic_lists: Vec<Vec<VvcRefPicList>>,
    /// Allow horizontal reference wraparound.
    #[wire(domain = Flag)]
    pub sps_ref_wraparound_enabled_flag: bool,
    /// Allow temporal motion vector prediction.
    #[wire(domain = Flag)]
    pub sps_temporal_mvp_enabled_flag: bool,
    /// Allow subblock temporal prediction.
    #[wire(domain = Flag)]
    pub sps_sbtmvp_enabled_flag: Option<bool>,
    /// Allow adaptive motion vector resolution.
    #[wire(domain = Flag)]
    pub sps_amvr_enabled_flag: bool,
    /// Allow bidirectional optical flow.
    #[wire(domain = Flag)]
    pub sps_bdof_enabled_flag: bool,
    /// Signal the bidirectional optical flow disable flag in the picture header.
    #[wire(domain = Flag)]
    pub sps_bdof_control_present_in_ph_flag: Option<bool>,
    /// Allow symmetric motion vector differences.
    #[wire(domain = Flag)]
    pub sps_smvd_enabled_flag: bool,
    /// Allow decoder motion vector refinement.
    #[wire(domain = Flag)]
    pub sps_dmvr_enabled_flag: bool,
    /// Signal the decoder-side motion refinement disable flag in the picture header.
    #[wire(domain = Flag)]
    pub sps_dmvr_control_present_in_ph_flag: Option<bool>,
    /// Allow merge mode with motion vector differences.
    #[wire(domain = Flag)]
    pub sps_mmvd_enabled_flag: bool,
    /// Signal full-pixel precision in picture headers.
    #[wire(domain = Flag)]
    pub sps_mmvd_fullpel_only_enabled_flag: Option<bool>,
    /// Six minus maximum merge candidates.
    #[wire(domain = Numeric)]
    pub sps_six_minus_max_num_merge_cand: u8,
    /// Allow subblock transforms.
    #[wire(domain = Flag)]
    pub sps_sbt_enabled_flag: bool,
    /// Allow affine motion compensation.
    #[wire(domain = Flag)]
    pub sps_affine_enabled_flag: bool,
    /// Five minus maximum subblock merge candidates.
    #[wire(domain = Numeric)]
    pub sps_five_minus_max_num_subblock_merge_cand: Option<u8>,
    /// Allow six-parameter affine prediction.
    #[wire(domain = Flag)]
    pub sps_6param_affine_enabled_flag: Option<bool>,
    /// Allow adaptive resolution for affine prediction.
    #[wire(domain = Flag)]
    pub sps_affine_amvr_enabled_flag: Option<bool>,
    /// Allow affine optical flow refinement.
    #[wire(domain = Flag)]
    pub sps_affine_prof_enabled_flag: Option<bool>,
    /// Signal the affine prediction refinement disable flag in the picture header.
    #[wire(domain = Flag)]
    pub sps_prof_control_present_in_ph_flag: Option<bool>,
    /// Allow bidirectional prediction with coding-unit weights.
    #[wire(domain = Flag)]
    pub sps_bcw_enabled_flag: bool,
    /// Allow combined inter and intra prediction.
    #[wire(domain = Flag)]
    pub sps_ciip_enabled_flag: bool,
    /// Allow geometric partitioning.
    #[wire(domain = Flag)]
    pub sps_gpm_enabled_flag: Option<bool>,
    /// Difference between merge and geometric candidate limits.
    #[wire(domain = Numeric)]
    pub sps_max_num_merge_cand_minus_max_num_gpm_cand: Option<u8>,
    /// Log2 parallel merge level minus two.
    #[wire(domain = Numeric)]
    pub sps_log2_parallel_merge_level_minus2: u32,
    /// Allow intra subpartitions.
    #[wire(domain = Flag)]
    pub sps_isp_enabled_flag: bool,
    /// Allow multiple reference lines.
    #[wire(domain = Flag)]
    pub sps_mrl_enabled_flag: bool,
    /// Allow matrix-based intra prediction.
    #[wire(domain = Flag)]
    pub sps_mip_enabled_flag: bool,
    /// Allow cross-component linear prediction.
    #[wire(domain = Flag)]
    pub sps_cclm_enabled_flag: Option<bool>,
    /// Chroma is horizontally collocated with luma when set, otherwise shifted right by half a luma sample.
    #[wire(domain = Flag)]
    pub sps_chroma_horizontal_collocated_flag: Option<bool>,
    /// Chroma is vertically collocated with luma when set, otherwise shifted down by half a luma sample.
    #[wire(domain = Flag)]
    pub sps_chroma_vertical_collocated_flag: Option<bool>,
    /// Allow palette coding.
    #[wire(domain = Flag)]
    pub sps_palette_enabled_flag: bool,
    /// Allow adaptive colour transform.
    #[wire(domain = Flag)]
    pub sps_act_enabled_flag: Option<bool>,
    /// The minimum transform skip QP is four plus six times this value.
    #[wire(domain = Numeric)]
    pub sps_min_qp_prime_ts: Option<u32>,
    /// Allow intra block copy.
    #[wire(domain = Flag)]
    pub sps_ibc_enabled_flag: bool,
    /// Six minus maximum intra block copy merge candidates.
    #[wire(domain = Numeric)]
    pub sps_six_minus_max_num_ibc_merge_cand: Option<u8>,
    /// Enable luma-adaptive deblocking.
    #[wire(domain = Flag)]
    pub sps_ladf_enabled_flag: bool,
    /// Allow explicit scaling list APS references.
    #[wire(domain = Flag)]
    pub sps_explicit_scaling_list_enabled_flag: bool,
    /// Disable scaling for low-frequency non-separable transforms.
    #[wire(domain = Flag)]
    pub sps_scaling_matrix_for_lfnst_disabled_flag: Option<bool>,
    /// Disable scaling for an alternative colour space.
    #[wire(domain = Flag)]
    pub sps_scaling_matrix_for_alternative_colour_space_disabled_flag: Option<bool>,
    /// Scaling matrices apply to unconverted residuals when set and colour-converted residuals when clear.
    #[wire(domain = Flag)]
    pub sps_scaling_matrix_designated_colour_space_flag: Option<bool>,
    /// Allow dependent quantization.
    #[wire(domain = Flag)]
    pub sps_dep_quant_enabled_flag: bool,
    /// Allow sign data hiding.
    #[wire(domain = Flag)]
    pub sps_sign_data_hiding_enabled_flag: bool,
    /// Permit suppression of in-loop filtering across virtual boundaries.
    #[wire(domain = Flag)]
    pub sps_virtual_boundaries_enabled_flag: bool,
    /// Explicit SPS timing and HRD schedules for the single-layer OLS.
    #[wire(skip)]
    pub timing_hrd: Option<VvcTimingHrd>,
    /// Each picture represents a field when set and a frame when clear.
    #[wire(domain = Flag)]
    pub sps_field_seq_flag: bool,
    /// Declared H.274 VUI payload byte count minus one.
    #[wire(domain = Numeric)]
    pub sps_vui_payload_size_minus1: Option<u32>,
    /// SPS extensions are present.
    #[wire(domain = Flag)]
    pub sps_extension_flag: bool,
}

impl VvcSequenceHeader {
    fn decode(b: &mut impl RbspBitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let prefix = b.scope(VvcSpsPrefix::SCHEMA.root, VvcSpsPrefix::decode)?;
        let format = prefix
            .sample_format
            .ok_or_else(|| VvcCodecError::unsupported("subpictures"))?;
        let chroma = prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome;
        if prefix.profile_tier_level.is_none() {
            return Err(VvcCodecError::picture(
                "single-layer SPS requires profile-tier-level",
            ));
        }
        let sps_poc_msb_cycle_len_minus1 = b
            .bit(f.sps_poc_msb_cycle_flag)?
            .then(|| {
                bounded_ue(
                    b,
                    f.sps_poc_msb_cycle_len_minus1,
                    27 - format.sps_log2_max_pic_order_cnt_lsb_minus4,
                )
            })
            .transpose()?;
        let sps_num_extra_ph_bytes = no_extra_headers(b, f.sps_num_extra_ph_bytes)?;
        let sps_num_extra_sh_bytes = no_extra_headers(b, f.sps_num_extra_sh_bytes)?;
        let sps_sublayer_dpb_params_flag = (prefix.sps_max_sublayers_minus1 > 0)
            .then(|| b.bit(f.sps_sublayer_dpb_params_flag))
            .transpose()?;
        let dpb_parameters = VvcDpbParameters::decode(
            b,
            prefix.sps_max_sublayers_minus1,
            sps_sublayer_dpb_params_flag == Some(true),
        )?;
        let sps_log2_min_luma_coding_block_size_minus2 = bounded_ue(
            b,
            f.sps_log2_min_luma_coding_block_size_minus2,
            4.min(prefix.sps_log2_ctu_size_minus5 + 3),
        )?;

        // Eqs. (35) and (50)–(56): each split limit is relative to
        // the minimum quadtree size of the corresponding tree.
        let ctu_log2 = u32::from(prefix.sps_log2_ctu_size_minus5) + 5;
        let min_cb_log2 = u32::from(sps_log2_min_luma_coding_block_size_minus2) + 2;
        let max_qt_diff = ctu_log2.min(6) - min_cb_log2;
        let max_mtt_depth = 2 * (ctu_log2 - min_cb_log2);
        let sps_partition_constraints_override_enabled_flag =
            b.bit(f.sps_partition_constraints_override_enabled_flag)?;
        let sps_log2_diff_min_qt_min_cb_intra_slice_luma = ue_max(
            b,
            f.sps_log2_diff_min_qt_min_cb_intra_slice_luma,
            max_qt_diff,
        )?;
        let sps_max_mtt_hierarchy_depth_intra_slice_luma = ue_max(
            b,
            f.sps_max_mtt_hierarchy_depth_intra_slice_luma,
            max_mtt_depth,
        )?;
        let sps_log2_diff_max_bt_min_qt_intra_slice_luma =
            (sps_max_mtt_hierarchy_depth_intra_slice_luma != 0)
                .then(|| {
                    ue_max(
                        b,
                        f.sps_log2_diff_max_bt_min_qt_intra_slice_luma,
                        ctu_log2 - min_cb_log2 - sps_log2_diff_min_qt_min_cb_intra_slice_luma,
                    )
                })
                .transpose()?;
        let sps_log2_diff_max_tt_min_qt_intra_slice_luma =
            (sps_max_mtt_hierarchy_depth_intra_slice_luma != 0)
                .then(|| {
                    ue_max(
                        b,
                        f.sps_log2_diff_max_tt_min_qt_intra_slice_luma,
                        max_qt_diff - sps_log2_diff_min_qt_min_cb_intra_slice_luma,
                    )
                })
                .transpose()?;
        let sps_qtbtt_dual_tree_intra_flag = chroma
            .then(|| b.bit(f.sps_qtbtt_dual_tree_intra_flag))
            .transpose()?;
        let sps_log2_diff_min_qt_min_cb_intra_slice_chroma = (sps_qtbtt_dual_tree_intra_flag
            == Some(true))
        .then(|| {
            ue_max(
                b,
                f.sps_log2_diff_min_qt_min_cb_intra_slice_chroma,
                max_qt_diff,
            )
        })
        .transpose()?;
        let sps_max_mtt_hierarchy_depth_intra_slice_chroma = (sps_qtbtt_dual_tree_intra_flag
            == Some(true))
        .then(|| {
            ue_max(
                b,
                f.sps_max_mtt_hierarchy_depth_intra_slice_chroma,
                max_mtt_depth,
            )
        })
        .transpose()?;
        let sps_log2_diff_max_bt_min_qt_intra_slice_chroma =
            (sps_max_mtt_hierarchy_depth_intra_slice_chroma.unwrap_or(0) > 0)
                .then(|| {
                    ue_max(
                        b,
                        f.sps_log2_diff_max_bt_min_qt_intra_slice_chroma,
                        max_qt_diff - sps_log2_diff_min_qt_min_cb_intra_slice_chroma.unwrap_or(0),
                    )
                })
                .transpose()?;
        let sps_log2_diff_max_tt_min_qt_intra_slice_chroma =
            (sps_max_mtt_hierarchy_depth_intra_slice_chroma.unwrap_or(0) > 0)
                .then(|| {
                    ue_max(
                        b,
                        f.sps_log2_diff_max_tt_min_qt_intra_slice_chroma,
                        max_qt_diff - sps_log2_diff_min_qt_min_cb_intra_slice_chroma.unwrap_or(0),
                    )
                })
                .transpose()?;
        let sps_log2_diff_min_qt_min_cb_inter_slice =
            ue_max(b, f.sps_log2_diff_min_qt_min_cb_inter_slice, max_qt_diff)?;
        let sps_max_mtt_hierarchy_depth_inter_slice =
            ue_max(b, f.sps_max_mtt_hierarchy_depth_inter_slice, max_mtt_depth)?;
        let sps_log2_diff_max_bt_min_qt_inter_slice = (sps_max_mtt_hierarchy_depth_inter_slice > 0)
            .then(|| {
                ue_max(
                    b,
                    f.sps_log2_diff_max_bt_min_qt_inter_slice,
                    ctu_log2 - min_cb_log2 - sps_log2_diff_min_qt_min_cb_inter_slice,
                )
            })
            .transpose()?;
        let sps_log2_diff_max_tt_min_qt_inter_slice = (sps_max_mtt_hierarchy_depth_inter_slice > 0)
            .then(|| {
                ue_max(
                    b,
                    f.sps_log2_diff_max_tt_min_qt_inter_slice,
                    max_qt_diff - sps_log2_diff_min_qt_min_cb_inter_slice,
                )
            })
            .transpose()?;
        let sps_max_luma_transform_size_64_flag = (prefix.sps_log2_ctu_size_minus5 > 0)
            .then(|| b.bit(f.sps_max_luma_transform_size_64_flag))
            .transpose()?;

        let sps_transform_skip_enabled_flag = b.bit(f.sps_transform_skip_enabled_flag)?;
        let sps_log2_transform_skip_max_size_minus2 = sps_transform_skip_enabled_flag
            .then(|| bounded_ue(b, f.sps_log2_transform_skip_max_size_minus2, 3))
            .transpose()?;
        let sps_bdpcm_enabled_flag = sps_transform_skip_enabled_flag
            .then(|| b.bit(f.sps_bdpcm_enabled_flag))
            .transpose()?;
        let sps_mts_enabled_flag = b.bit(f.sps_mts_enabled_flag)?;
        let sps_explicit_mts_intra_enabled_flag = sps_mts_enabled_flag
            .then(|| b.bit(f.sps_explicit_mts_intra_enabled_flag))
            .transpose()?;
        let sps_explicit_mts_inter_enabled_flag = sps_mts_enabled_flag
            .then(|| b.bit(f.sps_explicit_mts_inter_enabled_flag))
            .transpose()?;
        let sps_lfnst_enabled_flag = b.bit(f.sps_lfnst_enabled_flag)?;

        let sps_joint_cbcr_enabled_flag = chroma
            .then(|| b.bit(f.sps_joint_cbcr_enabled_flag))
            .transpose()?;
        let sps_same_qp_table_for_chroma_flag = chroma
            .then(|| b.bit(f.sps_same_qp_table_for_chroma_flag))
            .transpose()?;
        let chroma_qp_tables = {
            let n = match sps_same_qp_table_for_chroma_flag {
                None => 0,
                Some(true) => 1,
                Some(false) if sps_joint_cbcr_enabled_flag == Some(true) => 3,
                Some(false) => 2,
            };
            (0..n)
                .map(|i| {
                    b.scope_indexed(VvcChromaQpTable::SCHEMA.root, i, |b| {
                        VvcChromaQpTable::decode(b, format.sps_bitdepth_minus8)
                    })
                })
                .collect::<VvcCodecResult<_>>()?
        };

        let sps_sao_enabled_flag = b.bit(f.sps_sao_enabled_flag)?;
        let sps_alf_enabled_flag = b.bit(f.sps_alf_enabled_flag)?;
        let sps_ccalf_enabled_flag = (sps_alf_enabled_flag && chroma)
            .then(|| b.bit(f.sps_ccalf_enabled_flag))
            .transpose()?;
        let sps_lmcs_enabled_flag = b.bit(f.sps_lmcs_enabled_flag)?;
        let sps_weighted_pred_flag = b.bit(f.sps_weighted_pred_flag)?;
        let sps_weighted_bipred_flag = b.bit(f.sps_weighted_bipred_flag)?;
        let sps_long_term_ref_pics_flag = b.bit(f.sps_long_term_ref_pics_flag)?;
        let sps_inter_layer_prediction_enabled_flag = (prefix.sps_video_parameter_set_id != 0)
            .then(|| disabled(b, f.sps_inter_layer_prediction_enabled_flag))
            .transpose()?;
        let sps_idr_rpl_present_flag = b.bit(f.sps_idr_rpl_present_flag)?;
        let sps_rpl1_same_as_rpl0_flag = b.bit(f.sps_rpl1_same_as_rpl0_flag)?;
        let ref_pic_lists = {
            let mut lists = Vec::new();
            for i in 0..(if sps_rpl1_same_as_rpl0_flag { 1 } else { 2 }) {
                lists.push(b.scope_indexed(f.list, i, |b| {
                    let n = bounded_ue(b, f.sps_num_ref_pic_lists, MAX_RPL_COUNT)?;
                    (0..n)
                        .map(|j| {
                            b.scope_indexed(VvcRefPicList::SCHEMA.root, u32::from(j), |b| {
                                VvcRefPicList::decode(
                                    b,
                                    sps_long_term_ref_pics_flag,
                                    sps_weighted_pred_flag || sps_weighted_bipred_flag,
                                    u32::from(format.sps_log2_max_pic_order_cnt_lsb_minus4) + 4,
                                    true,
                                )
                            })
                        })
                        .collect::<VvcCodecResult<Vec<_>>>()
                })?);
            }
            lists
        };

        let sps_ref_wraparound_enabled_flag = b.bit(f.sps_ref_wraparound_enabled_flag)?;
        let sps_temporal_mvp_enabled_flag = b.bit(f.sps_temporal_mvp_enabled_flag)?;
        let sps_sbtmvp_enabled_flag = sps_temporal_mvp_enabled_flag
            .then(|| b.bit(f.sps_sbtmvp_enabled_flag))
            .transpose()?;
        let sps_amvr_enabled_flag = b.bit(f.sps_amvr_enabled_flag)?;
        let sps_bdof_enabled_flag = b.bit(f.sps_bdof_enabled_flag)?;
        let sps_bdof_control_present_in_ph_flag = sps_bdof_enabled_flag
            .then(|| b.bit(f.sps_bdof_control_present_in_ph_flag))
            .transpose()?;
        let sps_smvd_enabled_flag = b.bit(f.sps_smvd_enabled_flag)?;
        let sps_dmvr_enabled_flag = b.bit(f.sps_dmvr_enabled_flag)?;
        let sps_dmvr_control_present_in_ph_flag = sps_dmvr_enabled_flag
            .then(|| b.bit(f.sps_dmvr_control_present_in_ph_flag))
            .transpose()?;
        let sps_mmvd_enabled_flag = b.bit(f.sps_mmvd_enabled_flag)?;
        let sps_mmvd_fullpel_only_enabled_flag = sps_mmvd_enabled_flag
            .then(|| b.bit(f.sps_mmvd_fullpel_only_enabled_flag))
            .transpose()?;
        let sps_six_minus_max_num_merge_cand =
            bounded_ue(b, f.sps_six_minus_max_num_merge_cand, 5)?;
        let sps_sbt_enabled_flag = b.bit(f.sps_sbt_enabled_flag)?;
        let sps_affine_enabled_flag = b.bit(f.sps_affine_enabled_flag)?;
        let sps_five_minus_max_num_subblock_merge_cand = sps_affine_enabled_flag
            .then(|| bounded_ue(b, f.sps_five_minus_max_num_subblock_merge_cand, 5))
            .transpose()?;
        let sps_6param_affine_enabled_flag = sps_affine_enabled_flag
            .then(|| b.bit(f.sps_6param_affine_enabled_flag))
            .transpose()?;
        let sps_affine_amvr_enabled_flag = (sps_affine_enabled_flag && sps_amvr_enabled_flag)
            .then(|| b.bit(f.sps_affine_amvr_enabled_flag))
            .transpose()?;
        let sps_affine_prof_enabled_flag = sps_affine_enabled_flag
            .then(|| b.bit(f.sps_affine_prof_enabled_flag))
            .transpose()?;
        let sps_prof_control_present_in_ph_flag = (sps_affine_prof_enabled_flag == Some(true))
            .then(|| b.bit(f.sps_prof_control_present_in_ph_flag))
            .transpose()?;
        let sps_bcw_enabled_flag = b.bit(f.sps_bcw_enabled_flag)?;
        let sps_ciip_enabled_flag = b.bit(f.sps_ciip_enabled_flag)?;
        let sps_gpm_enabled_flag = (sps_six_minus_max_num_merge_cand <= 4)
            .then(|| b.bit(f.sps_gpm_enabled_flag))
            .transpose()?;
        let sps_max_num_merge_cand_minus_max_num_gpm_cand = (sps_gpm_enabled_flag == Some(true)
            && sps_six_minus_max_num_merge_cand <= 3)
            .then(|| {
                bounded_ue(
                    b,
                    f.sps_max_num_merge_cand_minus_max_num_gpm_cand,
                    4 - sps_six_minus_max_num_merge_cand,
                )
            })
            .transpose()?;

        let sps_log2_parallel_merge_level_minus2 =
            ue_max(b, f.sps_log2_parallel_merge_level_minus2, ctu_log2 - 2)?;
        let sps_isp_enabled_flag = b.bit(f.sps_isp_enabled_flag)?;
        let sps_mrl_enabled_flag = b.bit(f.sps_mrl_enabled_flag)?;
        let sps_mip_enabled_flag = b.bit(f.sps_mip_enabled_flag)?;
        let sps_cclm_enabled_flag = chroma.then(|| b.bit(f.sps_cclm_enabled_flag)).transpose()?;
        let sps_chroma_horizontal_collocated_flag = (prefix.sps_chroma_format_idc
            == VvcChromaFormat::Yuv420)
            .then(|| b.bit(f.sps_chroma_horizontal_collocated_flag))
            .transpose()?;
        let sps_chroma_vertical_collocated_flag = (prefix.sps_chroma_format_idc
            == VvcChromaFormat::Yuv420)
            .then(|| b.bit(f.sps_chroma_vertical_collocated_flag))
            .transpose()?;
        let sps_palette_enabled_flag = b.bit(f.sps_palette_enabled_flag)?;
        let sps_act_enabled_flag = (prefix.sps_chroma_format_idc == VvcChromaFormat::Yuv444
            && sps_max_luma_transform_size_64_flag != Some(true))
        .then(|| b.bit(f.sps_act_enabled_flag))
        .transpose()?;
        let sps_min_qp_prime_ts = (sps_transform_skip_enabled_flag || sps_palette_enabled_flag)
            .then(|| ue32(b, f.sps_min_qp_prime_ts))
            .transpose()?;
        let sps_ibc_enabled_flag = b.bit(f.sps_ibc_enabled_flag)?;
        let sps_six_minus_max_num_ibc_merge_cand = sps_ibc_enabled_flag
            .then(|| bounded_ue(b, f.sps_six_minus_max_num_ibc_merge_cand, 5))
            .transpose()?;
        let sps_ladf_enabled_flag = disabled(b, f.sps_ladf_enabled_flag)?;

        let sps_explicit_scaling_list_enabled_flag =
            b.bit(f.sps_explicit_scaling_list_enabled_flag)?;
        let sps_scaling_matrix_for_lfnst_disabled_flag = (sps_explicit_scaling_list_enabled_flag
            && sps_lfnst_enabled_flag)
            .then(|| b.bit(f.sps_scaling_matrix_for_lfnst_disabled_flag))
            .transpose()?;
        let sps_scaling_matrix_for_alternative_colour_space_disabled_flag =
            (sps_explicit_scaling_list_enabled_flag && sps_act_enabled_flag == Some(true))
                .then(|| b.bit(f.sps_scaling_matrix_for_alternative_colour_space_disabled_flag))
                .transpose()?;
        let sps_scaling_matrix_designated_colour_space_flag =
            (sps_scaling_matrix_for_alternative_colour_space_disabled_flag == Some(true))
                .then(|| b.bit(f.sps_scaling_matrix_designated_colour_space_flag))
                .transpose()?;
        let sps_dep_quant_enabled_flag = b.bit(f.sps_dep_quant_enabled_flag)?;
        let sps_sign_data_hiding_enabled_flag = b.bit(f.sps_sign_data_hiding_enabled_flag)?;
        let sps_virtual_boundaries_enabled_flag =
            disabled(b, f.sps_virtual_boundaries_enabled_flag)?;

        let timing_hrd = b
            .bit(f.sps_timing_hrd_params_present_flag)?
            .then(|| {
                b.scope(VvcTimingHrd::SCHEMA.root, |b| {
                    VvcTimingHrd::decode(b, prefix.sps_max_sublayers_minus1)
                })
            })
            .transpose()?;
        let sps_field_seq_flag = b.bit(f.sps_field_seq_flag)?;
        let sps_vui_payload_size_minus1 = if b.bit(f.sps_vui_parameters_present_flag)? {
            let size = ue_max(b, f.sps_vui_payload_size_minus1, MAX_VUI_BYTES - 1)?;
            while !b.is_byte_aligned() {
                zero(b, f.sps_vui_alignment_zero_bit)?;
            }
            b.bit_range(f.vui_payload, (size + 1) * 8)?;
            Some(size)
        } else {
            None
        };
        let sps_extension_flag = disabled(b, f.sps_extension_flag)?;
        trailing_bits(b)?;
        Ok(Self {
            prefix,
            sps_poc_msb_cycle_len_minus1,
            sps_num_extra_ph_bytes,
            sps_num_extra_sh_bytes,
            sps_sublayer_dpb_params_flag,
            dpb_parameters,
            sps_log2_min_luma_coding_block_size_minus2,
            sps_partition_constraints_override_enabled_flag,
            sps_log2_diff_min_qt_min_cb_intra_slice_luma,
            sps_max_mtt_hierarchy_depth_intra_slice_luma,
            sps_log2_diff_max_bt_min_qt_intra_slice_luma,
            sps_log2_diff_max_tt_min_qt_intra_slice_luma,
            sps_qtbtt_dual_tree_intra_flag,
            sps_log2_diff_min_qt_min_cb_intra_slice_chroma,
            sps_max_mtt_hierarchy_depth_intra_slice_chroma,
            sps_log2_diff_max_bt_min_qt_intra_slice_chroma,
            sps_log2_diff_max_tt_min_qt_intra_slice_chroma,
            sps_log2_diff_min_qt_min_cb_inter_slice,
            sps_max_mtt_hierarchy_depth_inter_slice,
            sps_log2_diff_max_bt_min_qt_inter_slice,
            sps_log2_diff_max_tt_min_qt_inter_slice,
            sps_max_luma_transform_size_64_flag,
            sps_transform_skip_enabled_flag,
            sps_log2_transform_skip_max_size_minus2,
            sps_bdpcm_enabled_flag,
            sps_mts_enabled_flag,
            sps_explicit_mts_intra_enabled_flag,
            sps_explicit_mts_inter_enabled_flag,
            sps_lfnst_enabled_flag,
            sps_joint_cbcr_enabled_flag,
            sps_same_qp_table_for_chroma_flag,
            chroma_qp_tables,
            sps_sao_enabled_flag,
            sps_alf_enabled_flag,
            sps_ccalf_enabled_flag,
            sps_lmcs_enabled_flag,
            sps_weighted_pred_flag,
            sps_weighted_bipred_flag,
            sps_long_term_ref_pics_flag,
            sps_inter_layer_prediction_enabled_flag,
            sps_idr_rpl_present_flag,
            sps_rpl1_same_as_rpl0_flag,
            ref_pic_lists,
            sps_ref_wraparound_enabled_flag,
            sps_temporal_mvp_enabled_flag,
            sps_sbtmvp_enabled_flag,
            sps_amvr_enabled_flag,
            sps_bdof_enabled_flag,
            sps_bdof_control_present_in_ph_flag,
            sps_smvd_enabled_flag,
            sps_dmvr_enabled_flag,
            sps_dmvr_control_present_in_ph_flag,
            sps_mmvd_enabled_flag,
            sps_mmvd_fullpel_only_enabled_flag,
            sps_six_minus_max_num_merge_cand,
            sps_sbt_enabled_flag,
            sps_affine_enabled_flag,
            sps_five_minus_max_num_subblock_merge_cand,
            sps_6param_affine_enabled_flag,
            sps_affine_amvr_enabled_flag,
            sps_affine_prof_enabled_flag,
            sps_prof_control_present_in_ph_flag,
            sps_bcw_enabled_flag,
            sps_ciip_enabled_flag,
            sps_gpm_enabled_flag,
            sps_max_num_merge_cand_minus_max_num_gpm_cand,
            sps_log2_parallel_merge_level_minus2,
            sps_isp_enabled_flag,
            sps_mrl_enabled_flag,
            sps_mip_enabled_flag,
            sps_cclm_enabled_flag,
            sps_chroma_horizontal_collocated_flag,
            sps_chroma_vertical_collocated_flag,
            sps_palette_enabled_flag,
            sps_act_enabled_flag,
            sps_min_qp_prime_ts,
            sps_ibc_enabled_flag,
            sps_six_minus_max_num_ibc_merge_cand,
            sps_ladf_enabled_flag,
            sps_explicit_scaling_list_enabled_flag,
            sps_scaling_matrix_for_lfnst_disabled_flag,
            sps_scaling_matrix_for_alternative_colour_space_disabled_flag,
            sps_scaling_matrix_designated_colour_space_flag,
            sps_dep_quant_enabled_flag,
            sps_sign_data_hiding_enabled_flag,
            sps_virtual_boundaries_enabled_flag,
            timing_hrd,
            sps_field_seq_flag,
            sps_vui_payload_size_minus1,
            sps_extension_flag,
        })
    }
}

// §7.4.3.4 requires zero for V4, allows future lengths of one or two.
fn no_extra_headers(b: &mut impl BitCursor, field: wire_codec::FieldSpec) -> VvcCodecResult<u8> {
    b.try_map_bits(field, 2, |n| match n {
        0 => Ok(0),
        1 | 2 => Err(VvcCodecError::unsupported(field.descriptor().name)),
        _ => Err(VvcCodecError::invalid(field, n)),
    })
}

impl WireInspect for VvcSequenceHeader {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), Self::decode)
    }
}

/// Complete single-layer VPS, with one inferred output layer set and PTL.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "video_parameter_set_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
#[wire_scope(rbsp, doc = "Video parameter set RBSP.")]
#[wire_transient(
    vps_ptl_alignment_zero_bit,
    domain = Reserved,
    doc = "Zero padding before profile-tier-level."
)]
pub struct VvcVideoParameters {
    #[wire(skip)]
    pub prefix: crate::VvcVpsPrefix,
    #[wire(skip)]
    pub profile_tier_level: crate::VvcProfileTierLevel,
    /// Additional VPS extension data may follow when set.
    #[wire(domain = Flag)]
    pub vps_extension_flag: bool,
}

impl WireInspect for VvcVideoParameters {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), |b| {
            let prefix = b.scope(
                crate::VvcVpsPrefix::SCHEMA.root,
                crate::VvcVpsPrefix::decode,
            )?;
            if prefix.vps_max_layers_minus1 != 0 {
                return Err(VvcCodecError::unsupported("multi-layer VPS"));
            }
            while !b.is_byte_aligned() {
                zero(b, Self::F.vps_ptl_alignment_zero_bit)?;
            }
            let profile_tier_level = b.scope(crate::VvcProfileTierLevel::SCHEMA.root, |b| {
                crate::VvcProfileTierLevel::decode(b, prefix.vps_max_sublayers_minus1)
            })?;
            let vps_extension_flag = disabled(b, Self::F.vps_extension_flag)?;
            trailing_bits(b)?;
            Ok(Self {
                prefix,
                profile_tier_level,
                vps_extension_flag,
            })
        })
    }
}
