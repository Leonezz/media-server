//! Contextual PH and slice syntax. Coordinates are local to the NAL EBSP.
use super::{VvcConfig, VvcSliceControls, config::Filter, disabled, ue_max};
use crate::{
    VvcApsType, VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcNaluType,
    VvcPictureHeaderPrefix, VvcSlicePrefix, syntax::trailing_bits,
};
use wire_codec::{
    BitCursor, BitRead, ByteCursor, InspectLabel, RbspBitCursor, RbspBitReader, StructSchema,
    WireCodecError, WireInspectWith, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
};

// §§9.3.1, 9.3.2.5: each entropy subset initializes its own arithmetic decoder.
const CABAC_INIT_BITS: usize = 9;
// §7.4.3.15 and Annex A: each terminal 16-bit zero word is escaped on the wire.
const CABAC_ZERO_WORD_EBSP: [u8; 3] = [0, 0, 3];

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "picture_header_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.8", semantics = "7.4.3.8")]
#[wire_scope(rbsp, doc = "Picture header RBSP syntax.")]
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
pub struct VvcPictureHeader {
    #[wire(skip)]
    pub prefix: VvcPictureHeaderPrefix,
    /// Low bits of picture order count, modulo MaxPicOrderCntLsb.
    #[wire(domain = Numeric)]
    pub ph_pic_order_cnt_lsb: u16,
    /// GDR recovery point distance in output order.
    #[wire(domain = Numeric)]
    pub ph_recovery_poc_cnt: Option<u32>,
    /// Explicit cycle of the most significant picture order count bits.
    #[wire(domain = Numeric)]
    pub ph_poc_msb_cycle_val: Option<u32>,
    /// Luma mapping and chroma scaling APS identifier.
    #[wire(domain = Identifier)]
    pub ph_lmcs_aps_id: Option<u8>,
    /// Scale chroma residuals using the LMCS APS.
    #[wire(domain = Flag)]
    pub ph_chroma_residual_scale_flag: Option<bool>,
    /// Explicit scaling list APS identifier.
    #[wire(domain = Identifier)]
    pub ph_scaling_list_aps_id: Option<u8>,
    /// This picture is intended for output.
    #[wire(domain = Flag)]
    pub ph_pic_output_flag: Option<bool>,
    /// Override SPS coding tree partition constraints.
    #[wire(domain = Flag)]
    pub ph_partition_constraints_override_flag: Option<bool>,
    /// Intra QP delta subdivision depth.
    #[wire(domain = Numeric)]
    pub ph_cu_qp_delta_subdiv_intra_slice: Option<u32>,
    /// Inter QP delta subdivision depth.
    #[wire(domain = Numeric)]
    pub ph_cu_qp_delta_subdiv_inter_slice: Option<u32>,
    /// Enable temporal motion vector prediction.
    #[wire(domain = Flag)]
    pub ph_temporal_mvp_enabled_flag: Option<bool>,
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
    /// Joint Cb and Cr residuals have opposite signs when set and matching signs when clear.
    #[wire(domain = Flag)]
    pub ph_joint_cbcr_sign_flag: Option<bool>,
}

impl VvcPictureHeader {
    fn decode_tail(
        b: &mut impl BitCursor,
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
        if gdr && !s.prefix.sps_gdr_enabled_flag {
            return Err(VvcCodecError::picture("GDR disabled by SPS"));
        }
        let inter = prefix.ph_inter_slice_allowed_flag;
        let intra = prefix.ph_intra_slice_allowed_flag.unwrap_or(true);
        if prefix.ph_gdr_or_irap_pic_flag && !gdr && inter {
            return Err(VvcCodecError::picture(
                "inter slices signalled in independent-layer IRAP",
            ));
        }
        let poc_bits = u32::from(
            s.prefix
                .sample_format
                .expect("bound SPS")
                .sps_log2_max_pic_order_cnt_lsb_minus4,
        ) + 4;
        let ph_pic_order_cnt_lsb = b.u16_bits(f.ph_pic_order_cnt_lsb, poc_bits)?;
        let ph_recovery_poc_cnt = gdr
            .then(|| ue_max(b, f.ph_recovery_poc_cnt, (1 << poc_bits) - 1))
            .transpose()?;
        let ph_poc_msb_cycle_val = if let Some(n) = s.sps_poc_msb_cycle_len_minus1
            && b.bit(f.ph_poc_msb_cycle_present_flag)?
        {
            Some(b.u32_bits(f.ph_poc_msb_cycle_val, u32::from(n) + 1)?)
        } else {
            None
        };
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
        let ph_pic_output_flag = (p.pps_output_flag_present_flag && !prefix.ph_non_ref_pic_flag)
            .then(|| b.bit(f.ph_pic_output_flag))
            .transpose()?;
        let ph_partition_constraints_override_flag = s
            .sps_partition_constraints_override_enabled_flag
            .then(|| disabled(b, f.ph_partition_constraints_override_flag))
            .transpose()?;
        // §7.4.3.8: without a PH override both trees inherit their SPS limits.
        let max_subdiv = |qt_diff: u32, mtt_depth: u32| {
            let ctu_log2 = u32::from(s.prefix.sps_log2_ctu_size_minus5) + 5;
            let min_cb_log2 = u32::from(s.sps_log2_min_luma_coding_block_size_minus2) + 2;
            2 * (ctu_log2 - (min_cb_log2 + qt_diff) + mtt_depth)
        };
        let ph_cu_qp_delta_subdiv_intra_slice = (intra && p.pps_cu_qp_delta_enabled_flag)
            .then(|| {
                ue_max(
                    b,
                    f.ph_cu_qp_delta_subdiv_intra_slice,
                    max_subdiv(
                        s.sps_log2_diff_min_qt_min_cb_intra_slice_luma,
                        s.sps_max_mtt_hierarchy_depth_intra_slice_luma,
                    ),
                )
            })
            .transpose()?;
        let ph_cu_qp_delta_subdiv_inter_slice = (inter && p.pps_cu_qp_delta_enabled_flag)
            .then(|| {
                ue_max(
                    b,
                    f.ph_cu_qp_delta_subdiv_inter_slice,
                    max_subdiv(
                        s.sps_log2_diff_min_qt_min_cb_inter_slice,
                        s.sps_max_mtt_hierarchy_depth_inter_slice,
                    ),
                )
            })
            .transpose()?;
        let ph_temporal_mvp_enabled_flag = (inter && s.sps_temporal_mvp_enabled_flag)
            .then(|| b.bit(f.ph_temporal_mvp_enabled_flag))
            .transpose()?;
        let ph_mmvd_fullpel_only_flag = (inter
            && s.sps_mmvd_fullpel_only_enabled_flag == Some(true))
        .then(|| b.bit(f.ph_mmvd_fullpel_only_flag))
        .transpose()?;
        let ph_mvd_l1_zero_flag = inter.then(|| b.bit(f.ph_mvd_l1_zero_flag)).transpose()?;
        let ph_bdof_disabled_flag = (inter && s.sps_bdof_control_present_in_ph_flag == Some(true))
            .then(|| b.bit(f.ph_bdof_disabled_flag))
            .transpose()?;
        let ph_dmvr_disabled_flag = (inter && s.sps_dmvr_control_present_in_ph_flag == Some(true))
            .then(|| b.bit(f.ph_dmvr_disabled_flag))
            .transpose()?;
        let ph_prof_disabled_flag = (inter && s.sps_prof_control_present_in_ph_flag == Some(true))
            .then(|| b.bit(f.ph_prof_disabled_flag))
            .transpose()?;
        let ph_joint_cbcr_sign_flag = (s.sps_joint_cbcr_enabled_flag == Some(true))
            .then(|| b.bit(f.ph_joint_cbcr_sign_flag))
            .transpose()?;
        Ok(Self {
            prefix,
            ph_pic_order_cnt_lsb,
            ph_recovery_poc_cnt,
            ph_poc_msb_cycle_val,
            ph_lmcs_aps_id,
            ph_chroma_residual_scale_flag,
            ph_scaling_list_aps_id,
            ph_pic_output_flag,
            ph_partition_constraints_override_flag,
            ph_cu_qp_delta_subdiv_intra_slice,
            ph_cu_qp_delta_subdiv_inter_slice,
            ph_temporal_mvp_enabled_flag,
            ph_mmvd_fullpel_only_flag,
            ph_mvd_l1_zero_flag,
            ph_bdof_disabled_flag,
            ph_dmvr_disabled_flag,
            ph_prof_disabled_flag,
            ph_joint_cbcr_sign_flag,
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
#[wire_scope(alf_luma, doc = "Luma adaptive loop filter APS reference.")]
#[wire_transient(sh_num_alf_aps_ids_luma, domain = Numeric, doc = "Number of luma APS references.")]
#[wire_transient(sh_alf_cc_cb_enabled_flag, domain = Flag, doc = "Cb cross-component ALF APS follows.")]
#[wire_transient(sh_alf_cc_cr_enabled_flag, domain = Flag, doc = "Cr cross-component ALF APS follows.")]
#[wire_opaque(slice_remainder, doc = "CABAC-coded slice data and trailing bits.")]
pub struct VvcSliceHeader {
    #[wire(skip)]
    pub picture_header: Option<VvcPictureHeader>,
    /// Slice index within the subpicture when pps_rect_slice_flag is set, otherwise the first tile's raster-scan index.
    #[wire(domain = Contextual)]
    pub sh_slice_address: Option<u32>,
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
        let picture_header = prefix
            .picture_header
            .map(|ph| {
                b.scope(VvcPictureHeader::SCHEMA.root, |b| {
                    VvcPictureHeader::decode_tail(b, ctx.config, ph)
                })
            })
            .transpose()?;
        let ph = match (&picture_header, ctx.picture_header) {
            (Some(ph), None) if !p.raster_scan() && p.address_count() == 1 => ph,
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
        if let Some(id) = ph.ph_lmcs_aps_id {
            ctx.config
                .require_aps(VvcApsType::Lmcs, id, ctx.temporal_id, None)?;
        }
        if let Some(id) = ph.ph_scaling_list_aps_id {
            ctx.config
                .require_aps(VvcApsType::Scaling, id, ctx.temporal_id, None)?;
        }
        let n = p.address_count();
        let sh_slice_address = (n > 1)
            .then(|| {
                b.try_map_bits(f.sh_slice_address, (n - 1).ilog2() + 1, |value| {
                    if value >= u64::from(n) {
                        return Err(VvcCodecError::invalid(f.sh_slice_address, value));
                    }
                    Ok(value as u32)
                })
            })
            .transpose()?;
        let remaining = n - sh_slice_address.unwrap_or(0);
        let sh_num_tiles_in_slice_minus1 = (p.raster_scan() && remaining > 1)
            .then(|| ue_max(b, f.sh_num_tiles_in_slice_minus1, remaining - 1))
            .transpose()?;
        let sh_slice_type = ph
            .prefix
            .ph_inter_slice_allowed_flag
            .then(|| {
                b.try_map_ue(f.sh_slice_type, |v| match v {
                    0 if !ctx.kind.is_irap() => Ok(VvcSliceType::B),
                    1 if !ctx.kind.is_irap() => Ok(VvcSliceType::P),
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
        let sh_alf_enabled_flag = s
            .sps_alf_enabled_flag
            .then(|| b.bit(f.sh_alf_enabled_flag))
            .transpose()?;
        let alf = sh_alf_enabled_flag == Some(true);
        let mut sh_alf_aps_id_luma = Vec::new();
        if alf {
            let count = b.u8_bits(f.sh_num_alf_aps_ids_luma, 3)?;
            for i in 0..count {
                sh_alf_aps_id_luma.push(b.scope_indexed(f.alf_luma, u32::from(i), |b| {
                    b.u8_bits(f.sh_alf_aps_id_luma, 3)
                })?);
            }
        }
        let chroma = alf && s.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome;
        let sh_alf_cb_enabled_flag = chroma
            .then(|| b.bit(f.sh_alf_cb_enabled_flag))
            .transpose()?;
        let sh_alf_cr_enabled_flag = chroma
            .then(|| b.bit(f.sh_alf_cr_enabled_flag))
            .transpose()?;
        let sh_alf_aps_id_chroma = (sh_alf_cb_enabled_flag == Some(true)
            || sh_alf_cr_enabled_flag == Some(true))
        .then(|| b.u8_bits(f.sh_alf_aps_id_chroma, 3))
        .transpose()?;
        let cc = alf && s.sps_ccalf_enabled_flag == Some(true);
        let sh_alf_cc_cb_aps_id = (cc && b.bit(f.sh_alf_cc_cb_enabled_flag)?)
            .then(|| b.u8_bits(f.sh_alf_cc_cb_aps_id, 3))
            .transpose()?;
        let sh_alf_cc_cr_aps_id = (cc && b.bit(f.sh_alf_cc_cr_enabled_flag)?)
            .then(|| b.u8_bits(f.sh_alf_cc_cr_aps_id, 3))
            .transpose()?;
        for &id in &sh_alf_aps_id_luma {
            ctx.config
                .require_aps(VvcApsType::Alf, id, ctx.temporal_id, Some(Filter::Luma))?;
        }
        for (id, filter) in [
            (sh_alf_aps_id_chroma, Filter::Chroma),
            (sh_alf_cc_cb_aps_id, Filter::Cb),
            (sh_alf_cc_cr_aps_id, Filter::Cr),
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
                sh_slice_address.unwrap_or(0),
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
            picture_header,
            sh_slice_address,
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
