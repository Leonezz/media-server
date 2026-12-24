//! H.264 §§7.3.3 and 7.4.3. Parse only the header of a type 1 or type 5
//! slice. The remainder may start part-way through a byte and belongs to the
//! entropy decoder, so the traced scope ends exactly at the final header bit.

mod parameters;
mod references;
#[cfg(test)]
mod tests;

pub use parameters::AvcParameterSets;
/// Compatibility name for existing AVC callers.
pub use parameters::AvcParameterSets as ParameterSets;
pub use parameters::pps_sps_id;
use references::RefLimits;
pub use references::{Mmco, PredictionWeights, RefMarking, RefModification, Weight};
use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, InspectReport, SyntaxValue, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
    inspect_rbsp,
};

use crate::{
    errors::{H264CodecError, H264CodecResult},
    nalu_header::NaluHeader,
    nalu_type::NALUType,
    pps::SliceGroupMapTypeRelated,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};

fn invalid(message: impl Into<String>) -> H264CodecError {
    H264CodecError::SyntaxError(message.into())
}

// Return the first malformed start-code emulation sequence. Only inspect
// parameter sets or the bounded header prefix, never scan the coded picture.
pub(crate) fn invalid_escape(body: &[u8]) -> Option<usize> {
    let mut zeros = 0;
    for (i, &v) in body.iter().enumerate() {
        if zeros == 2 && (v < 3 || (v == 3 && body.get(i + 1).is_none_or(|&next| next > 3))) {
            return Some(i);
        }
        zeros = if v == 0 { zeros + 1 } else { 0 };
    }
    None
}

fn invalid_header_escape(body: &[u8], end: usize) -> Option<usize> {
    // One byte of lookahead validates an EPB at the end of the prefix.
    invalid_escape(&body[..body.len().min(end + 1)]).filter(|&at| at < end)
}

impl AvcParameterSets {
    /// Parse the header of one complete type 1 or 5 NAL (no framing) and
    /// borrow its SPS from this snapshot. Never trace or scan the slice data.
    pub fn parse_slice(&self, nal: &[u8]) -> H264CodecResult<(SliceHeader, &Sps)> {
        let (&byte, body) = nal
            .split_first()
            .ok_or_else(|| invalid("empty slice NAL"))?;
        let header = NaluHeader::try_from(byte)?;
        let mut c = OwnedRbspBitReader::new(body);
        let parsed = SliceHeader::read(&mut c, header, Some(self));
        let end = c.wire_pos(0).to_wire_bits().div_ceil(8) as usize;
        if let Some(at) = invalid_header_escape(body, end) {
            return Err(invalid(format!("invalid H.264 EBSP escape at byte {at}")));
        }
        parsed
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
pub enum SliceType {
    P,
    B,
    I,
    SP,
    SI,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "slice_header")]
#[wire_scope(poc)]
#[wire_transient(num_ref_idx_active_override_flag)]
#[wire_transient(num_ref_idx_l0_active_minus1)]
#[wire_transient(num_ref_idx_l1_active_minus1)]
#[wire_scope(ref_pic_list_modification)]
#[wire_transient(ref_pic_list_modification_flag_l0)]
#[wire_transient(ref_pic_list_modification_flag_l1)]
#[wire_scope(list0)]
#[wire_scope(list1)]
#[wire_transient(modification_of_pic_nums_idc)]
#[wire_transient(abs_diff_pic_num_minus1)]
#[wire_transient(long_term_pic_num)]
#[wire_scope(pred_weight_table)]
#[wire_transient(luma_log2_weight_denom)]
#[wire_transient(chroma_log2_weight_denom)]
#[wire_transient(luma_weight_l0_flag)]
#[wire_transient(luma_weight_l0)]
#[wire_transient(luma_offset_l0)]
#[wire_transient(chroma_weight_l0_flag)]
#[wire_scope(chroma)]
#[wire_transient(chroma_weight_l0)]
#[wire_transient(chroma_offset_l0)]
#[wire_transient(luma_weight_l1_flag)]
#[wire_transient(luma_weight_l1)]
#[wire_transient(luma_offset_l1)]
#[wire_transient(chroma_weight_l1_flag)]
#[wire_transient(chroma_weight_l1)]
#[wire_transient(chroma_offset_l1)]
#[wire_scope(dec_ref_pic_marking)]
#[wire_transient(long_term_reference_flag)]
#[wire_transient(adaptive_ref_pic_marking_mode_flag)]
#[wire_scope(operation)]
#[wire_transient(memory_management_control_operation)]
#[wire_transient(difference_of_pic_nums_minus1)]
#[wire_transient(long_term_frame_idx)]
#[wire_transient(max_long_term_frame_idx_plus1)]
#[wire_computed(slice_qp_y)]
#[wire_transient(sp_for_switch_flag)]
#[wire_transient(slice_qs_delta)]
pub struct SliceHeader {
    #[wire(skip)]
    pub nal_ref_idc: u8,
    pub first_mb_in_slice: u64,
    pub slice_type: SliceType,
    pub pic_parameter_set_id: u8,
    /// Present only for separately coded 4:4:4 components.
    pub colour_plane_id: Option<u8>,
    pub frame_num: u16,
    pub field_pic_flag: Option<bool>,
    pub bottom_field_flag: Option<bool>,
    pub idr_pic_id: Option<u16>,
    pub pic_order_cnt_lsb: Option<u16>,
    pub delta_pic_order_cnt_bottom: i64,
    pub delta_pic_order_cnt: [i64; 2],
    pub redundant_pic_cnt: u8,
    pub direct_spatial_mv_pred_flag: Option<bool>,
    #[wire(skip)]
    bottom_field_pic_order_in_frame_present_flag: bool,
    /// Actual L0 / L1 counts, including PPS defaults. Unused lists are empty.
    #[wire(skip)]
    pub active_refs: [u8; 2],
    #[wire(skip)]
    pub modifications: [Vec<RefModification>; 2],
    #[wire(skip)]
    pub marking: RefMarking,
    #[wire(skip)]
    pub prediction_weights: Option<PredictionWeights>,
    pub no_output_of_prior_pics_flag: Option<bool>,
    pub cabac_init_idc: Option<u8>,
    pub slice_qp_delta: i64,
    pub disable_deblocking_filter_idc: Option<u8>,
    pub slice_alpha_c0_offset_div2: Option<i64>,
    pub slice_beta_offset_div2: Option<i64>,
    pub slice_group_change_cycle: Option<u64>,
}

fn ue(c: &mut impl BitCursor, field: FieldSpec, max: u64) -> H264CodecResult<u64> {
    c.try_map_ue(field, |v| {
        if v <= max {
            Ok(v)
        } else {
            Err(invalid(format!(
                "{} exceeds {max}",
                field.descriptor().name
            )))
        }
    })
}

fn se(c: &mut impl BitCursor, field: FieldSpec, min: i64, max: i64) -> H264CodecResult<i64> {
    c.try_map_se(field, |v| {
        if (min..=max).contains(&v) {
            Ok(v)
        } else {
            Err(invalid(format!(
                "{} outside {min}..={max}",
                field.descriptor().name
            )))
        }
    })
}

impl SliceHeader {
    /// H.264 §7.4.1.2.4. Compare consecutive primary VCL units using the
    /// signalled frame number before MMCO 5. Slice order and type may vary.
    pub fn same_picture(&self, other: &Self) -> bool {
        self.frame_num == other.frame_num
            // A redundant coded picture may use a different compatible PPS.
            && self.redundant_pic_cnt <= other.redundant_pic_cnt
            && self.bottom_field_pic_order_in_frame_present_flag == other.bottom_field_pic_order_in_frame_present_flag
            && (self.pic_parameter_set_id == other.pic_parameter_set_id
                || self.redundant_pic_cnt < other.redundant_pic_cnt)
            && self.field_pic_flag.unwrap_or(false) == other.field_pic_flag.unwrap_or(false)
            && self.bottom_field_flag == other.bottom_field_flag
            && (self.nal_ref_idc == 0) == (other.nal_ref_idc == 0)
            && self.pic_order_cnt_lsb == other.pic_order_cnt_lsb
            && self.delta_pic_order_cnt_bottom == other.delta_pic_order_cnt_bottom
            && self.delta_pic_order_cnt == other.delta_pic_order_cnt
            && self.idr_pic_id == other.idr_pic_id
    }

    /// §3.35–37. This predicate only joins two successive access units
    /// for presentation. Slices from different fields are never one picture.
    pub fn complementary_field(&self, other: &Self) -> bool {
        self.field_pic_flag == Some(true)
            && other.field_pic_flag == Some(true)
            && matches!((self.bottom_field_flag,other.bottom_field_flag),(Some(a),Some(b)) if a!=b)
            && self.frame_num == other.frame_num
            && (self.nal_ref_idc != 0) == (other.nal_ref_idc != 0)
            && other.idr_pic_id.is_none()
            && !matches!(&other.marking,RefMarking::Adaptive(ops) if ops.contains(&Mmco::Reset))
    }

    pub fn inspect_ebsp(
        header: NaluHeader,
        body: &[u8],
        sets: Option<&AvcParameterSets>,
    ) -> InspectReport<Self, H264CodecError> {
        let parse = |data: &[u8]| {
            inspect_rbsp(Self::SCHEMA.root, data, |c| {
                Self::read(c, header, sets).map(|(slice, _)| slice)
            })
        };
        let report = parse(body);
        let end = report.tree.root().map_or(0, |n| n.span.byte_range().end);
        // The RBSP cursor accepts any 00 00 03 prefix. If the escape is
        // malformed, keep only the fields preceding it, not shifted values.
        if let Some(at) = invalid_header_escape(body, end) {
            let mut partial = parse(&body[..at]);
            let error = invalid(format!("invalid H.264 EBSP escape at byte {at}"));
            if let Some(diag) = partial.tree.diagnostics.last_mut() {
                diag.message = error.to_string();
            }
            partial.parsed = Err(error);
            return partial;
        }
        report
    }

    pub(crate) fn read<'a>(
        c: &mut impl BitCursor,
        header: NaluHeader,
        sets: Option<&'a AvcParameterSets>,
    ) -> H264CodecResult<(Self, &'a Sps)> {
        use SliceType::*;
        let idr = match header.nal_unit_type {
            NALUType::IDRSlice => true,
            NALUType::NonIDRSlice => false,
            _ => return Err(invalid("expected a type 1 or 5 H.264 slice")),
        };
        let f = &Self::F;
        let first_mb_in_slice = ue(c, f.first_mb_in_slice, u32::MAX.into())?;
        let slice_type = c.try_map_ue(f.slice_type, |v| match v {
            0 | 5 => Ok(P),
            1 | 6 => Ok(B),
            2 | 7 => Ok(I),
            3 | 8 => Ok(SP),
            4 | 9 => Ok(SI),
            _ => Err(invalid("slice_type outside 0..=9")),
        })?;
        let pic_parameter_set_id = ue(c, f.pic_parameter_set_id, 255)? as u8;
        let (_, p) = sets
            .and_then(|s| s.pictures.get(&pic_parameter_set_id))
            .ok_or(H264CodecError::MissingPps {
                id: pic_parameter_set_id,
            })?;
        let (_, s) = sets
            .and_then(|sets| sets.sequences.get(&p.seq_parameter_set_id))
            .ok_or(H264CodecError::MissingSps {
                id: p.seq_parameter_set_id,
            })?;
        if idr && (header.nal_ref_idc == 0 || !matches!(slice_type, I | SI)) {
            return Err(invalid("invalid IDR reference or slice type"));
        }
        let separate_planes = s.separate_colour_planes();
        let colour_plane_id = if separate_planes {
            Some(c.try_map_bits(f.colour_plane_id, 2, |v| {
                if v <= 2 {
                    Ok(v as u8)
                } else {
                    Err(invalid("reserved colour_plane_id"))
                }
            })?)
        } else {
            None
        };
        let frame_num = c.u16_bits(f.frame_num, s.log2_max_frame_num_minus4 as u32 + 4)?;
        let field_pic_flag = (!s.frame_mbs_only())
            .then(|| c.bit(f.field_pic_flag))
            .transpose()?;
        let field = field_pic_flag == Some(true);
        let bottom_field_flag = field.then(|| c.bit(f.bottom_field_flag)).transpose()?;
        let idr_pic_id = if idr {
            Some(ue(c, f.idr_pic_id, 65535)? as u16)
        } else {
            None
        };
        let bottom = p.bottom_field_pic_order_in_frame_present_flag && !field;
        let mut pic_order_cnt_lsb = None;
        let mut delta_pic_order_cnt_bottom = 0;
        let mut delta_pic_order_cnt = [0; 2];
        const POC_LIMIT: i64 = i32::MAX as i64;
        if s.pic_order_cnt_type == 0
            && let Some(width) = s.log2_max_pic_order_cnt_lsb_minus4
        {
            pic_order_cnt_lsb = Some(c.u16_bits(f.pic_order_cnt_lsb, width as u32 + 4)?);
            if bottom {
                delta_pic_order_cnt_bottom =
                    se(c, f.delta_pic_order_cnt_bottom, -POC_LIMIT, POC_LIMIT)?;
            }
        } else if s.pic_order_cnt_type == 1
            && s.pic_order_cnt_type_1
                .as_ref()
                .is_some_and(|p| !p.delta_pic_order_always_zero_flag)
        {
            for i in 0..=u32::from(bottom) {
                delta_pic_order_cnt[i as usize] = c.scope_indexed(f.poc, i, |c| {
                    se(c, f.delta_pic_order_cnt, -POC_LIMIT, POC_LIMIT)
                })?;
            }
        }
        let redundant_pic_cnt = if p.redundant_pic_cnt_present_flag {
            ue(c, f.redundant_pic_cnt, 127)? as u8
        } else {
            0
        };
        let direct_spatial_mv_pred_flag = (slice_type == B)
            .then(|| c.bit(f.direct_spatial_mv_pred_flag))
            .transpose()?;
        let mut prediction_weights = None;
        let limits = RefLimits::new(s, field);
        let mut active_refs = [0; 2];
        let mut modifications = [Vec::new(), Vec::new()];
        if matches!(slice_type, P | SP | B) {
            let lists = &mut active_refs[..if slice_type == B { 2 } else { 1 }];
            let override_counts = c.bit(f.num_ref_idx_active_override_flag)?;
            let max = if field { 31 } else { 15 };
            let defaults = [
                (
                    f.num_ref_idx_l0_active_minus1,
                    p.num_ref_idx_10_default_active_minus1,
                ),
                (
                    f.num_ref_idx_l1_active_minus1,
                    p.num_ref_idx_11_default_active_minus1,
                ),
            ];
            for (count, (name, default)) in lists.iter_mut().zip(defaults) {
                *count = if override_counts {
                    ue(c, name, max)? as u8 + 1
                } else if u64::from(default) <= max {
                    default + 1
                } else {
                    return Err(invalid("invalid default reference count for frame slice"));
                };
            }
            modifications = c.scope(f.ref_pic_list_modification, |c| {
                Self::modifications(c, lists, &limits)
            })?;
            if (p.weighted_pred_flag && matches!(slice_type, P | SP))
                || (p.weighted_bipred_idc == 1 && slice_type == B)
            {
                let chroma = !separate_planes
                    && s.get_chroma_format_idc() != Some(ChromaFormatIdc::Monochrome);
                prediction_weights =
                    Some(c.scope(f.pred_weight_table, |c| Self::weights(c, lists, chroma))?);
            }
        }
        let (marking, no_output_of_prior_pics_flag) = if header.nal_ref_idc != 0 {
            c.scope(f.dec_ref_pic_marking, |c| -> H264CodecResult<_> {
                if idr {
                    let discard = c.bit(f.no_output_of_prior_pics_flag)?;
                    let long_term = c.bit(f.long_term_reference_flag)?;
                    Ok((RefMarking::Idr { long_term }, Some(discard)))
                } else {
                    Ok((Self::non_idr_marking(c, &limits)?, None))
                }
            })?
        } else {
            (RefMarking::None, None)
        };
        if let Some(width) = s.log2_max_pic_order_cnt_lsb_minus4
            && s.pic_order_cnt_type == 0
            && matches!(&marking, RefMarking::Adaptive(ops) if ops.contains(&Mmco::Reset))
            && delta_pic_order_cnt_bottom < 1 - (1i64 << (width + 4))
        {
            return Err(invalid("delta_pic_order_cnt_bottom too small for MMCO 5"));
        }
        let cabac_init_idc = if p.entropy_coding_mode_flag && !matches!(slice_type, I | SI) {
            Some(ue(c, f.cabac_init_idc, 2)? as u8)
        } else {
            None
        };
        let base_qp = 26 + i64::from(p.pic_init_qp_minus26);
        let min_qp = -6 * s.get_bit_depth_luma_minus8().unwrap_or(0) as i64;
        let slice_qp_delta = se(c, f.slice_qp_delta, min_qp - base_qp, 51 - base_qp)?;
        c.computed(f.slice_qp_y, || {
            (SyntaxValue::Int(base_qp + slice_qp_delta), None)
        });
        if matches!(slice_type, SP | SI) {
            if slice_type == SP {
                c.bit(f.sp_for_switch_flag)?;
            }
            let base_qs = 26 + i64::from(p.pic_init_qs_minus26);
            se(c, f.slice_qs_delta, -base_qs, 51 - base_qs)?;
        }
        let mut disable_deblocking_filter_idc = None;
        let mut slice_alpha_c0_offset_div2 = None;
        let mut slice_beta_offset_div2 = None;
        if p.deblocking_filter_control_present_flag {
            let mode = ue(c, f.disable_deblocking_filter_idc, 2)? as u8;
            disable_deblocking_filter_idc = Some(mode);
            if mode != 1 {
                slice_alpha_c0_offset_div2 = Some(se(c, f.slice_alpha_c0_offset_div2, -6, 6)?);
                slice_beta_offset_div2 = Some(se(c, f.slice_beta_offset_div2, -6, 6)?);
            }
        }
        let slice_group_change_cycle = if let Some(groups) = &p.num_slice_groups_minus1_positive
            && let SliceGroupMapTypeRelated::Type345(changes) = &groups.slice_group_map_type_related
        {
            let size = (s.pic_width_in_mbs_minus1 + 1) * (s.pic_height_in_map_units_minus1 + 1);
            if changes.slice_group_change_rate_minus1 >= size {
                return Err(invalid("invalid slice group change rate"));
            }
            let max = size.div_ceil(changes.slice_group_change_rate_minus1 + 1);
            Some(c.try_map_bits(
                f.slice_group_change_cycle,
                u64::BITS - max.leading_zeros(),
                |v| {
                    if v <= max {
                        Ok(v)
                    } else {
                        Err(invalid("invalid slice group change cycle"))
                    }
                },
            )?)
        } else {
            None
        };
        let slice = Self {
            slice_group_change_cycle,
            nal_ref_idc: header.nal_ref_idc,
            first_mb_in_slice,
            slice_type,
            pic_parameter_set_id,
            colour_plane_id,
            frame_num,
            field_pic_flag,
            bottom_field_flag,
            idr_pic_id,
            pic_order_cnt_lsb,
            delta_pic_order_cnt_bottom,
            delta_pic_order_cnt,
            redundant_pic_cnt,
            bottom_field_pic_order_in_frame_present_flag: p
                .bottom_field_pic_order_in_frame_present_flag,
            active_refs,
            modifications,
            marking,
            prediction_weights,
            direct_spatial_mv_pred_flag,
            no_output_of_prior_pics_flag,
            cabac_init_idc,
            slice_qp_delta,
            disable_deblocking_filter_idc,
            slice_alpha_c0_offset_div2,
            slice_beta_offset_div2,
        };
        Ok((slice, s))
    }
}
