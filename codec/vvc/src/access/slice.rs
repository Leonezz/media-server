//! Slice syntax following adaptation parameter selection (§§7.3.7, 7.3.9).
use super::{
    VvcConfig, VvcPictureHeader, VvcRefPicList, VvcSliceContext, VvcSliceType, config::allocation,
    disabled, se_range,
};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult,
    params::{bounded_bits, bounded_ue, ue32},
    profile::zero,
};
use wire_codec::{BitCursor, WireSchema};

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
}

impl VvcReferenceSelection {
    fn decode(
        b: &mut impl BitCursor,
        config: &VvcConfig,
        list: usize,
        previous: Option<u8>,
    ) -> VvcCodecResult<(Self, u8, Option<u8>)> {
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
            if entry.st_ref_pic_flag != Some(false) {
                continue;
            }
            b.scope_indexed(f.long_term, delta_poc_msb_cycle_lt.len() as u32, |b| {
                if selected.ltrp_in_header_flag.unwrap_or(true) {
                    poc_lsb_lt.push(b.u16_bits(f.poc_lsb_lt, poc_bits)?);
                }
                let delta = b
                    .bit(f.delta_poc_msb_cycle_present_flag)?
                    .then(|| ue32(b, f.delta_poc_msb_cycle_lt))
                    .transpose()?;
                delta_poc_msb_cycle_lt.push(delta);
                Ok::<_, VvcCodecError>(())
            })?;
        }
        let n = selected.entries.len() as u8;
        Ok((
            Self {
                rpl_sps_flag,
                rpl_idx,
                local,
                poc_lsb_lt,
                delta_poc_msb_cycle_lt,
            },
            n,
            index,
        ))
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
pub struct VvcSliceControls {
    #[wire(skip)]
    pub lists: Vec<VvcReferenceSelection>,
    /// Override the default active reference counts.
    #[wire(domain = Flag)]
    pub sh_num_ref_idx_active_override_flag: Option<bool>,
    /// Explicit active counts minus one per reference list.
    #[wire(domain = Numeric)]
    pub sh_num_ref_idx_active_minus1: [Option<u8>; 2],
    /// Exchange the P and B slice CABAC initialization tables when set.
    #[wire(domain = Flag)]
    pub sh_cabac_init_flag: Option<bool>,
    /// Select the collocated picture from list 0 when set and list 1 when clear.
    #[wire(domain = Flag)]
    pub sh_collocated_from_l0_flag: Option<bool>,
    /// Active reference index for the collocated picture.
    #[wire(domain = Numeric)]
    pub sh_collocated_ref_idx: Option<u8>,
    /// Initial slice luma QP delta.
    #[wire(domain = Numeric)]
    pub sh_qp_delta: i32,
    /// Slice Cb QP offset.
    #[wire(domain = Numeric)]
    pub sh_cb_qp_offset: Option<i32>,
    /// Slice Cr QP offset.
    #[wire(domain = Numeric)]
    pub sh_cr_qp_offset: Option<i32>,
    /// Slice joint CbCr QP offset.
    #[wire(domain = Numeric)]
    pub sh_joint_cbcr_qp_offset: Option<i32>,
    /// Use luma SAO.
    #[wire(domain = Flag)]
    pub sh_sao_luma_used_flag: Option<bool>,
    /// Use chroma SAO.
    #[wire(domain = Flag)]
    pub sh_sao_chroma_used_flag: Option<bool>,
    /// Deblocking parameters may be present in this slice header when set and are absent when clear.
    #[wire(domain = Flag)]
    pub sh_deblocking_params_present_flag: Option<bool>,
    /// Use dependent quantization.
    #[wire(domain = Flag)]
    pub sh_dep_quant_used_flag: Option<bool>,
    /// Hide coefficient sign data.
    #[wire(domain = Flag)]
    pub sh_sign_data_hiding_used_flag: Option<bool>,
    /// Disable transform skip residual coding.
    #[wire(domain = Flag)]
    pub sh_ts_residual_coding_disabled_flag: Option<bool>,
    /// Entry point offset bit length minus one.
    #[wire(domain = Numeric)]
    pub sh_entry_offset_len_minus1: Option<u8>,
    /// Coded subset byte length minus one, including emulation prevention bytes.
    #[wire(domain = Numeric)]
    pub sh_entry_point_offset_minus1: Vec<u32>,
}

impl VvcSliceControls {
    pub(super) fn retained_heap_bytes(&self) -> usize {
        allocation(&self.lists)
            + allocation(&self.sh_entry_point_offset_minus1)
            + self
                .lists
                .iter()
                .map(|l| {
                    allocation(&l.poc_lsb_lt)
                        + allocation(&l.delta_poc_msb_cycle_lt)
                        + l.local.as_ref().map_or(0, |r| allocation(&r.entries))
                })
                .sum::<usize>()
    }

    pub(super) fn decode(
        b: &mut impl BitCursor,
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
        let mut lists = Vec::new();
        let mut entries = [0; 2];
        if !ctx.kind.is_idr() || s.sps_idr_rpl_present_flag {
            let mut previous = None;
            for (list, count) in entries.iter_mut().enumerate() {
                let (selection, n, index) =
                    b.scope_indexed(VvcReferenceSelection::SCHEMA.root, list as u32, |b| {
                        VvcReferenceSelection::decode(b, ctx.config, list, previous)
                    })?;
                *count = n;
                previous = index;
                lists.push(selection);
            }
        }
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
        let sh_cabac_init_flag = (inter && p.pps_cabac_init_present_flag)
            .then(|| b.bit(f.sh_cabac_init_flag))
            .transpose()?;
        let mvp = inter && ph.ph_temporal_mvp_enabled_flag == Some(true);
        let sh_collocated_from_l0_flag = (mvp && bi)
            .then(|| b.bit(f.sh_collocated_from_l0_flag))
            .transpose()?;
        let n = active[usize::from(sh_collocated_from_l0_flag == Some(false))];
        let sh_collocated_ref_idx = (mvp && n > 1)
            .then(|| bounded_ue(b, f.sh_collocated_ref_idx, n - 1))
            .transpose()?;
        if (slice_type == VvcSliceType::P && p.pps_weighted_pred_flag)
            || (bi && p.pps_weighted_bipred_flag)
        {
            return Err(VvcCodecError::unsupported("slice prediction weight table"));
        }
        let base = 26 + p.pps_init_qp_minus26;
        let sh_qp_delta = se_range(
            b,
            f.sh_qp_delta,
            -6 * i32::from(format.sps_bitdepth_minus8) - base,
            63 - base,
        )?;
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
        let sh_sao_luma_used_flag = s
            .sps_sao_enabled_flag
            .then(|| b.bit(f.sh_sao_luma_used_flag))
            .transpose()?;
        let sh_sao_chroma_used_flag = (s.sps_sao_enabled_flag
            && s.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome)
            .then(|| b.bit(f.sh_sao_chroma_used_flag))
            .transpose()?;
        let sh_deblocking_params_present_flag = (p.pps_deblocking_filter_override_enabled_flag
            == Some(true))
        .then(|| disabled(b, f.sh_deblocking_params_present_flag))
        .transpose()?;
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
        let count = if !format.sps_entry_point_offsets_present_flag {
            0
        } else if format.sps_entropy_coding_sync_enabled_flag {
            return Err(VvcCodecError::unsupported("wavefront entry points"));
        } else if p.raster_scan() {
            tiles_minus1
        } else {
            p.rectangular_tiles(address) - 1
        };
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
        let controls = Self {
            lists,
            sh_num_ref_idx_active_override_flag,
            sh_num_ref_idx_active_minus1,
            sh_cabac_init_flag,
            sh_collocated_from_l0_flag,
            sh_collocated_ref_idx,
            sh_qp_delta,
            sh_cb_qp_offset,
            sh_cr_qp_offset,
            sh_joint_cbcr_qp_offset,
            sh_sao_luma_used_flag,
            sh_sao_chroma_used_flag,
            sh_deblocking_params_present_flag,
            sh_dep_quant_used_flag,
            sh_sign_data_hiding_used_flag,
            sh_ts_residual_coding_disabled_flag,
            sh_entry_offset_len_minus1,
            sh_entry_point_offset_minus1,
        };
        Ok((controls, alignment_bits))
    }
}
