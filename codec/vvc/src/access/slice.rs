//! Slice syntax following adaptation parameter selection (§§7.3.7, 7.3.9).
use super::{
    VvcConfig, VvcPictureHeader, VvcRefPicList, VvcSequenceHeader, VvcSliceContext, VvcSliceType,
    config::allocation, se_range, ue_max,
};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult,
    params::{bounded_bits, bounded_ue},
    profile::zero,
};
use wire_codec::{BitCursor, RbspBitCursor, WireSchema};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ref_pic_lists", spec = media_standards::H266_V4, syntax = "7.3.9", semantics = "7.4.10")]
#[wire_scope(long_term, doc = "Long-term reference supplement.")]
#[wire_transient(
    delta_poc_msb_cycle_present_flag,
    domain = Flag,
    doc = "A delta POC MSB cycle follows."
)]
pub struct VvcReferenceSelection {
    /// Select an SPS reference list instead of coding a local list.
    #[wire(domain = Flag)]
    pub rpl_sps_flag: Option<bool>,
    /// Explicit SPS list index.
    #[wire(domain = Numeric)]
    pub rpl_idx: Option<u8>,
    #[wire(skip)]
    pub local: Option<VvcRefPicList>,
    /// POC low bits signalled here for long-term references.
    #[wire(domain = Numeric)]
    pub poc_lsb_lt: Vec<u16>,
    /// Optional POC MSB cycle distances in long-term entry order.
    #[wire(domain = Numeric)]
    pub delta_poc_msb_cycle_lt: Vec<Option<u32>>,
    // §7.4.10: resolved once while the previous list and PPS are in scope.
    #[wire(skip)]
    selected_sps_index: Option<u8>,
}

impl VvcReferenceSelection {
    /// Resolve the selected candidate, including implicit index zero, a
    /// copied SPS list and an L1 index inferred from L0. Use the sequence
    /// bound to the same access unit.
    pub fn selected<'a>(
        &'a self,
        sps: &'a VvcSequenceHeader,
        list: usize,
    ) -> Option<&'a VvcRefPicList> {
        if list > 1 {
            return None;
        }
        self.local.as_ref().or_else(|| {
            let source = if sps.sps_rpl1_same_as_rpl0_flag {
                0
            } else {
                list
            };
            sps.ref_pic_lists
                .get(source)?
                .get(usize::from(self.selected_sps_index?))
        })
    }

    pub(super) fn retained_heap_bytes(lists: &Vec<Self>) -> usize {
        allocation(lists)
            + lists
                .iter()
                .map(|l| {
                    allocation(&l.poc_lsb_lt)
                        + allocation(&l.delta_poc_msb_cycle_lt)
                        + l.local.as_ref().map_or(0, |r| allocation(&r.entries))
                })
                .sum::<usize>()
    }

    pub(super) fn pair(b: &mut impl BitCursor, config: &VvcConfig) -> VvcCodecResult<Vec<Self>> {
        let mut lists = Vec::with_capacity(2);
        let mut previous = None;
        for i in 0..2 {
            let selection = b.scope_indexed(Self::SCHEMA.root, i, |b| {
                Self::decode(b, config, i as usize, previous)
            })?;
            previous = selection.selected_sps_index;
            lists.push(selection);
        }
        Ok(lists)
    }

    pub(super) fn counts(lists: &[Self], sps: &VvcSequenceHeader) -> VvcCodecResult<[u8; 2]> {
        let mut entries = [0; 2];
        for (i, selection) in lists.iter().enumerate() {
            let list = selection
                .selected(sps, i)
                .ok_or_else(|| VvcCodecError::picture("unavailable SPS reference list index"))?;
            entries[i] = list.entries.len() as u8;
        }
        Ok(entries)
    }

    fn decode(
        b: &mut impl BitCursor,
        config: &VvcConfig,
        list: usize,
        previous: Option<u8>,
    ) -> VvcCodecResult<Self> {
        let s = config.sequence();
        let f = &Self::F;
        let candidates = &s.ref_pic_lists[if s.sps_rpl1_same_as_rpl0_flag {
            0
        } else {
            list
        }];
        let explicit = list == 0 || config.picture().pps_rpl1_idx_present_flag;
        let rpl_sps_flag = (explicit && !candidates.is_empty())
            .then(|| b.bit(f.rpl_sps_flag))
            .transpose()?;
        let use_sps = !candidates.is_empty() && rpl_sps_flag.unwrap_or(previous.is_some());
        let rpl_idx = (explicit && use_sps && candidates.len() > 1)
            .then(|| {
                let max = (candidates.len() - 1) as u8;
                bounded_bits(b, f.rpl_idx, max.ilog2() + 1, max)
            })
            .transpose()?;
        let index = use_sps.then(|| {
            if candidates.len() == 1 {
                0
            } else {
                rpl_idx.or(previous).unwrap_or(0)
            }
        });
        let poc_bits = u32::from(
            s.prefix
                .sample_format
                .expect("bound SPS")
                .sps_log2_max_pic_order_cnt_lsb_minus4,
        ) + 4;
        let local = (!use_sps)
            .then(|| {
                b.scope(VvcRefPicList::SCHEMA.root, |b| {
                    VvcRefPicList::decode(
                        b,
                        s.sps_long_term_ref_pics_flag,
                        s.sps_weighted_pred_flag || s.sps_weighted_bipred_flag,
                        poc_bits,
                        false,
                        config.max_ilrp_idx(),
                    )
                })
            })
            .transpose()?;
        let selected = local
            .as_ref()
            .or_else(|| index.and_then(|i| candidates.get(usize::from(i))))
            .ok_or_else(|| VvcCodecError::picture("unavailable SPS reference list index"))?;
        let mut poc_lsb_lt = Vec::new();
        let mut delta_poc_msb_cycle_lt = Vec::new();
        for entry in &selected.entries {
            if let Some(index) = entry.ilrp_idx {
                if config.max_ilrp_idx().is_none_or(|limit| index > limit) {
                    return Err(VvcCodecError::picture("unavailable direct reference layer"));
                }
                continue;
            }
            if entry.st_ref_pic_flag != Some(false) {
                continue;
            }
            b.scope_indexed(f.long_term, delta_poc_msb_cycle_lt.len() as u32, |b| {
                if selected.ltrp_in_header_flag.unwrap_or(true) {
                    poc_lsb_lt.push(b.u16_bits(f.poc_lsb_lt, poc_bits)?);
                }
                let delta = b
                    .bit(f.delta_poc_msb_cycle_present_flag)?
                    .then(|| ue_max(b, f.delta_poc_msb_cycle_lt, 1 << (32 - poc_bits)))
                    .transpose()?;
                delta_poc_msb_cycle_lt.push(delta);
                Ok::<_, VvcCodecError>(())
            })?;
        }
        Ok(Self {
            rpl_sps_flag,
            rpl_idx,
            local,
            poc_lsb_lt,
            delta_poc_msb_cycle_lt,
            selected_sps_index: index,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "slice_controls", spec = media_standards::H266_V4, syntax = "7.3.7", semantics = "7.4.8")]
#[wire_scope(active_list, doc = "One active reference list.")]
#[wire_scope(entry, doc = "One slice entry point.")]
#[wire_transient(
    byte_alignment_bit_equal_to_one,
    domain = Fixed,
    doc = "Fixed one bit marking the start of byte alignment.",
    syntax = "7.3.2.17",
    semantics = "7.4.3.17"
)]
#[wire_transient(
    byte_alignment_bit_equal_to_zero,
    domain = Reserved,
    doc = "Zero alignment padding.",
    syntax = "7.3.2.17",
    semantics = "7.4.3.17"
)]
#[wire_transient(
    sh_slice_header_extension_length,
    quantity = PayloadBytes,
    doc = "Number of reserved header extension bytes."
)]
#[wire_scope(extension, doc = "One reserved header extension byte.")]
pub struct VvcSliceControls {
    #[wire(skip)]
    pub lists: Vec<VvcReferenceSelection>,
    /// Override the default active reference counts.
    #[wire(domain = Flag)]
    pub sh_num_ref_idx_active_override_flag: Option<bool>,
    /// Explicit active counts minus one per reference list.
    #[wire(domain = Numeric)]
    pub sh_num_ref_idx_active_minus1: [Option<u8>; 2],
    /// Effective reference counts from Eq. (139), including PPS defaults.
    #[wire(skip)]
    pub(super) active_counts: [u8; 2],
    /// Exchange the P and B slice CABAC initialization tables when set.
    #[wire(domain = Flag)]
    pub sh_cabac_init_flag: Option<bool>,
    /// Select the collocated picture from list 0 when set and list 1 when clear.
    #[wire(domain = Flag)]
    pub sh_collocated_from_l0_flag: Option<bool>,
    /// Active reference index for the collocated picture.
    #[wire(domain = Numeric)]
    pub sh_collocated_ref_idx: Option<u8>,
    #[wire(skip)]
    pub weights: Option<Box<super::VvcPredictionWeights>>,
    /// Initial slice luma QP delta.
    #[wire(domain = Numeric)]
    pub sh_qp_delta: Option<i32>,
    /// Slice Cb QP offset.
    #[wire(domain = Numeric)]
    pub sh_cb_qp_offset: Option<i32>,
    /// Slice Cr QP offset.
    #[wire(domain = Numeric)]
    pub sh_cr_qp_offset: Option<i32>,
    /// Slice joint CbCr QP offset.
    #[wire(domain = Numeric)]
    pub sh_joint_cbcr_qp_offset: Option<i32>,
    /// Allow CU-level selection from the chroma QP offset list.
    #[wire(domain = Flag)]
    pub sh_cu_chroma_qp_offset_enabled_flag: Option<bool>,
    /// Use luma SAO.
    #[wire(domain = Flag)]
    pub sh_sao_luma_used_flag: Option<bool>,
    /// Use chroma SAO.
    #[wire(domain = Flag)]
    pub sh_sao_chroma_used_flag: Option<bool>,
    /// Deblocking parameters may be present in this slice header when set and are absent when clear.
    #[wire(domain = Flag)]
    pub sh_deblocking_params_present_flag: Option<bool>,
    /// Logical suffix at the inferred enable flag (§7.4.8).
    #[wire(skip)]
    pub(crate) dbf_suffix_bits: Option<std::num::NonZeroU32>,
    /// Disable deblocking for this slice.
    #[wire(domain = Flag)]
    pub sh_deblocking_filter_disabled_flag: Option<bool>,
    /// Luma beta offset divided by two.
    #[wire(domain = Numeric)]
    pub sh_luma_beta_offset_div2: Option<i32>,
    /// Luma tc offset divided by two.
    #[wire(domain = Numeric)]
    pub sh_luma_tc_offset_div2: Option<i32>,
    /// Cb beta offset divided by two.
    #[wire(domain = Numeric)]
    pub sh_cb_beta_offset_div2: Option<i32>,
    /// Cb tc offset divided by two.
    #[wire(domain = Numeric)]
    pub sh_cb_tc_offset_div2: Option<i32>,
    /// Cr beta offset divided by two.
    #[wire(domain = Numeric)]
    pub sh_cr_beta_offset_div2: Option<i32>,
    /// Cr tc offset divided by two.
    #[wire(domain = Numeric)]
    pub sh_cr_tc_offset_div2: Option<i32>,
    /// Reserved extension bytes when the PPS enables this syntax.
    #[wire(domain = Reserved)]
    pub sh_slice_header_extension_data_byte: Option<Vec<u8>>,
    /// Use dependent quantization.
    #[wire(domain = Flag)]
    pub sh_dep_quant_used_flag: Option<bool>,
    /// Hide coefficient sign data.
    #[wire(domain = Flag)]
    pub sh_sign_data_hiding_used_flag: Option<bool>,
    /// Disable transform skip residual coding.
    #[wire(domain = Flag)]
    pub sh_ts_residual_coding_disabled_flag: Option<bool>,
    /// Rice parameter for transform skip coding minus one.
    #[wire(domain = Numeric)]
    pub sh_ts_residual_coding_rice_idx_minus1: Option<u8>,
    /// Reverse the last significant coefficient coding order.
    #[wire(domain = Flag)]
    pub sh_reverse_last_sig_coeff_flag: Option<bool>,
    /// Entry point offset bit length minus one.
    #[wire(domain = Numeric)]
    pub sh_entry_offset_len_minus1: Option<u8>,
    /// Coded subset byte length minus one, including emulation prevention bytes.
    #[wire(domain = Numeric)]
    pub sh_entry_point_offset_minus1: Vec<u32>,
}

impl VvcSliceControls {
    // §§7.3.2.17 and 7.3.11.1. Used by the slice header and by
    // all non-final CABAC subsets.
    pub(crate) fn byte_alignment(b: &mut impl BitCursor) -> VvcCodecResult<u32> {
        let f = &Self::F;
        b.try_map_bit(f.byte_alignment_bit_equal_to_one, |v| {
            if v {
                Ok(v)
            } else {
                Err(VvcCodecError::invalid(f.byte_alignment_bit_equal_to_one, v))
            }
        })?;
        // Keep the distance back to the last offset for deferred, physical
        // bounds checks. Alignment always starts with one bit, even at a byte.
        let mut alignment_bits = 1;
        while !b.is_byte_aligned() {
            zero(b, f.byte_alignment_bit_equal_to_zero)?;
            alignment_bits += 1;
        }
        Ok(alignment_bits)
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        VvcReferenceSelection::retained_heap_bytes(&self.lists)
            + self
                .weights
                .as_deref()
                .map_or(0, super::VvcPredictionWeights::retained_heap_bytes)
            + self
                .sh_slice_header_extension_data_byte
                .as_ref()
                .map_or(0, allocation)
            + allocation(&self.sh_entry_point_offset_minus1)
    }

    pub(super) fn decode(
        b: &mut impl RbspBitCursor,
        ctx: VvcSliceContext<'_>,
        ph: &VvcPictureHeader,
        slice_type: VvcSliceType,
        address: u32,
        tiles_minus1: u32,
    ) -> VvcCodecResult<(Self, u32)> {
        let f = &Self::F;
        let s = ctx.config.sequence();
        let p = ctx.config.picture();
        let format = s.prefix.sample_format.expect("bound SPS");
        let in_ph = p.pps_rpl_info_in_ph_flag == Some(true);
        let lists = if !in_ph && (!ctx.kind.is_idr() || s.sps_idr_rpl_present_flag) {
            VvcReferenceSelection::pair(b, ctx.config)?
        } else {
            Vec::new()
        };
        let entries = VvcReferenceSelection::counts(if in_ph { &ph.lists } else { &lists }, s)?;
        let inter = slice_type != VvcSliceType::I;
        let bi = slice_type == VvcSliceType::B;
        let sh_num_ref_idx_active_override_flag = ((inter && entries[0] > 1)
            || (bi && entries[1] > 1))
            .then(|| b.bit(f.sh_num_ref_idx_active_override_flag))
            .transpose()?;
        let mut sh_num_ref_idx_active_minus1 = [None; 2];
        let mut active = [0; 2];
        for i in 0..(usize::from(inter) + usize::from(bi)) {
            if entries[i] == 0 {
                return Err(VvcCodecError::picture(
                    "inter slice has no active reference",
                ));
            }
            if sh_num_ref_idx_active_override_flag == Some(true) && entries[i] > 1 {
                sh_num_ref_idx_active_minus1[i] =
                    Some(b.scope_indexed(f.active_list, i as u32, |b| {
                        bounded_ue(b, f.sh_num_ref_idx_active_minus1, (entries[i] - 1).min(14))
                    })?);
            }
            active[i] = sh_num_ref_idx_active_minus1[i]
                .unwrap_or(p.pps_num_ref_idx_default_active_minus1[i])
                .min(entries[i] - 1)
                + 1;
        }
        // §§7.4.3.8, 8.3.2. An ILRP has to be an active entry, even
        // when the list itself was signalled earlier in the SPS or PH.
        if s.sps_inter_layer_prediction_enabled_flag == Some(true) {
            for (i, selection) in (if in_ph { &ph.lists } else { &lists }).iter().enumerate() {
                let list = selection
                    .selected(s, i)
                    .ok_or_else(|| VvcCodecError::picture("unavailable reference list"))?;
                for (j, entry) in list.entries.iter().enumerate() {
                    if entry.ilrp_idx.is_some() {
                        if j >= usize::from(active[i]) {
                            return Err(VvcCodecError::picture("inactive inter-layer reference"));
                        }
                        if ph.ph_poc_msb_cycle_val.is_some() {
                            return Err(VvcCodecError::picture(
                                "explicit POC cycle with inter-layer reference",
                            ));
                        }
                    }
                }
            }
        }
        let sh_cabac_init_flag = (inter && p.pps_cabac_init_present_flag)
            .then(|| b.bit(f.sh_cabac_init_flag))
            .transpose()?;
        let mvp = inter && ph.ph_temporal_mvp_enabled_flag == Some(true);
        let sh_collocated_from_l0_flag = (mvp && !in_ph && bi)
            .then(|| b.bit(f.sh_collocated_from_l0_flag))
            .transpose()?;
        let n = active[ph.collocated_list(slice_type, sh_collocated_from_l0_flag)];
        if mvp && in_ph && ph.ph_collocated_ref_idx.unwrap_or(0) >= n {
            return Err(VvcCodecError::picture(
                "collocated reference is not active in the slice",
            ));
        }
        let sh_collocated_ref_idx = (mvp && !in_ph && n > 1)
            .then(|| bounded_ue(b, f.sh_collocated_ref_idx, n - 1))
            .transpose()?;
        let weighted = (slice_type == VvcSliceType::P && p.pps_weighted_pred_flag)
            || (bi && p.pps_weighted_bipred_flag);
        let weights = (weighted && p.pps_wp_info_in_ph_flag != Some(true))
            .then(|| {
                b.scope(super::VvcPredictionWeights::SCHEMA.root, |b| {
                    super::VvcPredictionWeights::decode(b, ctx.config, active)
                })
            })
            .transpose()?;
        if weighted {
            weights
                .as_deref()
                .or(ph.weights.as_deref())
                .ok_or_else(|| VvcCodecError::picture("missing prediction weight table"))?
                .check_active(active)?;
        }
        let base = 26 + p.pps_init_qp_minus26;
        let sh_qp_delta = (p.pps_qp_delta_info_in_ph_flag != Some(true))
            .then(|| {
                se_range(
                    b,
                    f.sh_qp_delta,
                    -6 * i32::from(format.sps_bitdepth_minus8) - base,
                    63 - base,
                )
            })
            .transpose()?;
        let qp = p.pps_slice_chroma_qp_offsets_present_flag == Some(true);
        let mut offset = |field, init: Option<i32>| {
            let init = init.unwrap_or(0);
            se_range(b, field, (-12 - init).max(-12), (12 - init).min(12))
        };
        let sh_cb_qp_offset = qp
            .then(|| offset(f.sh_cb_qp_offset, p.pps_cb_qp_offset))
            .transpose()?;
        let sh_cr_qp_offset = qp
            .then(|| offset(f.sh_cr_qp_offset, p.pps_cr_qp_offset))
            .transpose()?;
        let sh_joint_cbcr_qp_offset = (qp && s.sps_joint_cbcr_enabled_flag == Some(true))
            .then(|| offset(f.sh_joint_cbcr_qp_offset, p.pps_joint_cbcr_qp_offset_value))
            .transpose()?;
        let sh_cu_chroma_qp_offset_enabled_flag = (p.pps_cu_chroma_qp_offset_list_enabled_flag
            == Some(true))
        .then(|| b.bit(f.sh_cu_chroma_qp_offset_enabled_flag))
        .transpose()?;
        let sao = s.sps_sao_enabled_flag && p.pps_sao_info_in_ph_flag != Some(true);
        let sh_sao_luma_used_flag = sao.then(|| b.bit(f.sh_sao_luma_used_flag)).transpose()?;
        let sh_sao_chroma_used_flag = (sao
            && s.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome)
            .then(|| b.bit(f.sh_sao_chroma_used_flag))
            .transpose()?;
        let sh_deblocking_params_present_flag = (p.pps_deblocking_filter_override_enabled_flag
            == Some(true)
            && p.pps_dbf_info_in_ph_flag != Some(true))
        .then(|| b.bit(f.sh_deblocking_params_present_flag))
        .transpose()?;
        let dbf_suffix_bits =
            if p.dbf_suffix_bits.is_some() && sh_deblocking_params_present_flag == Some(true) {
                std::num::NonZeroU32::new(b.remaining_rbsp_bits()?)
            } else {
                None
            };
        let (
            sh_deblocking_filter_disabled_flag,
            [
                sh_luma_beta_offset_div2,
                sh_luma_tc_offset_div2,
                sh_cb_beta_offset_div2,
                sh_cb_tc_offset_div2,
                sh_cr_beta_offset_div2,
                sh_cr_tc_offset_div2,
            ],
        ) = super::deblocking(
            b,
            p,
            sh_deblocking_params_present_flag,
            f.sh_deblocking_filter_disabled_flag,
            [
                f.sh_luma_beta_offset_div2,
                f.sh_luma_tc_offset_div2,
                f.sh_cb_beta_offset_div2,
                f.sh_cb_tc_offset_div2,
                f.sh_cr_beta_offset_div2,
                f.sh_cr_tc_offset_div2,
            ],
        )?;
        let sh_dep_quant_used_flag = s
            .sps_dep_quant_enabled_flag
            .then(|| b.bit(f.sh_dep_quant_used_flag))
            .transpose()?;
        let sh_sign_data_hiding_used_flag = (s.sps_sign_data_hiding_enabled_flag
            && sh_dep_quant_used_flag != Some(true))
        .then(|| b.bit(f.sh_sign_data_hiding_used_flag))
        .transpose()?;
        let sh_ts_residual_coding_disabled_flag = (s.sps_transform_skip_enabled_flag
            && sh_dep_quant_used_flag != Some(true)
            && sh_sign_data_hiding_used_flag != Some(true))
        .then(|| b.bit(f.sh_ts_residual_coding_disabled_flag))
        .transpose()?;
        let sh_ts_residual_coding_rice_idx_minus1 = (sh_ts_residual_coding_disabled_flag
            != Some(true)
            && s.range_extension
                .is_some_and(|r| r.sps_ts_residual_coding_rice_present_in_sh_flag == Some(true)))
        .then(|| b.u8_bits(f.sh_ts_residual_coding_rice_idx_minus1, 3))
        .transpose()?;
        let sh_reverse_last_sig_coeff_flag = s
            .range_extension
            .is_some_and(|r| r.sps_reverse_last_sig_coeff_enabled_flag)
            .then(|| b.bit(f.sh_reverse_last_sig_coeff_flag))
            .transpose()?;
        let sh_slice_header_extension_data_byte = p
            .pps_slice_header_extension_present_flag
            .then(|| {
                super::header_extension(
                    b,
                    f.sh_slice_header_extension_length,
                    f.extension,
                    f.sh_slice_header_extension_data_byte,
                )
            })
            .transpose()?;
        let count = p.entry_points(&s.prefix, address, tiles_minus1)?;
        let sh_entry_offset_len_minus1 = (count > 0)
            .then(|| bounded_ue(b, f.sh_entry_offset_len_minus1, 31))
            .transpose()?;
        let mut sh_entry_point_offset_minus1 = Vec::new();
        if let Some(size) = sh_entry_offset_len_minus1 {
            for i in 0..count {
                sh_entry_point_offset_minus1.push(b.scope_indexed(f.entry, i, |b| {
                    b.u32_bits(f.sh_entry_point_offset_minus1, u32::from(size) + 1)
                })?);
            }
        }
        let alignment_bits = Self::byte_alignment(b)?;
        let controls = Self {
            dbf_suffix_bits,
            lists,
            sh_num_ref_idx_active_override_flag,
            sh_num_ref_idx_active_minus1,
            active_counts: active,
            sh_cabac_init_flag,
            sh_collocated_from_l0_flag,
            sh_collocated_ref_idx,
            weights,
            sh_qp_delta,
            sh_cb_qp_offset,
            sh_cr_qp_offset,
            sh_joint_cbcr_qp_offset,
            sh_sao_luma_used_flag,
            sh_sao_chroma_used_flag,
            sh_deblocking_params_present_flag,
            sh_cu_chroma_qp_offset_enabled_flag,
            sh_deblocking_filter_disabled_flag,
            sh_luma_beta_offset_div2,
            sh_luma_tc_offset_div2,
            sh_cb_beta_offset_div2,
            sh_cb_tc_offset_div2,
            sh_cr_beta_offset_div2,
            sh_cr_tc_offset_div2,
            sh_slice_header_extension_data_byte,
            sh_dep_quant_used_flag,
            sh_sign_data_hiding_used_flag,
            sh_ts_residual_coding_disabled_flag,
            sh_ts_residual_coding_rice_idx_minus1,
            sh_reverse_last_sig_coeff_flag,
            sh_entry_offset_len_minus1,
            sh_entry_point_offset_minus1,
        };
        Ok((controls, alignment_bits))
    }
}
