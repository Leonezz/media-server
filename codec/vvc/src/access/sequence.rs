//! SPS syntax needed to locate picture and slice headers.
//! The cursor here starts at the first EBSP byte (after the NAL header).
use super::{VvcSubpictureLayout, VvcTimingHrd, VvcVuiParameters, se_range, ue_max, virtual_axis};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcSpsPrefix,
    params::{bounded_ue, ue32},
    profile::zero,
    syntax::trailing_bits,
};
use wire_codec::{BitCursor, ByteCursor, RbspByteCursor, StructSchema, WireInspect, WireSchema};

pub(crate) const MAX_DPB_PICTURES: u8 = 16; // §A.4.2, Eq. (1595)
const MAX_RPL_ENTRIES: u8 = MAX_DPB_PICTURES + 13; // §7.4.11
const MAX_RPL_COUNT: u8 = 64;
const MAX_VUI_BYTES: u32 = 1024;
const MAX_ABS_DELTA_POC_ST: u32 = (1 << 15) - 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ladf_interval", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
pub struct VvcLadfInterval {
    /// Luma-adaptive deblocking QP offset above this threshold.
    #[wire(domain = Numeric)]
    pub sps_ladf_qp_offset: i32,
    /// Increase from the previous interval's lower bound minus one.
    #[wire(domain = Numeric)]
    pub sps_ladf_delta_threshold_minus1: u32,
}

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
    pub(super) fn decode(
        b: &mut impl BitCursor,
        max_tid: u8,
        all: bool,
    ) -> VvcCodecResult<Vec<Self>> {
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
        // Each pivot in both axes must stay in [-QpBdOffset, 63].
        // Subsequent increments are non-negative, so only the remaining
        // upper range needs accounting.
        let mut room_in = (63 - 26 - start) as u32;
        let mut room_out = room_in;
        for i in 0..=count {
            b.scope_indexed(f.point, i, |b| {
                let dx = ue_max(b, f.sps_delta_qp_in_val_minus1, room_in - 1 - (count - i))?;
                let diff = b.try_map_ue(f.sps_delta_qp_diff_val, |v| {
                    if (v ^ u64::from(dx)) > u64::from(room_out) {
                        Err(VvcCodecError::invalid(f.sps_delta_qp_diff_val, v))
                    } else {
                        Ok(v as u32)
                    }
                })?;
                x.push(dx);
                y.push(diff);
                room_in -= dx + 1;
                room_out -= dx ^ diff;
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
#[wire_transient(
    inter_layer_ref_pic_flag,
    domain = Flag,
    doc = "A direct reference layer index follows."
)]
pub struct VvcReference {
    /// Index in DirectRefLayerIdx, distinct from the VPS layer index and ID.
    #[wire(domain = Contextual)]
    pub ilrp_idx: Option<u8>,
    /// Select a short-term reference when both reference kinds are allowed.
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
        max_ilrp_idx: Option<u8>,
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
                    let ilrp_idx = if let Some(max) = max_ilrp_idx
                        && b.bit(f.inter_layer_ref_pic_flag)?
                    {
                        Some(bounded_ue(b, f.ilrp_idx, max)?)
                    } else {
                        None
                    };
                    let st_ref_pic_flag = (ilrp_idx.is_none() && long_term)
                        .then(|| b.bit(f.st_ref_pic_flag))
                        .transpose()?;
                    let short = ilrp_idx.is_none() && st_ref_pic_flag.unwrap_or(true);
                    let abs_delta_poc_st = short
                        .then(|| ue_max(b, f.abs_delta_poc_st, MAX_ABS_DELTA_POC_ST))
                        .transpose()?;
                    // Eq. (150) adds one except for weighted entries after the first.
                    let sign_present =
                        short && (!(weighted && i != 0) || abs_delta_poc_st != Some(0));
                    let strp_entry_sign_flag = sign_present
                        .then(|| b.bit(f.strp_entry_sign_flag))
                        .transpose()?;
                    let rpls_poc_lsb_lt = (in_sps
                        && st_ref_pic_flag == Some(false)
                        && ltrp_in_header_flag != Some(true))
                    .then(|| b.u16_bits(f.rpls_poc_lsb_lt, poc_bits))
                    .transpose()?;
                    Ok::<_, VvcCodecError>(VvcReference {
                        ilrp_idx,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sps_range_extension", spec = media_standards::H266_V4, syntax = "7.3.2.22", semantics = "7.4.3.22")]
pub struct VvcSpsRangeExtension {
    /// Extend coefficient dynamic range.
    #[wire(domain = Flag)]
    pub sps_extended_precision_flag: bool,
    /// Signal the transform-skip Rice parameter in each eligible slice.
    #[wire(domain = Flag)]
    pub sps_ts_residual_coding_rice_present_in_sh_flag: Option<bool>,
    /// Extended Rice coding for regular residuals.
    #[wire(domain = Flag)]
    pub sps_rrc_rice_extension_flag: bool,
    /// Carry Rice adaptation statistics between transform units.
    #[wire(domain = Flag)]
    pub sps_persistent_rice_adaptation_enabled_flag: bool,
    /// Signal reverse last significant coefficient coding per slice.
    #[wire(domain = Flag)]
    pub sps_reverse_last_sig_coeff_enabled_flag: bool,
}

impl VvcSpsRangeExtension {
    fn decode(b: &mut impl BitCursor, transform_skip: bool) -> VvcCodecResult<Self> {
        let f = &Self::F;
        Ok(Self {
            sps_extended_precision_flag: b.bit(f.sps_extended_precision_flag)?,
            sps_ts_residual_coding_rice_present_in_sh_flag: transform_skip
                .then(|| b.bit(f.sps_ts_residual_coding_rice_present_in_sh_flag))
                .transpose()?,
            sps_rrc_rice_extension_flag: b.bit(f.sps_rrc_rice_extension_flag)?,
            sps_persistent_rice_adaptation_enabled_flag: b
                .bit(f.sps_persistent_rice_adaptation_enabled_flag)?,
            sps_reverse_last_sig_coeff_enabled_flag: b
                .bit(f.sps_reverse_last_sig_coeff_enabled_flag)?,
        })
    }
}

/// Complete SPS header. Each field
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
#[wire_scope(
    vui_payload,
    doc = "H.274 parameters and payload alignment.",
    syntax = "7.3.2.21",
    semantics = "7.4.3.21"
)]
#[wire_transient(
    sps_ladf_enabled_flag,
    domain = Flag,
    doc = "The luma-adaptive deblocking intervals follow."
)]
#[wire_transient(
    sps_num_ladf_intervals_minus2,
    domain = Numeric,
    doc = "Number of intensity intervals minus two."
)]
#[wire_transient(
    sps_virtual_boundaries_present_flag,
    domain = Flag,
    doc = "Virtual boundaries are specified in the SPS."
)]
#[wire_transient(sps_num_ver_virtual_boundaries, domain = Numeric, doc = "Count of vertical boundaries.")]
#[wire_transient(
    sps_num_hor_virtual_boundaries,
    domain = Numeric,
    doc = "Count of horizontal boundaries."
)]
#[wire_scope(vertical_boundary, doc = "Vertical virtual boundary.")]
#[wire_scope(horizontal_boundary, doc = "Horizontal virtual boundary.")]
#[wire_scope(extra_ph, doc = "One extra picture-header bit presence indicator.")]
#[wire_scope(extra_sh, doc = "One extra slice-header bit presence indicator.")]
#[wire_transient(
    sps_num_extra_ph_bytes,
    domain = Numeric,
    doc = "Byte count of picture-header extra bit indicators."
)]
#[wire_transient(
    sps_num_extra_sh_bytes,
    domain = Numeric,
    doc = "Byte count of slice-header extra bit indicators."
)]
#[wire_transient(
    sps_range_extension_flag,
    domain = Flag,
    doc = "High bit-depth range extension follows."
)]
#[wire_opaque(sps_extension_data_flag, doc = "Reserved SPS extension data bits.")]
pub struct VvcSequenceHeader {
    #[wire(skip)]
    pub prefix: VvcSpsPrefix,
    #[wire(skip)]
    pub subpictures: Option<VvcSubpictureLayout>,
    /// Number of bits in the POC MSB cycle minus one.
    #[wire(domain = Numeric)]
    pub sps_poc_msb_cycle_len_minus1: Option<u8>,
    /// Presence indicators for additional picture-header bits.
    #[wire(domain = Flag)]
    pub sps_extra_ph_bit_present_flag: Vec<bool>,
    /// Presence indicators for additional slice-header bits.
    #[wire(domain = Flag)]
    pub sps_extra_sh_bit_present_flag: Vec<bool>,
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
    /// Deblocking QP offset in the lowest luma interval, if LADF is enabled.
    #[wire(domain = Numeric)]
    pub sps_ladf_lowest_interval_qp_offset: Option<i32>,
    #[wire(skip)]
    pub ladf_intervals: Vec<VvcLadfInterval>,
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
    /// Vertical boundary coordinates in units of eight luma samples minus one.
    #[wire(domain = Numeric)]
    pub sps_virtual_boundary_pos_x_minus1: Vec<u32>,
    /// Horizontal boundary coordinates in units of eight luma samples minus one.
    #[wire(domain = Numeric)]
    pub sps_virtual_boundary_pos_y_minus1: Vec<u32>,
    /// Explicit SPS timing and HRD schedules for the single-layer OLS.
    #[wire(skip)]
    pub timing_hrd: Option<VvcTimingHrd>,
    /// Each picture represents a field when set and a frame when clear.
    #[wire(domain = Flag)]
    pub sps_field_seq_flag: bool,
    /// Declared H.274 VUI payload byte count minus one.
    #[wire(domain = Numeric)]
    pub sps_vui_payload_size_minus1: Option<u32>,
    #[wire(skip)]
    pub vui: Option<VvcVuiParameters>,
    /// SPS extensions are present.
    #[wire(domain = Flag)]
    pub sps_extension_flag: bool,
    /// Reserved extension selector bits.
    #[wire(domain = Reserved)]
    pub sps_extension_7bits: Option<u8>,
    #[wire(skip)]
    pub range_extension: Option<VvcSpsRangeExtension>,
    #[wire(skip)]
    pub extension_data_bits: u32,
}

impl VvcSequenceHeader {
    /// H.274 §7.3. Only a signalled restriction excludes frame packing.
    pub(super) fn non_packed(&self) -> bool {
        self.vui
            .as_ref()
            .is_some_and(|v| v.vui_non_packed_constraint_flag)
    }

    /// H.274 §7.3. An absent flag imposes no SARI restriction.
    pub(super) fn constant_sar(&self) -> bool {
        self.vui
            .as_ref()
            .and_then(|v| v.vui_aspect_ratio_constant_flag)
            == Some(true)
    }

    /// §7.4.5 and Annex C.1. In a single-layer OLS, an omitted lower
    /// sublayer inherits the highest sublayer's DPB parameters.
    pub fn dpb_for_tid(&self, highest_tid: u8) -> Option<&VvcDpbParameters> {
        let index = if self.sps_sublayer_dpb_params_flag == Some(true) {
            usize::from(highest_tid.min(self.prefix.sps_max_sublayers_minus1))
        } else {
            0
        };
        self.dpb_parameters.get(index)
    }

    pub fn virtual_boundaries_present(&self) -> bool {
        !self.sps_virtual_boundary_pos_x_minus1.is_empty()
            || !self.sps_virtual_boundary_pos_y_minus1.is_empty()
    }

    fn decode(b: &mut impl RbspByteCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let mut prefix = b.scope(VvcSpsPrefix::SCHEMA.root, VvcSpsPrefix::decode)?;
        let subpictures = if prefix.sample_format.is_none() {
            let grid = b.scope(VvcSubpictureLayout::SCHEMA.root, |b| {
                VvcSubpictureLayout::decode(b, &prefix)
            })?;
            prefix.sample_format = Some(b.scope(
                crate::VvcSampleFormat::SCHEMA.root,
                crate::VvcSampleFormat::decode,
            )?);
            Some(grid)
        } else {
            None
        };
        let format = prefix
            .sample_format
            .expect("SPS sample format just decoded");
        let chroma = prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome;
        // §§7.3.2.4 and 7.4.3.4. Whether this SPS also applies to a
        // single-layer OLS can only be established when binding the VPS.
        let has_ptl = prefix.profile_tier_level.is_some();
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
        let extra_ph = crate::params::bounded_bits(b, f.sps_num_extra_ph_bytes, 2, 2)?;
        let sps_extra_ph_bit_present_flag = super::extra_bits(
            b,
            f.extra_ph,
            f.sps_extra_ph_bit_present_flag,
            usize::from(extra_ph) * 8,
        )?;
        let extra_sh = crate::params::bounded_bits(b, f.sps_num_extra_sh_bytes, 2, 2)?;
        let sps_extra_sh_bit_present_flag = super::extra_bits(
            b,
            f.extra_sh,
            f.sps_extra_sh_bit_present_flag,
            usize::from(extra_sh) * 8,
        )?;
        let sps_sublayer_dpb_params_flag = (has_ptl && prefix.sps_max_sublayers_minus1 > 0)
            .then(|| b.bit(f.sps_sublayer_dpb_params_flag))
            .transpose()?;
        let dpb_parameters = if has_ptl {
            VvcDpbParameters::decode(
                b,
                prefix.sps_max_sublayers_minus1,
                sps_sublayer_dpb_params_flag == Some(true),
            )?
        } else {
            Vec::new()
        };
        let sps_log2_min_luma_coding_block_size_minus2 = bounded_ue(
            b,
            f.sps_log2_min_luma_coding_block_size_minus2,
            4.min(prefix.sps_log2_ctu_size_minus5 + 3),
        )?;

        // Eqs. (35) and (50)–(56): each split limit is relative to
        // the minimum quadtree size of the corresponding tree.
        let ctu_log2 = u32::from(prefix.sps_log2_ctu_size_minus5) + 5;
        let min_cb_log2 = u32::from(sps_log2_min_luma_coding_block_size_minus2) + 2;
        if !prefix
            .sps_pic_width_max_in_luma_samples
            .is_multiple_of(1 << min_cb_log2)
            || !prefix
                .sps_pic_height_max_in_luma_samples
                .is_multiple_of(1 << min_cb_log2)
        {
            return Err(b.field_error(
                f.sps_log2_min_luma_coding_block_size_minus2,
                VvcCodecError::picture("SPS dimensions are not multiples of MinCbSizeY"),
            ));
        }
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
            .then(|| {
                super::permitted(
                    b,
                    f.sps_qtbtt_dual_tree_intra_flag,
                    sps_log2_diff_max_bt_min_qt_intra_slice_luma.unwrap_or(0)
                        <= max_qt_diff - sps_log2_diff_min_qt_min_cb_intra_slice_luma,
                )
            })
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
            .then(|| b.bit(f.sps_inter_layer_prediction_enabled_flag))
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
                                    // The active VCL layer narrows the index when the
                                    // candidate is selected in a PH or slice header.
                                    (sps_inter_layer_prediction_enabled_flag == Some(true))
                                        .then_some(VvcLayerId::MAX_ASSIGNED - 1),
                                )
                            })
                        })
                        .collect::<VvcCodecResult<Vec<_>>>()
                })?);
            }
            lists
        };

        let width_in_ctus = prefix
            .sps_pic_width_max_in_luma_samples
            .div_ceil(1 << ctu_log2);
        let wrap_allowed = subpictures.as_ref().is_none_or(|layout| {
            layout.regions.iter().all(|region| {
                region.sps_subpic_treated_as_pic_flag == Some(false)
                    || region.sps_subpic_width_minus1 + 1 == width_in_ctus
            })
        });
        let sps_ref_wraparound_enabled_flag =
            super::permitted(b, f.sps_ref_wraparound_enabled_flag, wrap_allowed)?;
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
            .then(|| ue_max(b, f.sps_min_qp_prime_ts, 8))
            .transpose()?;
        let sps_ibc_enabled_flag = b.bit(f.sps_ibc_enabled_flag)?;
        let sps_six_minus_max_num_ibc_merge_cand = sps_ibc_enabled_flag
            .then(|| bounded_ue(b, f.sps_six_minus_max_num_ibc_merge_cand, 5))
            .transpose()?;
        let mut ladf_intervals = Vec::new();
        let sps_ladf_lowest_interval_qp_offset = if b.bit(f.sps_ladf_enabled_flag)? {
            let count_minus2 = b.u8_bits(f.sps_num_ladf_intervals_minus2, 2)?;
            let lowest = se_range(b, f.sps_ladf_lowest_interval_qp_offset, -63, 63)?;
            let max_delta = (1 << (8 + format.sps_bitdepth_minus8)) - 3;
            for i in 0..=count_minus2 {
                ladf_intervals.push(b.scope_indexed(
                    VvcLadfInterval::SCHEMA.root,
                    i.into(),
                    |b| {
                        let f = &VvcLadfInterval::F;
                        Ok::<_, VvcCodecError>(VvcLadfInterval {
                            sps_ladf_qp_offset: se_range(b, f.sps_ladf_qp_offset, -63, 63)?,
                            sps_ladf_delta_threshold_minus1: ue_max(
                                b,
                                f.sps_ladf_delta_threshold_minus1,
                                max_delta,
                            )?,
                        })
                    },
                )?);
            }
            Some(lowest)
        } else {
            None
        };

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
        let sps_virtual_boundaries_enabled_flag = b.bit(f.sps_virtual_boundaries_enabled_flag)?;
        let boundaries = sps_virtual_boundaries_enabled_flag
            && b.try_map_bit(f.sps_virtual_boundaries_present_flag, |flag| {
                if (flag && prefix.sps_res_change_in_clvs_allowed_flag == Some(true))
                    || (!flag && subpictures.is_some())
                {
                    return Err(VvcCodecError::invalid(
                        f.sps_virtual_boundaries_present_flag,
                        flag,
                    ));
                }
                Ok(flag)
            })?;
        let (sps_virtual_boundary_pos_x_minus1, sps_virtual_boundary_pos_y_minus1) = if boundaries {
            let x = virtual_axis(
                b,
                f.sps_num_ver_virtual_boundaries,
                f.vertical_boundary,
                f.sps_virtual_boundary_pos_x_minus1,
                prefix.sps_pic_width_max_in_luma_samples,
                ctu_log2 as u8,
                false,
            )?;
            let y = virtual_axis(
                b,
                f.sps_num_hor_virtual_boundaries,
                f.horizontal_boundary,
                f.sps_virtual_boundary_pos_y_minus1,
                prefix.sps_pic_height_max_in_luma_samples,
                ctu_log2 as u8,
                x.is_empty(),
            )?;
            (x, y)
        } else {
            (Vec::new(), Vec::new())
        };

        let timing_hrd = (has_ptl && b.bit(f.sps_timing_hrd_params_present_flag)?)
            .then(|| {
                b.scope(VvcTimingHrd::SCHEMA.root, |b| {
                    VvcTimingHrd::decode(b, prefix.sps_max_sublayers_minus1)
                })
            })
            .transpose()?;
        let sps_field_seq_flag = b.bit(f.sps_field_seq_flag)?;
        let (sps_vui_payload_size_minus1, vui) = if b.bit(f.sps_vui_parameters_present_flag)? {
            let size = ue_max(b, f.sps_vui_payload_size_minus1, MAX_VUI_BYTES - 1)?;
            while !b.is_byte_aligned() {
                zero(b, f.sps_vui_alignment_zero_bit)?;
            }
            let value = b.with_rbsp_bytes((size + 1) as usize, |b| {
                b.scope(f.vui_payload, |b| {
                    VvcVuiParameters::decode(b, prefix.sps_chroma_format_idc, size + 1)
                })
            })?;
            (Some(size), Some(value))
        } else {
            (None, None)
        };
        let sps_extension_flag = b.bit(f.sps_extension_flag)?;
        let range = sps_extension_flag
            && super::permitted(
                b,
                f.sps_range_extension_flag,
                format.sps_bitdepth_minus8 > 2,
            )?;
        let sps_extension_7bits = sps_extension_flag
            .then(|| b.u8_bits(f.sps_extension_7bits, 7))
            .transpose()?;
        let range_extension = range
            .then(|| {
                b.scope(VvcSpsRangeExtension::SCHEMA.root, |b| {
                    VvcSpsRangeExtension::decode(b, sps_transform_skip_enabled_flag)
                })
            })
            .transpose()?;
        let extension_data_bits = if sps_extension_7bits.unwrap_or(0) != 0 {
            super::extension_bits(b, f.sps_extension_data_flag)?
        } else {
            0
        };
        trailing_bits(b)?;
        Ok(Self {
            prefix,
            subpictures,
            sps_poc_msb_cycle_len_minus1,
            sps_extra_ph_bit_present_flag,
            sps_extra_sh_bit_present_flag,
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
            sps_ladf_lowest_interval_qp_offset,
            ladf_intervals,
            sps_explicit_scaling_list_enabled_flag,
            sps_scaling_matrix_for_lfnst_disabled_flag,
            sps_scaling_matrix_for_alternative_colour_space_disabled_flag,
            sps_scaling_matrix_designated_colour_space_flag,
            sps_dep_quant_enabled_flag,
            sps_sign_data_hiding_enabled_flag,
            sps_virtual_boundaries_enabled_flag,
            sps_virtual_boundary_pos_x_minus1,
            sps_virtual_boundary_pos_y_minus1,
            timing_hrd,
            sps_field_seq_flag,
            sps_vui_payload_size_minus1,
            vui,
            sps_extension_flag,
            sps_extension_7bits,
            range_extension,
            extension_data_bits,
        })
    }
}

impl WireInspect for VvcSequenceHeader {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), Self::decode)
    }
}
