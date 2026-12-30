//! Contextual PH and slice syntax. Coordinates are local to the NAL EBSP.
use super::{
    VvcConfig, VvcReferenceSelection, VvcSequenceHeader, VvcSliceControls,
    config::{Filter, allocation},
    ue_max, virtual_axis,
};
use crate::{
    VvcApsType, VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcNaluType,
    VvcPictureHeaderPrefix, VvcSlicePrefix, syntax::trailing_bits,
};
use wire_codec::{
    BitCursor, BitRead, ByteCursor, FieldSpec, InspectLabel, RbspBitCursor, RbspBitReader,
    ScopeSpec, StructSchema, WireCodecError, WireInspectWith, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
};

// §§9.3.1, 9.3.2.5: each entropy subset initializes its own arithmetic decoder.
const CABAC_INIT_BITS: usize = 9;
// §7.4.3.15 and Annex A: each terminal 16-bit zero word is escaped on the wire.
const CABAC_ZERO_WORD_EBSP: [u8; 3] = [0, 0, 3];

// §§7.3.2.8 and 7.3.7 have identical ALF syntax with distinct PH / SH names.
struct AlfFields {
    enabled: FieldSpec,
    count: FieldSpec,
    luma: (ScopeSpec, FieldSpec),
    chroma: [FieldSpec; 3],
    cc_cb: [FieldSpec; 2],
    cc_cr: [FieldSpec; 2],
}

struct Alf {
    enabled_flag: Option<bool>,
    aps_id_luma: Vec<u8>,
    cb_enabled_flag: Option<bool>,
    cr_enabled_flag: Option<bool>,
    aps_id_chroma: Option<u8>,
    cc_cb_aps_id: Option<u8>,
    cc_cr_aps_id: Option<u8>,
}

fn read_alf(
    b: &mut impl BitCursor,
    s: &VvcSequenceHeader,
    at_header: bool,
    f: AlfFields,
) -> VvcCodecResult<Alf> {
    let enabled_flag = (at_header && s.sps_alf_enabled_flag)
        .then(|| b.bit(f.enabled))
        .transpose()?;
    let enabled = enabled_flag == Some(true);
    let mut aps_id_luma = Vec::new();
    if enabled {
        let count = b.u8_bits(f.count, 3)?;
        for i in 0..count {
            aps_id_luma.push(b.scope_indexed(f.luma.0, u32::from(i), |b| b.u8_bits(f.luma.1, 3))?);
        }
    }
    let chroma = enabled && s.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome;
    let cb_enabled_flag = chroma.then(|| b.bit(f.chroma[0])).transpose()?;
    let cr_enabled_flag = chroma.then(|| b.bit(f.chroma[1])).transpose()?;
    let aps_id_chroma = (cb_enabled_flag == Some(true) || cr_enabled_flag == Some(true))
        .then(|| b.u8_bits(f.chroma[2], 3))
        .transpose()?;
    let mut cc = |[flag, id]: [FieldSpec; 2]| -> VvcCodecResult<_> {
        Ok(
            (enabled && s.sps_ccalf_enabled_flag == Some(true) && b.bit(flag)?)
                .then(|| b.u8_bits(id, 3))
                .transpose()?,
        )
    };
    Ok(Alf {
        enabled_flag,
        aps_id_luma,
        cb_enabled_flag,
        cr_enabled_flag,
        aps_id_chroma,
        cc_cb_aps_id: cc(f.cc_cb)?,
        cc_cr_aps_id: cc(f.cc_cr)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "picture_header_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.8", semantics = "7.4.3.8")]
#[wire_scope(rbsp, doc = "Picture header RBSP syntax.")]
#[wire_scope(extra, doc = "An extra bit required by the SPS.")]
#[wire_transient(
    ph_poc_msb_cycle_present_flag,
    domain = Flag,
    doc = "Explicit POC MSB cycle is present."
)]
#[wire_transient(ph_lmcs_enabled_flag, domain = Flag, doc = "Picture uses a luma mapping APS.")]
#[wire_transient(
    ph_explicit_scaling_list_enabled_flag,
    domain = Flag,
    doc = "Picture uses a scaling list APS."
)]
#[wire_transient(
    ph_virtual_boundaries_present_flag,
    domain = Flag,
    doc = "The PH specifies virtual boundaries."
)]
#[wire_transient(ph_num_ver_virtual_boundaries, domain = Numeric, doc = "Count of vertical boundaries.")]
#[wire_transient(ph_num_hor_virtual_boundaries, domain = Numeric, doc = "Count of horizontal boundaries.")]
#[wire_scope(vertical_boundary, doc = "Vertical virtual boundary.")]
#[wire_scope(horizontal_boundary, doc = "Horizontal virtual boundary.")]
#[wire_scope(alf_luma, doc = "Luma adaptive loop filter APS reference.")]
#[wire_transient(ph_num_alf_aps_ids_luma, domain = Numeric, doc = "Number of luma APS references.")]
#[wire_transient(ph_alf_cc_cb_enabled_flag, domain = Flag, doc = "Cb cross-component ALF APS follows.")]
#[wire_transient(ph_alf_cc_cr_enabled_flag, domain = Flag, doc = "Cr cross-component ALF APS follows.")]
#[wire_transient(
    ph_extension_length,
    quantity = PayloadBytes,
    doc = "Number of reserved header extension bytes."
)]
#[wire_scope(extension, doc = "One reserved header extension byte.")]
pub struct VvcPictureHeader {
    #[wire(skip)]
    pub prefix: VvcPictureHeaderPrefix,
    /// Low bits of picture order count, modulo MaxPicOrderCntLsb.
    #[wire(domain = Numeric)]
    pub ph_pic_order_cnt_lsb: u16,
    /// GDR recovery point distance in output order.
    #[wire(domain = Numeric)]
    pub ph_recovery_poc_cnt: Option<u32>,
    /// Additional picture-header bits selected by the SPS.
    #[wire(domain = Reserved)]
    pub ph_extra_bit: Vec<bool>,
    /// Explicit cycle of the most significant picture order count bits.
    #[wire(domain = Numeric)]
    pub ph_poc_msb_cycle_val: Option<u32>,
    /// Apply adaptive loop filtering.
    #[wire(domain = Flag)]
    pub ph_alf_enabled_flag: Option<bool>,
    /// Ordered luma ALF APS identifiers.
    #[wire(domain = Identifier)]
    pub ph_alf_aps_id_luma: Vec<u8>,
    /// Apply filtering to Cb.
    #[wire(domain = Flag)]
    pub ph_alf_cb_enabled_flag: Option<bool>,
    /// Apply filtering to Cr.
    #[wire(domain = Flag)]
    pub ph_alf_cr_enabled_flag: Option<bool>,
    /// Common chroma ALF APS identifier.
    #[wire(domain = Identifier)]
    pub ph_alf_aps_id_chroma: Option<u8>,
    /// Cross-component Cb filter APS.
    #[wire(domain = Identifier)]
    pub ph_alf_cc_cb_aps_id: Option<u8>,
    /// Cross-component Cr filter APS.
    #[wire(domain = Identifier)]
    pub ph_alf_cc_cr_aps_id: Option<u8>,
    /// Luma mapping and chroma scaling APS identifier.
    #[wire(domain = Identifier)]
    pub ph_lmcs_aps_id: Option<u8>,
    /// Scale chroma residuals using the LMCS APS.
    #[wire(domain = Flag)]
    pub ph_chroma_residual_scale_flag: Option<bool>,
    /// Explicit scaling list APS identifier.
    #[wire(domain = Identifier)]
    pub ph_scaling_list_aps_id: Option<u8>,
    /// Vertical boundary coordinates in units of eight luma samples minus one.
    #[wire(domain = Numeric)]
    pub ph_virtual_boundary_pos_x_minus1: Vec<u32>,
    /// Horizontal boundary coordinates in units of eight luma samples minus one.
    #[wire(domain = Numeric)]
    pub ph_virtual_boundary_pos_y_minus1: Vec<u32>,
    /// This picture is intended for output.
    #[wire(domain = Flag)]
    pub ph_pic_output_flag: Option<bool>,
    #[wire(skip)]
    pub lists: Vec<VvcReferenceSelection>,
    /// Override SPS coding tree partition constraints.
    #[wire(domain = Flag)]
    pub ph_partition_constraints_override_flag: Option<bool>,
    /// Minimum QT log2 size minus minimum CB log2 size for intra luma.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_min_qt_min_cb_intra_slice_luma: Option<u32>,
    /// Maximum multi-type tree depth for intra luma.
    #[wire(domain = Numeric)]
    pub ph_max_mtt_hierarchy_depth_intra_slice_luma: Option<u32>,
    /// Maximum binary-tree log2 size minus minimum QT log2 size for intra luma.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_max_bt_min_qt_intra_slice_luma: Option<u32>,
    /// Maximum ternary-tree log2 size minus minimum QT log2 size for intra luma.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_max_tt_min_qt_intra_slice_luma: Option<u32>,
    /// Minimum QT log2 size minus minimum CB log2 size for intra chroma.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_min_qt_min_cb_intra_slice_chroma: Option<u32>,
    /// Maximum multi-type tree depth for intra chroma.
    #[wire(domain = Numeric)]
    pub ph_max_mtt_hierarchy_depth_intra_slice_chroma: Option<u32>,
    /// Maximum binary-tree log2 size minus minimum QT log2 size for intra chroma.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_max_bt_min_qt_intra_slice_chroma: Option<u32>,
    /// Maximum ternary-tree log2 size minus minimum QT log2 size for intra chroma.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_max_tt_min_qt_intra_slice_chroma: Option<u32>,
    /// Minimum QT log2 size minus minimum CB log2 size for inter slices.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_min_qt_min_cb_inter_slice: Option<u32>,
    /// Maximum multi-type tree depth for inter slices.
    #[wire(domain = Numeric)]
    pub ph_max_mtt_hierarchy_depth_inter_slice: Option<u32>,
    /// Maximum binary-tree log2 size minus minimum QT log2 size for inter slices.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_max_bt_min_qt_inter_slice: Option<u32>,
    /// Maximum ternary-tree log2 size minus minimum QT log2 size for inter slices.
    #[wire(domain = Numeric)]
    pub ph_log2_diff_max_tt_min_qt_inter_slice: Option<u32>,
    /// Intra QP delta subdivision depth.
    #[wire(domain = Numeric)]
    pub ph_cu_qp_delta_subdiv_intra_slice: Option<u32>,
    /// Intra chroma QP offset subdivision depth.
    #[wire(domain = Numeric)]
    pub ph_cu_chroma_qp_offset_subdiv_intra_slice: Option<u32>,
    /// Inter QP delta subdivision depth.
    #[wire(domain = Numeric)]
    pub ph_cu_qp_delta_subdiv_inter_slice: Option<u32>,
    /// Inter chroma QP offset subdivision depth.
    #[wire(domain = Numeric)]
    pub ph_cu_chroma_qp_offset_subdiv_inter_slice: Option<u32>,
    /// Enable temporal motion vector prediction.
    #[wire(domain = Flag)]
    pub ph_temporal_mvp_enabled_flag: Option<bool>,
    /// Select the collocated picture from list zero instead of list one.
    #[wire(domain = Flag)]
    pub ph_collocated_from_l0_flag: Option<bool>,
    /// Explicit collocated reference index in the selected list.
    #[wire(domain = Numeric)]
    pub ph_collocated_ref_idx: Option<u8>,
    /// Merge with motion vector differences uses full-pixel precision.
    #[wire(domain = Flag)]
    pub ph_mmvd_fullpel_only_flag: Option<bool>,
    /// L1 uses zero motion vector differences.
    #[wire(domain = Flag)]
    pub ph_mvd_l1_zero_flag: Option<bool>,
    /// Disable bidirectional optical flow.
    #[wire(domain = Flag)]
    pub ph_bdof_disabled_flag: Option<bool>,
    /// Disable decoder motion vector refinement.
    #[wire(domain = Flag)]
    pub ph_dmvr_disabled_flag: Option<bool>,
    /// Disable affine prediction refinement.
    #[wire(domain = Flag)]
    pub ph_prof_disabled_flag: Option<bool>,
    #[wire(skip)]
    pub weights: Option<Box<super::VvcPredictionWeights>>,
    /// QP delta shared by all slices of this picture.
    #[wire(domain = Numeric)]
    pub ph_qp_delta: Option<i32>,
    /// Joint Cb and Cr residuals have opposite signs when set and matching signs when clear.
    #[wire(domain = Flag)]
    pub ph_joint_cbcr_sign_flag: Option<bool>,
    /// Use luma sample adaptive offset filtering.
    #[wire(domain = Flag)]
    pub ph_sao_luma_enabled_flag: Option<bool>,
    /// Use chroma sample adaptive offset filtering.
    #[wire(domain = Flag)]
    pub ph_sao_chroma_enabled_flag: Option<bool>,
    /// Picture-level deblocking override.
    #[wire(domain = Flag)]
    pub ph_deblocking_params_present_flag: Option<bool>,
    /// Logical suffix at a DBF override with inferred fields (§7.4.3.8).
    #[wire(skip)]
    pub(crate) dbf_suffix_bits: Option<std::num::NonZeroU32>,
    /// Disable deblocking for this picture.
    #[wire(domain = Flag)]
    pub ph_deblocking_filter_disabled_flag: Option<bool>,
    /// Luma beta offset divided by two.
    #[wire(domain = Numeric)]
    pub ph_luma_beta_offset_div2: Option<i32>,
    /// Luma tc offset divided by two.
    #[wire(domain = Numeric)]
    pub ph_luma_tc_offset_div2: Option<i32>,
    /// Cb beta offset divided by two.
    #[wire(domain = Numeric)]
    pub ph_cb_beta_offset_div2: Option<i32>,
    /// Cb tc offset divided by two.
    #[wire(domain = Numeric)]
    pub ph_cb_tc_offset_div2: Option<i32>,
    /// Cr beta offset divided by two.
    #[wire(domain = Numeric)]
    pub ph_cr_beta_offset_div2: Option<i32>,
    /// Cr tc offset divided by two.
    #[wire(domain = Numeric)]
    pub ph_cr_tc_offset_div2: Option<i32>,
    /// Reserved extension bytes when the PPS enables this syntax.
    #[wire(domain = Reserved)]
    pub ph_extension_data_byte: Option<Vec<u8>>,
}

/// The PH prefix needed for §§7.4.2.4.3 and 8.3.1, before any prediction
/// tools or references to adaptation parameters.
pub(super) struct PictureOrder {
    pub(super) ph_pic_order_cnt_lsb: u16,
    pub(super) ph_recovery_poc_cnt: Option<u32>,
    ph_extra_bit: Vec<bool>,
    pub(super) ph_poc_msb_cycle_val: Option<u32>,
}

#[derive(Clone, Copy)]
pub(super) struct OrderSyntax {
    poc_bits: u32,
    extra_bits: usize,
    cycle_bits: Option<u32>,
}

impl OrderSyntax {
    pub(super) fn new(s: &VvcSequenceHeader) -> Self {
        Self {
            poc_bits: u32::from(
                s.prefix
                    .sample_format
                    .expect("bound SPS")
                    .sps_log2_max_pic_order_cnt_lsb_minus4,
            ) + 4,
            extra_bits: s
                .sps_extra_ph_bit_present_flag
                .iter()
                .filter(|&&v| v)
                .count(),
            cycle_bits: s.sps_poc_msb_cycle_len_minus1.map(|n| u32::from(n) + 1),
        }
    }

    pub(super) fn modulus(self) -> i32 {
        1 << self.poc_bits
    }

    pub(super) fn read(self, b: &mut impl BitCursor, gdr: bool) -> VvcCodecResult<PictureOrder> {
        let f = &VvcPictureHeader::F;
        let ph_pic_order_cnt_lsb = b.u16_bits(f.ph_pic_order_cnt_lsb, self.poc_bits)?;
        let ph_recovery_poc_cnt = gdr
            .then(|| ue_max(b, f.ph_recovery_poc_cnt, (1 << self.poc_bits) - 1))
            .transpose()?;
        let ph_extra_bit = super::extra_bits(b, f.extra, f.ph_extra_bit, self.extra_bits)?;
        let ph_poc_msb_cycle_val = if let Some(width) = self.cycle_bits
            && b.bit(f.ph_poc_msb_cycle_present_flag)?
        {
            Some(b.u32_bits(f.ph_poc_msb_cycle_val, width)?)
        } else {
            None
        };
        Ok(PictureOrder {
            ph_pic_order_cnt_lsb,
            ph_recovery_poc_cnt,
            ph_extra_bit,
            ph_poc_msb_cycle_val,
        })
    }
}

impl VvcPictureHeader {
    /// §7.4.4.2 distinguishes the fixed luma filters from actual APS
    /// references. The chroma ID is present iff Cb or Cr is enabled.
    pub(super) fn references_alf_aps(&self, sh_luma: &[u8], sh_chroma: Option<u8>) -> bool {
        !self.ph_alf_aps_id_luma.is_empty()
            || self.ph_alf_aps_id_chroma.is_some()
            || !sh_luma.is_empty()
            || sh_chroma.is_some()
    }

    /// §7.4.3.8. When per-picture control is enabled, the inferred value
    /// disables BDOF even if the tool is available at sequence level.
    pub(crate) fn bdof_disabled(&self, sps: &VvcSequenceHeader) -> bool {
        self.ph_bdof_disabled_flag.unwrap_or(
            !sps.sps_bdof_enabled_flag || sps.sps_bdof_control_present_in_ph_flag == Some(true),
        )
    }

    /// §7.4.3.8. With picture-level control, an absent flag disables
    /// refinement even when the SPS allows it (e.g. an empty L1 in the PH).
    pub(crate) fn dmvr_disabled(&self, sps: &VvcSequenceHeader) -> bool {
        self.ph_dmvr_disabled_flag.unwrap_or(
            !sps.sps_dmvr_enabled_flag || sps.sps_dmvr_control_present_in_ph_flag == Some(true),
        )
    }

    pub(super) fn collocated_list(&self, slice_type: VvcSliceType, from_l0: Option<bool>) -> usize {
        usize::from(
            slice_type == VvcSliceType::B
                && from_l0.or(self.ph_collocated_from_l0_flag) == Some(false),
        )
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        allocation(&self.ph_alf_aps_id_luma)
            + allocation(&self.ph_extra_bit)
            + self.ph_extension_data_byte.as_ref().map_or(0, allocation)
            + allocation(&self.ph_virtual_boundary_pos_x_minus1)
            + allocation(&self.ph_virtual_boundary_pos_y_minus1)
            + VvcReferenceSelection::retained_heap_bytes(&self.lists)
            + self
                .weights
                .as_deref()
                .map_or(0, super::VvcPredictionWeights::retained_heap_bytes)
    }

    fn decode_tail(
        b: &mut impl RbspBitCursor,
        config: &VvcConfig,
        prefix: VvcPictureHeaderPrefix,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let s = config.sequence();
        let p = config.picture();
        if prefix.ph_pic_parameter_set_id != p.prefix.pps_pic_parameter_set_id {
            return Err(VvcCodecError::picture("PH references a different PPS"));
        }
        let gdr = prefix.ph_gdr_pic_flag == Some(true);
        if p.prefix.pps_mixed_nalu_types_in_pic_flag && prefix.ph_gdr_or_irap_pic_flag {
            let field = VvcPictureHeaderPrefix::F.ph_gdr_or_irap_pic_flag;
            return Err(b.field_error(field, VvcCodecError::invalid(field, true)));
        }
        if gdr && !s.prefix.sps_gdr_enabled_flag {
            return Err(VvcCodecError::picture("GDR disabled by SPS"));
        }
        let inter = prefix.ph_inter_slice_allowed_flag;
        let intra = prefix.ph_intra_slice_allowed_flag.unwrap_or(true);
        if config.is_independent_layer() && prefix.ph_gdr_or_irap_pic_flag && !gdr && inter {
            return Err(VvcCodecError::picture(
                "inter slices signalled in independent-layer IRAP",
            ));
        }
        let PictureOrder {
            ph_pic_order_cnt_lsb,
            ph_recovery_poc_cnt,
            ph_extra_bit,
            ph_poc_msb_cycle_val,
        } = OrderSyntax::new(s).read(b, gdr)?;
        let Alf {
            enabled_flag: ph_alf_enabled_flag,
            aps_id_luma: ph_alf_aps_id_luma,
            cb_enabled_flag: ph_alf_cb_enabled_flag,
            cr_enabled_flag: ph_alf_cr_enabled_flag,
            aps_id_chroma: ph_alf_aps_id_chroma,
            cc_cb_aps_id: ph_alf_cc_cb_aps_id,
            cc_cr_aps_id: ph_alf_cc_cr_aps_id,
        } = read_alf(
            b,
            s,
            p.pps_alf_info_in_ph_flag == Some(true),
            AlfFields {
                enabled: f.ph_alf_enabled_flag,
                count: f.ph_num_alf_aps_ids_luma,
                luma: (f.alf_luma, f.ph_alf_aps_id_luma),
                chroma: [
                    f.ph_alf_cb_enabled_flag,
                    f.ph_alf_cr_enabled_flag,
                    f.ph_alf_aps_id_chroma,
                ],
                cc_cb: [f.ph_alf_cc_cb_enabled_flag, f.ph_alf_cc_cb_aps_id],
                cc_cr: [f.ph_alf_cc_cr_enabled_flag, f.ph_alf_cc_cr_aps_id],
            },
        )?;
        let lmcs = s.sps_lmcs_enabled_flag && b.bit(f.ph_lmcs_enabled_flag)?;
        let ph_lmcs_aps_id = lmcs.then(|| b.u8_bits(f.ph_lmcs_aps_id, 2)).transpose()?;
        let ph_chroma_residual_scale_flag = (lmcs
            && s.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome)
            .then(|| b.bit(f.ph_chroma_residual_scale_flag))
            .transpose()?;
        let scaling = s.sps_explicit_scaling_list_enabled_flag
            && b.bit(f.ph_explicit_scaling_list_enabled_flag)?;
        let ph_scaling_list_aps_id = scaling
            .then(|| b.u8_bits(f.ph_scaling_list_aps_id, 3))
            .transpose()?;
        let boundaries = s.sps_virtual_boundaries_enabled_flag
            && !s.virtual_boundaries_present()
            && b.bit(f.ph_virtual_boundaries_present_flag)?;
        let (ph_virtual_boundary_pos_x_minus1, ph_virtual_boundary_pos_y_minus1) = if boundaries {
            let ctu_log2 = s.prefix.sps_log2_ctu_size_minus5 + 5;
            let x = virtual_axis(
                b,
                f.ph_num_ver_virtual_boundaries,
                f.vertical_boundary,
                f.ph_virtual_boundary_pos_x_minus1,
                p.prefix.pps_pic_width_in_luma_samples,
                ctu_log2,
                false,
            )?;
            let y = virtual_axis(
                b,
                f.ph_num_hor_virtual_boundaries,
                f.horizontal_boundary,
                f.ph_virtual_boundary_pos_y_minus1,
                p.prefix.pps_pic_height_in_luma_samples,
                ctu_log2,
                x.is_empty(),
            )?;
            (x, y)
        } else {
            (Vec::new(), Vec::new())
        };
        let ph_pic_output_flag = (p.pps_output_flag_present_flag && !prefix.ph_non_ref_pic_flag)
            .then(|| b.bit(f.ph_pic_output_flag))
            .transpose()?;
        let in_ph = p.pps_rpl_info_in_ph_flag == Some(true);
        let lists = if in_ph {
            VvcReferenceSelection::pair(b, config)?
        } else {
            Vec::new()
        };
        let entries = VvcReferenceSelection::counts(&lists, s)?;
        if in_ph && inter && entries[0] == 0 {
            return Err(VvcCodecError::picture(
                "inter picture has an empty first reference list",
            ));
        }
        let ph_partition_constraints_override_flag = s
            .sps_partition_constraints_override_enabled_flag
            .then(|| b.bit(f.ph_partition_constraints_override_flag))
            .transpose()?;
        let ctu_log2 = u32::from(s.prefix.sps_log2_ctu_size_minus5) + 5;
        let min_cb_log2 = u32::from(s.sps_log2_min_luma_coding_block_size_minus2) + 2;
        let dual = s.sps_qtbtt_dual_tree_intra_flag == Some(true);
        let partition = |b: &mut _,
                         allowed: bool,
                         dual_tree: bool,
                         [qt, mtt, bt, tt]: [FieldSpec; 4]|
         -> VvcCodecResult<_> {
            if !allowed || ph_partition_constraints_override_flag != Some(true) {
                return Ok([None; 4]);
            }
            let qt = ue_max(b, qt, ctu_log2.min(6) - min_cb_log2)?;
            let depth = ue_max(b, mtt, 2 * (ctu_log2 - min_cb_log2))?;
            let min_qt = min_cb_log2 + qt;
            let max_bt = if dual_tree { ctu_log2.min(6) } else { ctu_log2 };
            let bt = (depth != 0)
                .then(|| ue_max(b, bt, max_bt - min_qt))
                .transpose()?;
            let tt = (depth != 0)
                .then(|| ue_max(b, tt, ctu_log2.min(6) - min_qt))
                .transpose()?;
            Ok([Some(qt), Some(depth), bt, tt])
        };
        let [
            ph_log2_diff_min_qt_min_cb_intra_slice_luma,
            ph_max_mtt_hierarchy_depth_intra_slice_luma,
            ph_log2_diff_max_bt_min_qt_intra_slice_luma,
            ph_log2_diff_max_tt_min_qt_intra_slice_luma,
        ] = partition(
            b,
            intra,
            dual,
            [
                f.ph_log2_diff_min_qt_min_cb_intra_slice_luma,
                f.ph_max_mtt_hierarchy_depth_intra_slice_luma,
                f.ph_log2_diff_max_bt_min_qt_intra_slice_luma,
                f.ph_log2_diff_max_tt_min_qt_intra_slice_luma,
            ],
        )?;
        let [
            ph_log2_diff_min_qt_min_cb_intra_slice_chroma,
            ph_max_mtt_hierarchy_depth_intra_slice_chroma,
            ph_log2_diff_max_bt_min_qt_intra_slice_chroma,
            ph_log2_diff_max_tt_min_qt_intra_slice_chroma,
        ] = partition(
            b,
            intra && dual,
            dual,
            [
                f.ph_log2_diff_min_qt_min_cb_intra_slice_chroma,
                f.ph_max_mtt_hierarchy_depth_intra_slice_chroma,
                f.ph_log2_diff_max_bt_min_qt_intra_slice_chroma,
                f.ph_log2_diff_max_tt_min_qt_intra_slice_chroma,
            ],
        )?;
        let max_intra = 2
            * (ctu_log2
                - min_cb_log2
                - ph_log2_diff_min_qt_min_cb_intra_slice_luma
                    .unwrap_or(s.sps_log2_diff_min_qt_min_cb_intra_slice_luma)
                + ph_max_mtt_hierarchy_depth_intra_slice_luma
                    .unwrap_or(s.sps_max_mtt_hierarchy_depth_intra_slice_luma));
        let ph_cu_qp_delta_subdiv_intra_slice = (intra && p.pps_cu_qp_delta_enabled_flag)
            .then(|| ue_max(b, f.ph_cu_qp_delta_subdiv_intra_slice, max_intra))
            .transpose()?;
        let ph_cu_chroma_qp_offset_subdiv_intra_slice = (intra
            && p.pps_cu_chroma_qp_offset_list_enabled_flag == Some(true))
        .then(|| ue_max(b, f.ph_cu_chroma_qp_offset_subdiv_intra_slice, max_intra))
        .transpose()?;
        let [
            ph_log2_diff_min_qt_min_cb_inter_slice,
            ph_max_mtt_hierarchy_depth_inter_slice,
            ph_log2_diff_max_bt_min_qt_inter_slice,
            ph_log2_diff_max_tt_min_qt_inter_slice,
        ] = partition(
            b,
            inter,
            false,
            [
                f.ph_log2_diff_min_qt_min_cb_inter_slice,
                f.ph_max_mtt_hierarchy_depth_inter_slice,
                f.ph_log2_diff_max_bt_min_qt_inter_slice,
                f.ph_log2_diff_max_tt_min_qt_inter_slice,
            ],
        )?;
        let max_inter = 2
            * (ctu_log2
                - min_cb_log2
                - ph_log2_diff_min_qt_min_cb_inter_slice
                    .unwrap_or(s.sps_log2_diff_min_qt_min_cb_inter_slice)
                + ph_max_mtt_hierarchy_depth_inter_slice
                    .unwrap_or(s.sps_max_mtt_hierarchy_depth_inter_slice));
        let ph_cu_qp_delta_subdiv_inter_slice = (inter && p.pps_cu_qp_delta_enabled_flag)
            .then(|| ue_max(b, f.ph_cu_qp_delta_subdiv_inter_slice, max_inter))
            .transpose()?;
        let ph_cu_chroma_qp_offset_subdiv_inter_slice = (inter
            && p.pps_cu_chroma_qp_offset_list_enabled_flag == Some(true))
        .then(|| ue_max(b, f.ph_cu_chroma_qp_offset_subdiv_inter_slice, max_inter))
        .transpose()?;
        let ph_temporal_mvp_enabled_flag = (inter && s.sps_temporal_mvp_enabled_flag)
            .then(|| b.bit(f.ph_temporal_mvp_enabled_flag))
            .transpose()?;
        let mvp = ph_temporal_mvp_enabled_flag == Some(true) && in_ph;
        let ph_collocated_from_l0_flag = (mvp && entries[1] > 0)
            .then(|| b.bit(f.ph_collocated_from_l0_flag))
            .transpose()?;
        let n = entries[usize::from(ph_collocated_from_l0_flag == Some(false))];
        let ph_collocated_ref_idx = (mvp && n > 1)
            .then(|| crate::params::bounded_ue(b, f.ph_collocated_ref_idx, n - 1))
            .transpose()?;
        let ph_mmvd_fullpel_only_flag = (inter
            && s.sps_mmvd_fullpel_only_enabled_flag == Some(true))
        .then(|| b.bit(f.ph_mmvd_fullpel_only_flag))
        .transpose()?;
        let presence = inter && (!in_ph || entries[1] > 0);
        let ph_mvd_l1_zero_flag = presence.then(|| b.bit(f.ph_mvd_l1_zero_flag)).transpose()?;
        let ph_bdof_disabled_flag = (presence
            && s.sps_bdof_control_present_in_ph_flag == Some(true))
        .then(|| b.bit(f.ph_bdof_disabled_flag))
        .transpose()?;
        let ph_dmvr_disabled_flag = (presence
            && s.sps_dmvr_control_present_in_ph_flag == Some(true))
        .then(|| b.bit(f.ph_dmvr_disabled_flag))
        .transpose()?;
        let ph_prof_disabled_flag = (inter && s.sps_prof_control_present_in_ph_flag == Some(true))
            .then(|| b.bit(f.ph_prof_disabled_flag))
            .transpose()?;
        let weights = (inter && p.pps_wp_info_in_ph_flag == Some(true))
            .then(|| {
                b.scope(super::VvcPredictionWeights::SCHEMA.root, |b| {
                    super::VvcPredictionWeights::decode(b, config, entries)
                })
            })
            .transpose()?;
        let ph_qp_delta = (p.pps_qp_delta_info_in_ph_flag == Some(true))
            .then(|| {
                let base = 26 + p.pps_init_qp_minus26;
                let depth = s
                    .prefix
                    .sample_format
                    .expect("bound SPS")
                    .sps_bitdepth_minus8;
                super::se_range(b, f.ph_qp_delta, -6 * i32::from(depth) - base, 63 - base)
            })
            .transpose()?;
        let ph_joint_cbcr_sign_flag = (s.sps_joint_cbcr_enabled_flag == Some(true))
            .then(|| b.bit(f.ph_joint_cbcr_sign_flag))
            .transpose()?;
        let sao = s.sps_sao_enabled_flag && p.pps_sao_info_in_ph_flag == Some(true);
        let ph_sao_luma_enabled_flag =
            sao.then(|| b.bit(f.ph_sao_luma_enabled_flag)).transpose()?;
        let ph_sao_chroma_enabled_flag = (sao
            && s.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome)
            .then(|| b.bit(f.ph_sao_chroma_enabled_flag))
            .transpose()?;
        let ph_deblocking_params_present_flag = (p.pps_dbf_info_in_ph_flag == Some(true))
            .then(|| b.bit(f.ph_deblocking_params_present_flag))
            .transpose()?;
        let dbf_suffix_bits =
            if p.dbf_suffix_bits.is_some() && ph_deblocking_params_present_flag == Some(true) {
                std::num::NonZeroU32::new(b.remaining_rbsp_bits()?)
            } else {
                None
            };
        let (
            ph_deblocking_filter_disabled_flag,
            [
                ph_luma_beta_offset_div2,
                ph_luma_tc_offset_div2,
                ph_cb_beta_offset_div2,
                ph_cb_tc_offset_div2,
                ph_cr_beta_offset_div2,
                ph_cr_tc_offset_div2,
            ],
        ) = super::deblocking(
            b,
            p,
            ph_deblocking_params_present_flag,
            f.ph_deblocking_filter_disabled_flag,
            [
                f.ph_luma_beta_offset_div2,
                f.ph_luma_tc_offset_div2,
                f.ph_cb_beta_offset_div2,
                f.ph_cb_tc_offset_div2,
                f.ph_cr_beta_offset_div2,
                f.ph_cr_tc_offset_div2,
            ],
        )?;
        let ph_extension_data_byte = p
            .pps_picture_header_extension_present_flag
            .then(|| {
                super::header_extension(
                    b,
                    f.ph_extension_length,
                    f.extension,
                    f.ph_extension_data_byte,
                )
            })
            .transpose()?;
        Ok(Self {
            prefix,
            ph_pic_order_cnt_lsb,
            ph_recovery_poc_cnt,
            ph_extra_bit,
            ph_poc_msb_cycle_val,
            ph_alf_enabled_flag,
            ph_alf_aps_id_luma,
            ph_alf_cb_enabled_flag,
            ph_alf_cr_enabled_flag,
            ph_alf_aps_id_chroma,
            ph_alf_cc_cb_aps_id,
            ph_alf_cc_cr_aps_id,
            ph_lmcs_aps_id,
            ph_chroma_residual_scale_flag,
            ph_scaling_list_aps_id,
            ph_virtual_boundary_pos_x_minus1,
            ph_virtual_boundary_pos_y_minus1,
            ph_pic_output_flag,
            lists,
            ph_partition_constraints_override_flag,
            ph_log2_diff_min_qt_min_cb_intra_slice_luma,
            ph_max_mtt_hierarchy_depth_intra_slice_luma,
            ph_log2_diff_max_bt_min_qt_intra_slice_luma,
            ph_log2_diff_max_tt_min_qt_intra_slice_luma,
            ph_log2_diff_min_qt_min_cb_intra_slice_chroma,
            ph_max_mtt_hierarchy_depth_intra_slice_chroma,
            ph_log2_diff_max_bt_min_qt_intra_slice_chroma,
            ph_log2_diff_max_tt_min_qt_intra_slice_chroma,
            ph_log2_diff_min_qt_min_cb_inter_slice,
            ph_max_mtt_hierarchy_depth_inter_slice,
            ph_log2_diff_max_bt_min_qt_inter_slice,
            ph_log2_diff_max_tt_min_qt_inter_slice,
            ph_cu_qp_delta_subdiv_intra_slice,
            ph_cu_chroma_qp_offset_subdiv_intra_slice,
            ph_cu_qp_delta_subdiv_inter_slice,
            ph_cu_chroma_qp_offset_subdiv_inter_slice,
            ph_temporal_mvp_enabled_flag,
            ph_collocated_from_l0_flag,
            ph_collocated_ref_idx,
            ph_mmvd_fullpel_only_flag,
            ph_mvd_l1_zero_flag,
            ph_bdof_disabled_flag,
            ph_dmvr_disabled_flag,
            ph_prof_disabled_flag,
            weights,
            ph_qp_delta,
            ph_joint_cbcr_sign_flag,
            ph_sao_luma_enabled_flag,
            ph_sao_chroma_enabled_flag,
            ph_deblocking_params_present_flag,
            ph_deblocking_filter_disabled_flag,
            dbf_suffix_bits,
            ph_luma_beta_offset_div2,
            ph_luma_tc_offset_div2,
            ph_cb_beta_offset_div2,
            ph_cb_tc_offset_div2,
            ph_cr_beta_offset_div2,
            ph_cr_tc_offset_div2,
            ph_extension_data_byte,
        })
    }
}

impl WireInspectWith<&VvcConfig> for VvcPictureHeader {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(c: &mut C, config: &VvcConfig) -> VvcCodecResult<Self> {
        c.rbsp_bits(Self::F.rbsp, c.remaining(), |b| {
            let prefix = b.scope(VvcPictureHeaderPrefix::SCHEMA.root, |b| {
                VvcPictureHeaderPrefix::decode(b, None)
            })?;
            let ph = Self::decode_tail(b, config, prefix)?;
            trailing_bits(b)?;
            Ok(ph)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "vvc.sh_slice_type", spec = media_standards::H266_V4, clause = "7.4.8")]
pub enum VvcSliceType {
    #[inspect(value = 0, label = "B")]
    B,
    #[inspect(value = 1, label = "P")]
    P,
    #[inspect(value = 2, label = "I")]
    I,
}

#[derive(Debug, Clone, Copy)]
pub struct VvcSliceContext<'a> {
    pub config: &'a VvcConfig,
    pub kind: VvcNaluType,
    pub temporal_id: u8,
    /// A separate PH, or None when the slice itself must contain the PH.
    pub picture_header: Option<&'a VvcPictureHeader>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "slice_layer_rbsp", spec = media_standards::H266_V4, syntax = "7.3.7", semantics = "7.4.8")]
#[wire_scope(ebsp, doc = "Escaped slice-layer payload.")]
#[wire_scope(rbsp, doc = "Slice header and coded data.")]
#[wire_scope(extra, doc = "An extra bit required by the SPS.")]
#[wire_scope(alf_luma, doc = "Luma adaptive loop filter APS reference.")]
#[wire_transient(sh_num_alf_aps_ids_luma, domain = Numeric, doc = "Number of luma APS references.")]
#[wire_transient(sh_alf_cc_cb_enabled_flag, domain = Flag, doc = "Cb cross-component ALF APS follows.")]
#[wire_transient(sh_alf_cc_cr_enabled_flag, domain = Flag, doc = "Cr cross-component ALF APS follows.")]
#[wire_opaque(slice_remainder, doc = "CABAC-coded slice data and trailing bits.")]
pub struct VvcSliceHeader {
    /// Signalled by the enclosing NAL. Mixed pictures can differ by subpicture.
    #[wire(skip)]
    pub nal_unit_type: VvcNaluType,
    #[wire(skip)]
    pub picture_header: Option<Box<VvcPictureHeader>>,
    /// Subpicture ID resolved using the active SPS and PPS mapping.
    #[wire(domain = Contextual)]
    pub sh_subpic_id: Option<u16>,
    #[wire(skip)]
    picture_address: u32,
    /// Rectangular slice index or the first raster-scan tile index.
    #[wire(domain = Contextual)]
    pub sh_slice_address: Option<u32>,
    /// Additional slice-header bits selected by the SPS.
    #[wire(domain = Reserved)]
    pub sh_extra_bit: Vec<bool>,
    /// Raster-scan tile run length minus one.
    #[wire(domain = Numeric)]
    pub sh_num_tiles_in_slice_minus1: Option<u32>,
    /// Explicit slice type, inferred as I when inter slices are disallowed.
    #[wire(values = VvcSliceType)]
    pub sh_slice_type: Option<VvcSliceType>,
    /// Suppress output of prior pictures at a refresh point.
    #[wire(domain = Flag)]
    pub sh_no_output_of_prior_pics_flag: Option<bool>,
    /// Slice uses adaptive loop filtering.
    #[wire(domain = Flag)]
    pub sh_alf_enabled_flag: Option<bool>,
    /// Luma filter APS identifiers.
    #[wire(domain = Identifier)]
    pub sh_alf_aps_id_luma: Vec<u8>,
    /// Apply filtering to Cb.
    #[wire(domain = Flag)]
    pub sh_alf_cb_enabled_flag: Option<bool>,
    /// Apply filtering to Cr.
    #[wire(domain = Flag)]
    pub sh_alf_cr_enabled_flag: Option<bool>,
    /// Common chroma ALF APS identifier.
    #[wire(domain = Identifier)]
    pub sh_alf_aps_id_chroma: Option<u8>,
    /// Cross-component Cb filter APS.
    #[wire(domain = Identifier)]
    pub sh_alf_cc_cb_aps_id: Option<u8>,
    /// Cross-component Cr filter APS.
    #[wire(domain = Identifier)]
    pub sh_alf_cc_cr_aps_id: Option<u8>,
    /// Use luma mapping conveyed in a separate PH.
    #[wire(domain = Flag)]
    pub sh_lmcs_used_flag: Option<bool>,
    /// Use the scaling list conveyed in a separate PH.
    #[wire(domain = Flag)]
    pub sh_explicit_scaling_list_used_flag: Option<bool>,
    #[wire(skip)]
    pub controls: VvcSliceControls,
    #[wire(skip)]
    pub unparsed_rbsp_bits: u32,
}

impl VvcSliceHeader {
    /// §3.118 includes a mixed picture that starts with a RADL slice.
    pub(crate) fn rasl_picture(slices: &[Self]) -> bool {
        use VvcNaluType::{RadlNut, RaslNut};
        slices
            .iter()
            .all(|s| matches!(s.nal_unit_type, RaslNut | RadlNut))
            && slices.iter().any(|s| s.nal_unit_type == RaslNut)
    }

    /// Picture-level slice index, or first tile index in raster-scan mode.
    pub fn picture_address(&self) -> u32 {
        self.picture_address
    }

    /// Ordered RPL selections at their actual signalling site.
    pub fn reference_lists<'a>(&'a self, ph: &'a VvcPictureHeader) -> &'a [VvcReferenceSelection] {
        if ph.lists.is_empty() {
            &self.controls.lists
        } else {
            &ph.lists
        }
    }

    /// Effective active prefix lengths for L0 and L1 (§7.4.8, Eq. 139).
    pub fn active_counts(&self) -> [u8; 2] {
        self.controls.active_counts
    }

    /// §7.4.8. Effective list and active index for temporal motion prediction.
    pub fn collocated_reference(&self, ph: &VvcPictureHeader) -> Option<(usize, usize)> {
        let ty = self.slice_type();
        if ty == VvcSliceType::I || ph.ph_temporal_mvp_enabled_flag != Some(true) {
            return None;
        }
        let list = ph.collocated_list(ty, self.controls.sh_collocated_from_l0_flag);
        let index = self
            .controls
            .sh_collocated_ref_idx
            .or(ph.ph_collocated_ref_idx)
            .unwrap_or(0);
        Some((list, usize::from(index)))
    }

    pub fn slice_type(&self) -> VvcSliceType {
        self.sh_slice_type.unwrap_or(VvcSliceType::I)
    }

    fn decode(b: &mut impl RbspBitCursor, ctx: VvcSliceContext<'_>) -> VvcCodecResult<(Self, u32)> {
        let f = &Self::F;
        let s = ctx.config.sequence();
        let p = ctx.config.picture();
        if !ctx.kind.is_vcl() || ctx.kind.is_reserved() {
            return Err(VvcCodecError::picture("not an assigned coded slice"));
        }
        let prefix = b.scope(VvcSlicePrefix::SCHEMA.root, |b| {
            VvcSlicePrefix::decode(b, ctx.kind)
        })?;
        if prefix.picture_header.is_some() && !p.allows_embedded_ph() {
            let field = VvcSlicePrefix::F.sh_picture_header_in_slice_header_flag;
            return Err(b.field_error(field, VvcCodecError::invalid(field, true)));
        }
        let picture_header = prefix
            .picture_header
            .map(|ph| {
                b.scope(VvcPictureHeader::SCHEMA.root, |b| {
                    VvcPictureHeader::decode_tail(b, ctx.config, ph).map(Box::new)
                })
            })
            .transpose()?;
        let ph = match (picture_header.as_deref(), ctx.picture_header) {
            (Some(ph), None) => ph,
            (None, Some(ph)) => ph,
            _ => {
                return Err(VvcCodecError::picture(
                    "missing, duplicate or disallowed embedded PH",
                ));
            }
        };
        if ph.prefix.ph_pic_parameter_set_id != p.prefix.pps_pic_parameter_set_id
            || (ctx.kind == VvcNaluType::GdrNut) != (ph.prefix.ph_gdr_pic_flag == Some(true))
            || (ph.prefix.ph_gdr_pic_flag == Some(false) && !ctx.kind.is_irap())
        {
            return Err(VvcCodecError::picture("PH and coded slice disagree"));
        }
        let immediate = super::layers::immediate_refresh(
            ctx.kind,
            p.prefix.pps_mixed_nalu_types_in_pic_flag,
            ph.ph_recovery_poc_cnt,
        );
        if s.sps_field_seq_flag {
            ctx.config.check_field_picture(ctx.temporal_id, immediate)?;
        }
        let constraints = ctx.config.constraints(ctx.temporal_id, immediate);
        constraints.check_slice(ctx.kind, picture_header.is_some(), true)?;
        if let Some(id) = ph.ph_lmcs_aps_id {
            ctx.config
                .require_aps(VvcApsType::Lmcs, id, ctx.temporal_id, None)?;
        }
        if let Some(id) = ph.ph_scaling_list_aps_id {
            ctx.config
                .require_aps(VvcApsType::Scaling, id, ctx.temporal_id, None)?;
        }
        let mut range = 0..p.address_count();
        let mut permits_inter =
            !constraints.intra_only && (!ctx.kind.is_irap() || !ctx.config.is_independent_layer());
        let sh_subpic_id = if let Some(layout) = &s.subpictures {
            let width = u32::from(layout.sps_subpic_id_len_minus1) + 1;
            Some(b.try_map_bits(f.sh_subpic_id, width, |id| {
                let (index, scope) = p
                    .slice_range(layout, id as u16)
                    .ok_or_else(|| VvcCodecError::invalid(f.sh_subpic_id, id))?;
                if p.prefix.pps_mixed_nalu_types_in_pic_flag
                    && layout.regions[index].sps_subpic_treated_as_pic_flag == Some(false)
                {
                    permits_inter = false;
                }
                range = scope;
                Ok::<_, VvcCodecError>(id as u16)
            })?)
        } else {
            None
        };
        let n = range.end - range.start;
        let sh_slice_address = (n > 1)
            .then(|| {
                b.try_map_bits(f.sh_slice_address, (n - 1).ilog2() + 1, |value| {
                    if value >= u64::from(n)
                        || (constraints.one_slice && p.raster_scan() && value != 0)
                    {
                        return Err(VvcCodecError::invalid(f.sh_slice_address, value));
                    }
                    Ok(value as u32)
                })
            })
            .transpose()?;
        let sh_extra_bit = super::extra_bits(
            b,
            f.extra,
            f.sh_extra_bit,
            s.sps_extra_sh_bit_present_flag
                .iter()
                .filter(|&&v| v)
                .count(),
        )?;
        let picture_address = range.start + sh_slice_address.unwrap_or(0);
        let remaining = n - sh_slice_address.unwrap_or(0);
        let sh_num_tiles_in_slice_minus1 = (p.raster_scan() && remaining > 1)
            .then(|| ue_max(b, f.sh_num_tiles_in_slice_minus1, remaining - 1))
            .transpose()?;
        if constraints.one_slice
            && p.raster_scan()
            && sh_num_tiles_in_slice_minus1.unwrap_or(0) != p.tile_count() - 1
        {
            let reason = VvcCodecError::picture("gci_one_slice_per_pic_constraint_flag");
            return Err(b.field_error(f.sh_num_tiles_in_slice_minus1, reason));
        }
        let sh_slice_type = ph
            .prefix
            .ph_inter_slice_allowed_flag
            .then(|| {
                b.try_map_ue(f.sh_slice_type, |v| match v {
                    0 if permits_inter => Ok(VvcSliceType::B),
                    1 if permits_inter => Ok(VvcSliceType::P),
                    2 if ph.prefix.ph_intra_slice_allowed_flag != Some(false) => {
                        Ok(VvcSliceType::I)
                    }
                    _ => Err(VvcCodecError::invalid(f.sh_slice_type, v)),
                })
            })
            .transpose()?;
        let sh_no_output_of_prior_pics_flag = (ctx.kind.is_irap()
            || ctx.kind == VvcNaluType::GdrNut)
            .then(|| b.bit(f.sh_no_output_of_prior_pics_flag))
            .transpose()?;
        let Alf {
            enabled_flag: sh_alf_enabled_flag,
            aps_id_luma: sh_alf_aps_id_luma,
            cb_enabled_flag: sh_alf_cb_enabled_flag,
            cr_enabled_flag: sh_alf_cr_enabled_flag,
            aps_id_chroma: sh_alf_aps_id_chroma,
            cc_cb_aps_id: sh_alf_cc_cb_aps_id,
            cc_cr_aps_id: sh_alf_cc_cr_aps_id,
        } = read_alf(
            b,
            s,
            p.pps_alf_info_in_ph_flag != Some(true),
            AlfFields {
                enabled: f.sh_alf_enabled_flag,
                count: f.sh_num_alf_aps_ids_luma,
                luma: (f.alf_luma, f.sh_alf_aps_id_luma),
                chroma: [
                    f.sh_alf_cb_enabled_flag,
                    f.sh_alf_cr_enabled_flag,
                    f.sh_alf_aps_id_chroma,
                ],
                cc_cb: [f.sh_alf_cc_cb_enabled_flag, f.sh_alf_cc_cb_aps_id],
                cc_cr: [f.sh_alf_cc_cr_enabled_flag, f.sh_alf_cc_cr_aps_id],
            },
        )?;
        if constraints.no_aps && ph.references_alf_aps(&sh_alf_aps_id_luma, sh_alf_aps_id_chroma) {
            return Err(VvcCodecError::picture("gci_no_aps_constraint_flag"));
        }
        for &id in sh_alf_aps_id_luma.iter().chain(&ph.ph_alf_aps_id_luma) {
            ctx.config
                .require_aps(VvcApsType::Alf, id, ctx.temporal_id, Some(Filter::Luma))?;
        }
        for (id, filter) in [
            (
                sh_alf_aps_id_chroma.or(ph.ph_alf_aps_id_chroma),
                Filter::Chroma,
            ),
            (sh_alf_cc_cb_aps_id.or(ph.ph_alf_cc_cb_aps_id), Filter::Cb),
            (sh_alf_cc_cr_aps_id.or(ph.ph_alf_cc_cr_aps_id), Filter::Cr),
        ] {
            if let Some(id) = id {
                ctx.config
                    .require_aps(VvcApsType::Alf, id, ctx.temporal_id, Some(filter))?;
            }
        }
        let sh_lmcs_used_flag = (picture_header.is_none() && ph.ph_lmcs_aps_id.is_some())
            .then(|| b.bit(f.sh_lmcs_used_flag))
            .transpose()?;
        let sh_explicit_scaling_list_used_flag = (picture_header.is_none()
            && ph.ph_scaling_list_aps_id.is_some())
        .then(|| b.bit(f.sh_explicit_scaling_list_used_flag))
        .transpose()?;
        let (controls, alignment_bits) = b.scope(VvcSliceControls::SCHEMA.root, |b| {
            VvcSliceControls::decode(
                b,
                ctx,
                ph,
                sh_slice_type.unwrap_or(VvcSliceType::I),
                picture_address,
                sh_num_tiles_in_slice_minus1.unwrap_or(0),
            )
        })?;
        // Keep a short slice distinct from an invalid entry point. Per-subset
        // checks below also need the original, escaped byte boundaries.
        if !b.has_bits(CABAC_INIT_BITS) {
            return Err(WireCodecError::eof_bits(
                CABAC_INIT_BITS,
                b.available_bits_up_to(CABAC_INIT_BITS),
            )
            .into());
        }
        if !b.more_rbsp_data() {
            return Err(VvcCodecError::picture("missing slice data"));
        }
        let unparsed_rbsp_bits = b.rbsp_remainder(f.slice_remainder)?;
        let slice = Self {
            nal_unit_type: ctx.kind,
            picture_header,
            sh_subpic_id,
            picture_address,
            sh_slice_address,
            sh_extra_bit,
            sh_num_tiles_in_slice_minus1,
            sh_slice_type,
            sh_no_output_of_prior_pics_flag,
            sh_alf_enabled_flag,
            sh_alf_aps_id_luma,
            sh_alf_cb_enabled_flag,
            sh_alf_cr_enabled_flag,
            sh_alf_aps_id_chroma,
            sh_alf_cc_cb_aps_id,
            sh_alf_cc_cr_aps_id,
            sh_lmcs_used_flag,
            sh_explicit_scaling_list_used_flag,
            controls,
            unparsed_rbsp_bits,
        };
        Ok((slice, alignment_bits))
    }
}

// §7.4.8, Eqs. (142)–(143): offsets count physical bytes, including escapes.
// A cut can precede an escape. Give the shared RBSP reader the two preceding
// octets as lookbehind, without counting them toward this subset's bits.
fn has_cabac_init(data: &[u8], start: usize) -> bool {
    const LOOKBEHIND: usize = 2;
    let prefix = start.min(LOOKBEHIND);
    RbspBitReader::new(&data[start - prefix..]).has_bits(prefix * 8 + CABAC_INIT_BITS)
}

fn invalid_entry(data: &[u8], offsets: &[u32]) -> Option<usize> {
    let mut start = 0;
    for (i, &offset) in offsets.iter().enumerate() {
        let end = start as u64 + u64::from(offset) + 1;
        if end >= data.len() as u64 || !has_cabac_init(&data[..end as usize], start) {
            return Some(i);
        }
        start = end as usize;
    }
    // The remaining subset is delimited by the final offset, with no
    // additional sh_entry_point_offset_minus1 for its length.
    (!has_cabac_init(data, start)).then(|| offsets.len() - 1)
}

impl WireInspectWith<VvcSliceContext<'_>> for VvcSliceHeader {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        ctx: VvcSliceContext<'_>,
    ) -> VvcCodecResult<Self> {
        let base = c.current_byte_offset() as u32;
        let (ebsp, (slice, alignment_bits)) =
            c.sub_bytes_with_raw(Self::F.ebsp, c.remaining(), |payload| {
                payload.rbsp_bits(Self::F.rbsp, payload.remaining(), |b| Self::decode(b, ctx))
            })?;
        let offsets = &slice.controls.sh_entry_point_offset_minus1;
        // §9.3.4.3.5: the final bit read by the decoder may be the stop bit.
        // Zero words after that bit never contribute to initialization.
        let mut coded = ebsp.as_ref();
        let mut coded_bits = slice.unparsed_rbsp_bits;
        while let Some(rest) = coded.strip_suffix(&CABAC_ZERO_WORD_EBSP) {
            coded = rest;
            coded_bits -= 16;
        }
        if offsets.is_empty() && coded_bits >= CABAC_INIT_BITS as u32 {
            return Ok(slice);
        }

        // The alignment marker ends in a nonzero byte. No escape can
        // straddle the header/data boundary. Map it once for the whole grid.
        let mut reader = OwnedRbspBitReader::new(ebsp.as_ref());
        let header_bits = reader.remaining_rbsp_bits()? - slice.unparsed_rbsp_bits;
        reader.skip_bits(header_bits)?;
        let data_start = reader.wire_pos(0);
        if offsets.is_empty() {
            return Err(c.field_error_at(
                Self::F.slice_remainder,
                data_start.shifted_bytes(base),
                VvcCodecError::picture("missing CABAC initialization before zero words"),
            ));
        }
        if let Some(index) = invalid_entry(&coded[data_start.byte as usize..], offsets) {
            let error = VvcCodecError::picture("slice entry point leaves too little coded data");
            if C::TRACING {
                let width = u32::from(
                    slice
                        .controls
                        .sh_entry_offset_len_minus1
                        .expect("offsets present"),
                ) + 1;
                let bits = header_bits - alignment_bits - (offsets.len() - index) as u32 * width;
                let mut field = OwnedRbspBitReader::new(ebsp.as_ref());
                field.skip_bits(bits)?;
                field.prepare_field_start(base, &mut Vec::new());
                return Err(c.field_error_at(
                    VvcSliceControls::F.sh_entry_point_offset_minus1,
                    field.wire_pos(base),
                    error,
                ));
            }
            return Err(error);
        }
        Ok(slice)
    }
}
