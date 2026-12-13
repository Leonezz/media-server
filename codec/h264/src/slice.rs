//! H.264 §§7.3.3 and 7.4.3. Parse only the header of a type 1 or type 5
//! slice. The remainder may start part-way through a byte and belongs to the
//! entropy decoder, so the traced scope ends exactly at the final header bit.

use std::{collections::BTreeMap, sync::Arc};

use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCursor, BitEncode, BitRead, BitWrite, FieldSpec, InspectLabel, InspectReport, MsbBitWriter,
    SyntaxValue, WireDecode, WireInspectWith, WireSchema,
    inspect::{OwnedRbspBitReader, TracedBitSource},
    inspect_rbsp,
};

use crate::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    errors::{H264CodecError, H264CodecResult},
    nalu::NalUnit,
    nalu_header::NaluHeader,
    nalu_type::NALUType,
    pps::{Pps, SliceGroupMapTypeRelated},
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};

fn invalid(message: impl Into<String>) -> H264CodecError {
    H264CodecError::SyntaxError(message.into())
}

/// Each snapshot shares both maps and all unchanged sets. Keep the small EBSP
/// separately, rather than pinning a whole capture through a Bytes subslice.
#[derive(Clone, Debug, Default)]
pub struct ParameterSets {
    sequences: Arc<BTreeMap<u8, (Bytes, Arc<Sps>)>>,
    pictures: Arc<BTreeMap<u8, (Bytes, Arc<Pps>)>>,
}

pub(crate) fn pps_sps_id(body: &[u8]) -> Option<u8> {
    let mut c = OwnedRbspBitReader::new(body);
    u8::try_from(c.read_ue().ok()?).ok()?;
    u8::try_from(c.read_ue().ok()?).ok().filter(|id| *id <= 31)
}

fn encoded<T: BitEncode>(value: &T) -> Option<Bytes> {
    let mut writer = MsbBitWriter::with_capacity(32);
    value.encode_bits(&mut writer).ok()?;
    writer.write_rbsp_trailing_bits();
    Some(writer.into_ebsp_bytes())
}

fn valid_sps(s: &Sps) -> bool {
    s.seq_parameter_set_id <= 31
        && s.log2_max_frame_num_minus4 <= 12
        && s.get_bit_depth_luma_minus8().unwrap_or(0) <= 6
        && s.get_bit_depth_chroma_minus8().unwrap_or(0) <= 6
        && s.pic_width_in_mbs_minus1 < 139264
        && s.pic_height_in_map_units_minus1 < 139264
        && s.get_video_width() != 0
        && s.get_video_height() != 0
        && match s.pic_order_cnt_type {
            0 => s.log2_max_pic_order_cnt_lsb_minus4.is_some_and(|n| n <= 12),
            1 => s.pic_order_cnt_type_1.is_some(),
            2 => true,
            _ => false,
        }
}

fn valid_pps(p: &Pps, s: &Sps) -> bool {
    let qp_offset = 6 * s.get_bit_depth_luma_minus8().unwrap_or(0) as i64;
    p.num_ref_idx_10_default_active_minus1 <= 31
        && p.num_ref_idx_11_default_active_minus1 <= 31
        && p.weighted_bipred_idc <= 2
        && p.num_slice_groups_minus1 <= 7
        && (-26 - qp_offset..=25).contains(&i64::from(p.pic_init_qp_minus26))
        && (-26..=25).contains(&p.pic_init_qs_minus26)
        && (-12..=12).contains(&p.chroma_qp_index_offset)
}

fn complete(c: &mut impl BitRead) -> bool {
    if !matches!(c.read_bit(), Ok(true)) || c.has_bits(8) {
        return false;
    }
    while c.has_bits(1) {
        if !matches!(c.read_bit(), Ok(false)) {
            return false;
        }
    }
    true
}

// Return the first malformed start-code emulation sequence. Only inspect
// parameter sets or the bounded header prefix, never scan the coded picture.
fn invalid_escape(body: &[u8]) -> Option<usize> {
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

impl ParameterSets {
    /// Replay the entire active configuration in dependency order. Each map
    /// is keyed by parameter-set ID, including IDs unused by the first slice.
    pub fn annex_b(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (body, _) in self.sequences.values() {
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x67]);
            bytes.extend_from_slice(body);
        }
        for (body, _) in self.pictures.values() {
            bytes.extend_from_slice(&[0, 0, 0, 1, 0x68]);
            bytes.extend_from_slice(body);
        }
        bytes
    }

    pub(crate) fn sequences(&self) -> impl Iterator<Item = &Sps> {
        self.sequences.values().map(|(_, sps)| sps.as_ref())
    }

    pub fn from_avcc(avcc: &AvcDecoderConfigurationRecord) -> Self {
        let mut sets = Self::default();
        for entry in &avcc.sequence_parameter_sets {
            let s = &entry.parameter_set;
            if valid_sps(s)
                && let Some(body) = encoded(s)
            {
                Arc::make_mut(&mut sets.sequences)
                    .insert(s.seq_parameter_set_id, (body, Arc::new(s.clone())));
            }
        }
        for entry in &avcc.picture_parameter_sets {
            let p = &entry.parameter_set;
            if let Some((_, s)) = sets.sequences.get(&p.seq_parameter_set_id)
                && valid_pps(p, s)
                && let Some(body) = encoded(p)
            {
                Arc::make_mut(&mut sets.pictures)
                    .insert(p.pic_parameter_set_id, (body, Arc::new(p.clone())));
            }
        }
        sets
    }

    /// Inspect a PPS EBSP using the chroma format of its referenced SPS.
    pub fn inspect_pps(&self, body: Bytes) -> InspectReport<Pps, H264CodecError> {
        let chroma = self.pps_chroma(&body);
        Pps::inspect_bytes_with(body, chroma)
    }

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

    /// EBSP payloads active at a particular slice. Reusing an ID later must
    /// not change the SPS or PPS used to decode this picture.
    #[cfg(feature = "reconstruct")]
    pub(crate) fn decoder_ebsp(&self, pps_id: u8) -> Option<(&[u8], &[u8])> {
        let (pps, picture) = self.pictures.get(&pps_id)?;
        let (sps, _) = self.sequences.get(&picture.seq_parameter_set_id)?;
        Some((sps, pps))
    }

    /// Look up the SPS referenced by a PPS EBSP, excluding its NAL header.
    pub(crate) fn pps_chroma(&self, body: &[u8]) -> Option<ChromaFormatIdc> {
        let (_, s) = self.sequences.get(&pps_sps_id(body)?)?;
        Some(
            s.get_chroma_format_idc()
                .unwrap_or(ChromaFormatIdc::Chroma420),
        )
    }

    /// Observe one complete NAL including its one-byte header. No Annex B
    /// start code or AVCC length prefix is expected.
    pub fn observe_bytes(&mut self, raw: Bytes) -> bool {
        if !matches!(
            raw.first().map(|&b| NALUType::from_header_byte(b)),
            Some(NALUType::SPS | NALUType::PPS)
        ) {
            return false;
        }
        NalUnit::decode_from_bytes(raw).is_ok_and(|n| self.observe(&n))
    }

    pub(crate) fn observe(&mut self, n: &NalUnit) -> bool {
        if n.header.nal_ref_idc == 0
            || n.body.len() > u16::MAX as usize
            || invalid_escape(&n.body).is_some()
        {
            return false;
        }
        let mut c = OwnedRbspBitReader::new(n.body.as_ref());
        match n.header.nal_unit_type {
            NALUType::SPS => {
                let Ok(s) = Sps::decode_bits_cursor(&mut c) else {
                    return false;
                };
                if !valid_sps(&s) || !complete(&mut c) {
                    return false;
                }
                let id = s.seq_parameter_set_id;
                if let Some((bytes, previous)) = self.sequences.get(&id) {
                    if bytes == &n.body {
                        return false;
                    }
                    if previous.get_chroma_format_idc() != s.get_chroma_format_idc() {
                        Arc::make_mut(&mut self.pictures)
                            .retain(|_, (_, p)| p.seq_parameter_set_id != id);
                    }
                }
                Arc::make_mut(&mut self.sequences)
                    .insert(id, (Bytes::copy_from_slice(&n.body), Arc::new(s)));
            }
            NALUType::PPS => {
                let Some(chroma) = self.pps_chroma(&n.body) else {
                    return false;
                };
                let Ok(p) = Pps::decode_bits_with_cursor(chroma, &mut c) else {
                    return false;
                };
                let id = p.pic_parameter_set_id;
                if !complete(&mut c)
                    || !self
                        .sequences
                        .get(&p.seq_parameter_set_id)
                        .is_some_and(|(_, s)| valid_pps(&p, s))
                    || self
                        .pictures
                        .get(&id)
                        .is_some_and(|(body, _)| body == &n.body)
                {
                    return false;
                }
                Arc::make_mut(&mut self.pictures)
                    .insert(id, (Bytes::copy_from_slice(&n.body), Arc::new(p)));
            }
            _ => return false,
        }
        true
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

/// Reference list modifications in bitstream order. Differences include
/// the implicit +1, while the syntax tree retains the coded minus-one value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefModification {
    Subtract(u64),
    Add(u64),
    LongTerm(u64),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefMarking {
    None,
    Idr { long_term: bool },
    Sliding,
    Adaptive(Vec<Mmco>),
}

/// Memory management control operations. Omit the terminating operation 0.
/// Short-term differences include the implicit +1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mmco {
    ForgetShort(u64),
    ForgetLong(u64),
    AssignLong { difference: u64, index: u64 },
    SetMaxLongPlusOne(u64),
    Reset,
    MarkLong(u64),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "slice_header")]
#[wire_transient(colour_plane_id)]
#[wire_scope(poc)]
#[wire_transient(direct_spatial_mv_pred_flag)]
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
#[wire_transient(no_output_of_prior_pics_flag)]
#[wire_transient(long_term_reference_flag)]
#[wire_transient(adaptive_ref_pic_marking_mode_flag)]
#[wire_scope(operation)]
#[wire_transient(memory_management_control_operation)]
#[wire_transient(difference_of_pic_nums_minus1)]
#[wire_transient(long_term_frame_idx)]
#[wire_transient(max_long_term_frame_idx_plus1)]
#[wire_transient(cabac_init_idc)]
#[wire_computed(slice_qp_y)]
#[wire_transient(sp_for_switch_flag)]
#[wire_transient(slice_qs_delta)]
#[wire_transient(slice_group_change_cycle)]
pub struct SliceHeader {
    #[wire(skip)]
    pub nal_ref_idc: u8,
    pub first_mb_in_slice: u64,
    pub slice_type: SliceType,
    pub pic_parameter_set_id: u8,
    pub frame_num: u16,
    pub field_pic_flag: Option<bool>,
    pub bottom_field_flag: Option<bool>,
    pub idr_pic_id: Option<u16>,
    pub pic_order_cnt_lsb: Option<u16>,
    pub delta_pic_order_cnt_bottom: i64,
    pub delta_pic_order_cnt: [i64; 2],
    pub redundant_pic_cnt: u8,
    #[wire(skip)]
    bottom_field_pic_order_in_frame_present_flag: bool,
    /// Actual L0 / L1 counts, including PPS defaults. Unused lists are empty.
    #[wire(skip)]
    pub active_refs: [u8; 2],
    #[wire(skip)]
    pub modifications: [Vec<RefModification>; 2],
    #[wire(skip)]
    pub marking: RefMarking,
    pub slice_qp_delta: i64,
    pub disable_deblocking_filter_idc: Option<u8>,
    pub slice_alpha_c0_offset_div2: Option<i64>,
    pub slice_beta_offset_div2: Option<i64>,
}

/// Syntax bounds. Resolving the signalled indices against live pictures and
/// MaxLongTermFrameIdx requires the DPB at this point in decoding order.
struct RefLimits {
    max_pic_num: u64,
    long_term_frames: u64,
    long_term_pics: u64,
}

impl RefLimits {
    fn new(sps: &Sps, field: bool) -> Self {
        let per_frame = if field { 2 } else { 1 };
        let long_term_frames = sps.max_num_ref_frames.min(16);
        Self {
            max_pic_num: per_frame << (sps.log2_max_frame_num_minus4 + 4),
            long_term_frames,
            long_term_pics: long_term_frames * per_frame,
        }
    }
}

fn index(c: &mut impl BitCursor, field: FieldSpec, count: u64) -> H264CodecResult<u64> {
    c.try_map_ue(field, |v| {
        if v < count {
            Ok(v)
        } else {
            Err(invalid(format!(
                "{} outside 0..{count}",
                field.descriptor().name
            )))
        }
    })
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

    pub fn inspect_ebsp(
        header: NaluHeader,
        body: &[u8],
        sets: Option<&ParameterSets>,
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

    fn read<'a>(
        c: &mut impl BitCursor,
        header: NaluHeader,
        sets: Option<&'a ParameterSets>,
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
            .ok_or_else(|| {
                invalid(format!(
                    "missing H.264 PPS #{pic_parameter_set_id} for slice header"
                ))
            })?;
        let (_, s) = sets
            .and_then(|sets| sets.sequences.get(&p.seq_parameter_set_id))
            .ok_or_else(|| invalid(format!("missing H.264 SPS #{}", p.seq_parameter_set_id)))?;
        if idr && (header.nal_ref_idc == 0 || !matches!(slice_type, I | SI)) {
            return Err(invalid("invalid IDR reference or slice type"));
        }
        let separate_planes = s
            .profile_idc_related
            .as_ref()
            .and_then(|p| p.separate_colour_plane_flag)
            .unwrap_or(false);
        if separate_planes {
            c.try_map_bits(f.colour_plane_id, 2, |v| {
                if v <= 2 {
                    Ok(v)
                } else {
                    Err(invalid("reserved colour_plane_id"))
                }
            })?;
        }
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
        if slice_type == B {
            c.bit(f.direct_spatial_mv_pred_flag)?;
        }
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
                c.scope(f.pred_weight_table, |c| Self::weights(c, lists, chroma))?;
            }
        }
        let marking = if header.nal_ref_idc != 0 {
            c.scope(f.dec_ref_pic_marking, |c| Self::marking(c, idr, &limits))?
        } else {
            RefMarking::None
        };
        if let Some(width) = s.log2_max_pic_order_cnt_lsb_minus4
            && s.pic_order_cnt_type == 0
            && matches!(&marking, RefMarking::Adaptive(ops) if ops.contains(&Mmco::Reset))
            && delta_pic_order_cnt_bottom < 1 - (1i64 << (width + 4))
        {
            return Err(invalid("delta_pic_order_cnt_bottom too small for MMCO 5"));
        }
        if p.entropy_coding_mode_flag && !matches!(slice_type, I | SI) {
            ue(c, f.cabac_init_idc, 2)?;
        }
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
        if let Some(groups) = &p.num_slice_groups_minus1_positive
            && let SliceGroupMapTypeRelated::Type345(changes) = &groups.slice_group_map_type_related
        {
            let size = (s.pic_width_in_mbs_minus1 + 1) * (s.pic_height_in_map_units_minus1 + 1);
            if changes.slice_group_change_rate_minus1 >= size {
                return Err(invalid("invalid slice group change rate"));
            }
            let max = size.div_ceil(changes.slice_group_change_rate_minus1 + 1);
            c.try_map_bits(
                f.slice_group_change_cycle,
                u64::BITS - max.leading_zeros(),
                |v| {
                    if v <= max {
                        Ok(v)
                    } else {
                        Err(invalid("invalid slice group change cycle"))
                    }
                },
            )?;
        }
        let slice = Self {
            nal_ref_idc: header.nal_ref_idc,
            first_mb_in_slice,
            slice_type,
            pic_parameter_set_id,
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
            slice_qp_delta,
            disable_deblocking_filter_idc,
            slice_alpha_c0_offset_div2,
            slice_beta_offset_div2,
        };
        Ok((slice, s))
    }

    fn modifications(
        c: &mut impl BitCursor,
        refs: &[u8],
        limits: &RefLimits,
    ) -> H264CodecResult<[Vec<RefModification>; 2]> {
        let f = &Self::F;
        let mut changes = [Vec::new(), Vec::new()];
        for (list, &count) in refs.iter().enumerate() {
            let (flag, entry) = if list == 0 {
                (f.ref_pic_list_modification_flag_l0, f.list0)
            } else {
                (f.ref_pic_list_modification_flag_l1, f.list1)
            };
            if !c.bit(flag)? {
                continue;
            }
            for i in 0..=count {
                let change = c.scope_indexed(entry, i.into(), |c| -> H264CodecResult<_> {
                    let op = ue(c, f.modification_of_pic_nums_idc, 3)?;
                    if op == 3 {
                        return Ok(None);
                    }
                    if i == count {
                        return Err(invalid("too many reference list modifications"));
                    }
                    Ok(Some(if op == 2 {
                        RefModification::LongTerm(index(
                            c,
                            f.long_term_pic_num,
                            limits.long_term_pics,
                        )?)
                    } else {
                        let diff = index(c, f.abs_diff_pic_num_minus1, limits.max_pic_num)? + 1;
                        if op == 0 {
                            RefModification::Subtract(diff)
                        } else {
                            RefModification::Add(diff)
                        }
                    }))
                })?;
                let Some(change) = change else { break };
                changes[list].push(change);
            }
        }
        Ok(changes)
    }

    fn weights(c: &mut impl BitCursor, refs: &[u8], chroma: bool) -> H264CodecResult<()> {
        let f = &Self::F;
        ue(c, f.luma_log2_weight_denom, 7)?;
        if chroma {
            ue(c, f.chroma_log2_weight_denom, 7)?;
        }
        for (list, &count) in refs.iter().enumerate() {
            let (scope, luma_flag, lw, lo, chroma_flag, cw, co) = if list == 0 {
                (
                    f.list0,
                    f.luma_weight_l0_flag,
                    f.luma_weight_l0,
                    f.luma_offset_l0,
                    f.chroma_weight_l0_flag,
                    f.chroma_weight_l0,
                    f.chroma_offset_l0,
                )
            } else {
                (
                    f.list1,
                    f.luma_weight_l1_flag,
                    f.luma_weight_l1,
                    f.luma_offset_l1,
                    f.chroma_weight_l1_flag,
                    f.chroma_weight_l1,
                    f.chroma_offset_l1,
                )
            };
            for i in 0..count {
                c.scope_indexed(scope, i.into(), |c| -> H264CodecResult<()> {
                    if c.bit(luma_flag)? {
                        se(c, lw, -128, 127)?;
                        se(c, lo, -128, 127)?;
                    }
                    if chroma && c.bit(chroma_flag)? {
                        for j in 0..2 {
                            c.scope_indexed(f.chroma, j, |c| -> H264CodecResult<()> {
                                se(c, cw, -128, 127)?;
                                se(c, co, -128, 127)?;
                                Ok(())
                            })?;
                        }
                    }
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    fn marking(
        c: &mut impl BitCursor,
        idr: bool,
        limits: &RefLimits,
    ) -> H264CodecResult<RefMarking> {
        let f = &Self::F;
        if idr {
            c.bit(f.no_output_of_prior_pics_flag)?;
            return Ok(RefMarking::Idr {
                long_term: c.bit(f.long_term_reference_flag)?,
            });
        }
        if !c.bit(f.adaptive_ref_pic_marking_mode_flag)? {
            return Ok(RefMarking::Sliding);
        }
        let mut operations = Vec::new();
        // Bound malformed unterminated operation lists independently of NAL size.
        for i in 0..64 {
            let operation = c.scope_indexed(f.operation, i, |c| -> H264CodecResult<_> {
                let op = ue(c, f.memory_management_control_operation, 6)?;
                Ok(Some(match op {
                    0 => return Ok(None),
                    // Unlike a list modification, an MMCO must point to a
                    // preceding short-term PicNum strictly within one wrap.
                    1 => Mmco::ForgetShort(
                        index(c, f.difference_of_pic_nums_minus1, limits.max_pic_num - 1)? + 1,
                    ),
                    2 => Mmco::ForgetLong(index(c, f.long_term_pic_num, limits.long_term_pics)?),
                    3 => Mmco::AssignLong {
                        difference: index(
                            c,
                            f.difference_of_pic_nums_minus1,
                            limits.max_pic_num - 1,
                        )? + 1,
                        index: index(c, f.long_term_frame_idx, limits.long_term_frames)?,
                    },
                    4 => Mmco::SetMaxLongPlusOne(ue(
                        c,
                        f.max_long_term_frame_idx_plus1,
                        limits.long_term_frames,
                    )?),
                    5 => Mmco::Reset,
                    _ => Mmco::MarkLong(index(c, f.long_term_frame_idx, limits.long_term_frames)?),
                }))
            })?;
            let Some(operation) = operation else {
                return Ok(RefMarking::Adaptive(operations));
            };
            operations.push(operation);
        }
        Err(invalid("unterminated H.264 memory management operations"))
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, NodeStatus, WireEncode, WireInspect, WireInspectWith};

    use super::*;
    use crate::avcc::AvccNaluStream;

    const SPS: &[u8] = &[
        0x67, 0x64, 0, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 1, 0x10, 0, 0, 3, 0, 0x10, 0, 0,
        3, 3, 0xc0, 0xf1, 0x83, 0x19, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

    fn params() -> (Sps, Pps) {
        let mut s = Sps::try_from(&NalUnit::decode_from_slice(SPS).unwrap()).unwrap();
        let mut p = Pps::try_from((
            ChromaFormatIdc::Chroma420,
            &NalUnit::decode_from_slice(PPS).unwrap(),
        ))
        .unwrap();
        s.log2_max_frame_num_minus4 = 0;
        s.log2_max_pic_order_cnt_lsb_minus4 = Some(0);
        s.pic_order_cnt_type = 0;
        p.entropy_coding_mode_flag = true;
        p.pic_init_qp_minus26 = -3;
        p.num_ref_idx_10_default_active_minus1 = 0;
        p.num_ref_idx_11_default_active_minus1 = 0;
        p.weighted_pred_flag = false;
        p.weighted_bipred_idc = 1;
        p.deblocking_filter_control_present_flag = true;
        (s, p)
    }

    fn sets() -> ParameterSets {
        let (s, p) = params();
        ParameterSets::from_avcc(&AvcDecoderConfigurationRecord::from((&s, &p)))
    }

    fn coded(kind: u64) -> (Bytes, usize) {
        let mut w = MsbBitWriter::new();
        w.write_ue(0).unwrap();
        w.write_ue(kind).unwrap();
        w.write_ue(0).unwrap();
        w.write_bits(4, 0).unwrap();
        if kind == 7 {
            w.write_ue(3).unwrap();
        }
        w.write_bits(4, 5).unwrap();
        if kind == 1 {
            w.write_bit(true);
        }
        if kind < 2 {
            w.write_bit(false); // default reference counts
            w.write_bit(true);
            for op in [0, 1, 3] {
                w.write_ue(op).unwrap();
            } // modify L0 then stop
            if kind == 1 {
                w.write_bit(false); // no L1 modifications
                w.write_ue(0).unwrap();
                w.write_ue(0).unwrap();
                for _ in 0..2 {
                    w.write_bit(true);
                    w.write_se(1).unwrap();
                    w.write_se(-1).unwrap();
                    w.write_bit(false);
                }
            }
        }
        if kind == 7 {
            w.write_bits(2, 0).unwrap();
        } else if kind == 0 {
            w.write_bit(true);
            for op in [3, 0, 2, 0] {
                w.write_ue(op).unwrap();
            }
        }
        if kind < 2 {
            w.write_ue(2).unwrap();
        }
        w.write_se(-2).unwrap();
        w.write_ue(0).unwrap();
        w.write_se(1).unwrap();
        w.write_se(-3).unwrap();
        let end = w.bits_written();
        w.write_bits(16, 0xffff).unwrap(); // slice data is not part of the header
        let h = match kind {
            7 => 0x65,
            0 => 0x41,
            _ => 0x01,
        };
        (Bytes::from([&[h][..], &w.into_ebsp_bytes()].concat()), end)
    }

    #[test]
    fn idr_p_b_and_non_idr_i_stop_before_slice_data() {
        let sets = sets();
        for kind in [7, 0, 1, 2] {
            let (raw, bits) = coded(kind);
            let (slice, sps) = sets.parse_slice(&raw).unwrap();
            assert!(std::ptr::eq(sps, sets.sequences().next().unwrap()));
            let traced = SliceHeader::inspect_ebsp(
                NaluHeader::try_from(raw[0]).unwrap(),
                &raw[1..],
                Some(&sets),
            );
            assert_eq!(traced.parsed.unwrap(), slice);
            assert_eq!(slice.nal_ref_idc, raw[0] >> 5);
            assert_eq!(slice.active_refs, [u8::from(kind < 2), u8::from(kind == 1)]);
            assert_eq!(slice.delta_pic_order_cnt_bottom, 0);
            assert_eq!(slice.delta_pic_order_cnt, [0; 2]);
            assert_eq!(slice.bottom_field_flag, None);
            let report = NalUnit::inspect_bytes_with(raw, &sets);
            assert!(
                report.tree.diagnostics.is_empty(),
                "{kind}: {:?}",
                report.tree.diagnostics
            );
            let node = |path| report.tree.find_by_path(path).unwrap();
            assert_eq!(node("slice_header").span.effective_bits, bits as u32);
            assert_eq!(node("slice_qp_delta").value, SyntaxValue::Int(-2));
            assert_eq!(node("slice_qp_y").value, SyntaxValue::Int(21));
            assert_eq!(node("slice_beta_offset_div2").value, SyntaxValue::Int(-3));
            let field = node("frame_num");
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            match kind {
                7 => {
                    assert_eq!(node("idr_pic_id").value, SyntaxValue::UInt(3));
                    assert_eq!(slice.marking, RefMarking::Idr { long_term: false });
                }
                0 => {
                    assert_eq!(node("long_term_frame_idx").value, SyntaxValue::UInt(2));
                    assert_eq!(node("abs_diff_pic_num_minus1").value, SyntaxValue::UInt(1));
                    assert_eq!(slice.modifications[0], [RefModification::Subtract(2)]);
                    assert_eq!(
                        slice.marking,
                        RefMarking::Adaptive(vec![Mmco::AssignLong {
                            difference: 1,
                            index: 2,
                        }])
                    );
                }
                1 => assert_eq!(node("luma_offset_l1").value, SyntaxValue::Int(-1)),
                _ => assert!(report.tree.find_by_path("idr_pic_id").is_none()),
            }
        }
    }

    #[test]
    fn b_slice_retains_ordered_overrides_both_lists_and_mmco_operands() {
        let (mut s, mut p) = params();
        s.max_num_ref_frames = 4;
        p.weighted_bipred_idc = 0;
        p.bottom_field_pic_order_in_frame_present_flag = true;
        let sets = ParameterSets::from_avcc(&AvcDecoderConfigurationRecord::from((&s, &p)));
        let build = |difference: u64, operations: Option<&[u64]>| {
            let mut w = MsbBitWriter::new();
            for value in [0, 1, 0] {
                w.write_ue(value).unwrap();
            }
            w.write_bits(8, 0x65).unwrap(); // frame 6, POC LSB 5
            w.write_se(-2).unwrap();
            w.write_bit(true); // direct prediction
            w.write_bit(true); // override counts
            w.write_ue(1).unwrap();
            w.write_ue(0).unwrap();
            w.write_bit(true);
            for value in [1, difference, 2, 1, 3] {
                w.write_ue(value).unwrap();
            }
            w.write_bit(true);
            for value in [0, 2, 3] {
                w.write_ue(value).unwrap();
            }
            w.write_bit(operations.is_some());
            for &op in operations.unwrap_or_default() {
                w.write_ue(op).unwrap();
            }
            w.write_ue(1).unwrap(); // CABAC
            w.write_se(0).unwrap();
            w.write_ue(1).unwrap(); // no deblocking
            w.write_rbsp_trailing_bits();
            [&[0x41][..], &w.into_ebsp_bytes()].concat()
        };
        let nal = build(15, Some(&[4, 3, 1, 0, 2, 1, 3, 1, 1, 6, 2, 0]));
        let (slice, _) = sets.parse_slice(&nal).unwrap();
        assert_eq!(slice.active_refs, [2, 1]);
        assert_eq!(slice.delta_pic_order_cnt_bottom, -2);
        assert_eq!(
            slice.modifications[0],
            [RefModification::Add(16), RefModification::LongTerm(1)]
        );
        assert_eq!(slice.modifications[1], [RefModification::Subtract(3)]);
        assert_eq!(
            slice.marking,
            RefMarking::Adaptive(vec![
                Mmco::SetMaxLongPlusOne(3),
                Mmco::ForgetShort(1),
                Mmco::ForgetLong(1),
                Mmco::AssignLong {
                    difference: 2,
                    index: 1
                },
                Mmco::MarkLong(2),
            ])
        );
        assert_eq!(
            sets.parse_slice(&build(0, None)).unwrap().0.marking,
            RefMarking::Sliding
        );
        assert_eq!(
            sets.parse_slice(&build(0, Some(&[5, 0])))
                .unwrap()
                .0
                .marking,
            RefMarking::Adaptive(vec![Mmco::Reset])
        );
        assert!(sets.parse_slice(&build(16, None)).is_err());
        for ops in [
            [1, u64::MAX - 1, 0],
            [1, 15, 0],
            [2, 4, 0],
            [4, 5, 0],
            [6, 4, 0],
        ] {
            assert!(sets.parse_slice(&build(0, Some(&ops))).is_err());
        }
    }

    #[test]
    fn first_vcl_test_compares_picture_identity_not_macroblock_or_reference_priority() {
        let (mut s, mut p) = params();
        s.pic_order_cnt_type = 1;
        s.log2_max_pic_order_cnt_lsb_minus4 = None;
        s.pic_order_cnt_type_1 = Some(
            crate::sps::PicOrderCntType1::decode_bits_cursor(&mut OwnedRbspBitReader::new([0x70]))
                .unwrap(),
        );
        p.bottom_field_pic_order_in_frame_present_flag = true;
        let sets = ParameterSets::from_avcc(&AvcDecoderConfigurationRecord::from((&s, &p)));
        let mut w = MsbBitWriter::new();
        for value in [0, 2, 0] {
            w.write_ue(value).unwrap();
        }
        w.write_bits(4, 5).unwrap();
        w.write_se(-5).unwrap();
        w.write_se(4).unwrap();
        w.write_bit(false);
        w.write_se(0).unwrap();
        w.write_ue(1).unwrap();
        w.write_rbsp_trailing_bits();
        let nal = [&[0x41][..], &w.into_ebsp_bytes()].concat();
        let (slice, _) = sets.parse_slice(&nal).unwrap();
        assert_eq!(slice.delta_pic_order_cnt, [-5, 4]);
        let mut next = slice.clone();
        next.first_mb_in_slice = 7;
        next.nal_ref_idc = 1;
        next.slice_type = SliceType::P;
        assert!(slice.same_picture(&next));
        let changes: &[fn(&mut SliceHeader)] = &[
            |s| s.nal_ref_idc = 0,
            |s| s.frame_num += 1,
            |s| s.pic_parameter_set_id += 1,
            |s| s.field_pic_flag = Some(true),
            |s| s.delta_pic_order_cnt[0] += 1,
            |s| s.delta_pic_order_cnt[1] += 1,
            |s| s.idr_pic_id = Some(0),
        ];
        for change in changes {
            let mut changed = next.clone();
            change(&mut changed);
            assert!(!slice.same_picture(&changed));
        }
        let sets = self::sets();
        let (idr, _) = sets.parse_slice(&coded(7).0).unwrap();
        let mut changed = idr.clone();
        changed.idr_pic_id = Some(4);
        assert!(!idr.same_picture(&changed));
        changed = idr.clone();
        changed.pic_order_cnt_lsb = Some(6);
        assert!(!idr.same_picture(&changed));
        changed = idr.clone();
        changed.delta_pic_order_cnt_bottom = 1;
        assert!(!idr.same_picture(&changed));
        changed.field_pic_flag = Some(true);
        changed.bottom_field_flag = Some(true);
        let mut top = changed.clone();
        top.bottom_field_flag = Some(false);
        assert!(!top.same_picture(&changed));
    }

    #[test]
    fn fast_parser_rejects_invalid_prefixes_but_does_not_scan_slice_data() {
        let sets = sets();
        for bytes in [&[][..], SPS, PPS, &[0x81], &[0x65, 0x80], &[0x05, 0xff]] {
            assert!(sets.parse_slice(bytes).is_err());
        }
        let error = sets.parse_slice(&[0x41, 0, 0, 3, 8, 0xff]).unwrap_err();
        assert!(error.to_string().contains("EBSP"));
        let (nal, _) = coded(0);
        let with_tail = [nal.as_ref(), &[0, 0, 3, 8]].concat();
        assert_eq!(
            sets.parse_slice(&nal).unwrap().0,
            sets.parse_slice(&with_tail).unwrap().0
        );
    }

    #[test]
    fn missing_context_and_truncation_keep_readable_fields() {
        let (raw, _) = coded(7);
        let report = NalUnit::inspect_bytes(raw.clone());
        assert!(report.tree.find_by_path("pic_parameter_set_id").is_some());
        assert!(report.tree.find_by_path("frame_num").is_none());
        assert!(
            report.tree.diagnostics[0]
                .message
                .contains("missing H.264 PPS #0")
        );
        for len in 1..=3 {
            let report = NalUnit::inspect_bytes_with(raw.slice(..len), &sets());
            assert_eq!(
                report.tree.find_by_path("slice_header").unwrap().status,
                NodeStatus::Truncated
            );
            assert!(report.tree.diagnostics[0].span.byte_range().end <= len);
        }
    }

    #[test]
    fn decoder_configuration_replays_every_parameter_set_in_dependency_order() {
        let mut sets = ParameterSets::default();
        let (mut s, mut p) = params();
        s.seq_parameter_set_id = 1;
        p.seq_parameter_set_id = 1;
        p.pic_parameter_set_id = 9;
        let another_sps = NalUnit::from(&s).encode_to_bytes().unwrap();
        let another_pps = NalUnit::from(&p).encode_to_bytes().unwrap();
        assert!(sets.observe_bytes(another_sps.clone()));
        assert!(sets.observe_bytes(another_pps.clone()));
        assert!(sets.observe_bytes(Bytes::from_static(SPS)));
        assert!(sets.observe_bytes(Bytes::from_static(PPS)));
        let mut expected = Vec::new();
        for nal in [SPS, &another_sps, PPS, &another_pps] {
            expected.extend_from_slice(&[0, 0, 0, 1]);
            expected.extend_from_slice(nal);
        }
        assert_eq!(sets.annex_b(), expected);
    }

    #[test]
    fn invalid_crop_cannot_replace_an_active_sps() {
        let (mut s, _) = params();
        let mut sets = sets();
        let before = sets.annex_b();
        for (left, bottom) in [(0x7fff_ffff, 0), (0, 360)] {
            s.frame_cropping = Some(crate::sps::FrameCropping {
                frame_crop_left_offset: left,
                frame_crop_right_offset: 1,
                frame_crop_top_offset: 0,
                frame_crop_bottom_offset: bottom,
            });
            assert!(!valid_sps(&s));
            assert!(!sets.observe_bytes(NalUnit::from(&s).encode_to_bytes().unwrap()));
            assert_eq!(sets.annex_b(), before);
        }
        s.profile_idc_related.as_mut().unwrap().chroma_format_idc = ChromaFormatIdc::Chroma422;
        assert!(valid_sps(&s));
        assert_eq!(s.get_video_height(), 360);
    }

    #[test]
    fn context_is_id_scoped_complete_and_copy_on_write() {
        let mut sets = ParameterSets::default();
        assert!(!sets.observe_bytes(Bytes::from_static(PPS)));
        assert!(sets.observe_bytes(Bytes::from_static(SPS)));
        assert_eq!(sets.pps_chroma(&PPS[1..]), Some(ChromaFormatIdc::Chroma420));
        assert!(sets.observe_bytes(Bytes::from_static(PPS)));
        assert!(!sets.observe_bytes(Bytes::from_static(PPS)));
        assert!(!sets.observe_bytes(Bytes::from_static(SPS)));
        assert!(!sets.observe_bytes(Bytes::copy_from_slice(&SPS[..SPS.len() - 1])));
        assert!(!sets.observe_bytes(Bytes::copy_from_slice(&PPS[..PPS.len() - 1])));
        let before = sets.clone();
        let (s, mut p) = params();
        p.seq_parameter_set_id = 1;
        assert!(!sets.observe_bytes(NalUnit::from(&p).encode_to_bytes().unwrap()));
        assert!(sets.observe_bytes(NalUnit::from(&s).encode_to_bytes().unwrap()));
        assert!(!Arc::ptr_eq(&before.sequences, &sets.sequences));
        assert!(Arc::ptr_eq(&before.pictures, &sets.pictures));
    }

    #[test]
    fn avcc_only_applies_in_band_parameters_to_subsequent_nalus() {
        let (s, p) = params();
        let (raw, _) = coded(7);
        let mut sample = Vec::new();
        for nalu in [
            raw.clone(),
            NalUnit::from(&s).encode_to_bytes().unwrap(),
            NalUnit::from(&p).encode_to_bytes().unwrap(),
            raw,
        ] {
            sample.push(nalu.len() as u8);
            sample.extend_from_slice(&nalu);
        }
        let sets = ParameterSets::default();
        let report = AvccNaluStream::inspect_bytes_with(sample.into(), (1, &sets));
        assert!(report.parsed.is_ok());
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert!(
            report
                .tree
                .find_by_path("entry[0].nalu.slice_header.frame_num")
                .is_none()
        );
        assert!(
            report
                .tree
                .find_by_path("entry[3].nalu.slice_header.slice_qp_delta")
                .is_some()
        );
        assert!(sets.pictures.is_empty());
    }

    #[test]
    fn avcc_uses_the_referenced_sps_for_high_444_scaling_lists() {
        let (mut s, mut p) = params();
        s.seq_parameter_set_id = 1;
        let profile = s.profile_idc_related.as_mut().unwrap();
        profile.chroma_format_idc = ChromaFormatIdc::Chroma444;
        profile.separate_colour_plane_flag = Some(false);
        let sps = NalUnit::from(&s).encode_to_bytes().unwrap();
        p.seq_parameter_set_id = 1;
        p.more_data = None;
        let mut w = MsbBitWriter::new();
        p.encode_bits(&mut w).unwrap();
        w.write_bit(true); // transform_8x8_flag
        w.write_bit(true); // pic_scaling_matrix_present_flag
        w.write_bits(12, 0).unwrap();
        w.write_se(2).unwrap();
        w.write_rbsp_trailing_bits();
        let pps = [&[0x68][..], &w.into_ebsp_bytes()].concat();
        let missing = NalUnit::inspect_slice(&pps);
        assert!(
            missing.tree.diagnostics[0]
                .message
                .contains("missing SPS chroma")
        );
        assert!(
            missing
                .tree
                .find_by_path("second_chroma_qp_index_offset")
                .is_none()
        );
        let mut config = vec![1, 100, 0, 31, 0xff, 0xe2];
        for nal in [SPS, sps.as_ref()] {
            config.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            config.extend_from_slice(nal);
        }
        config.push(1);
        config.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        config.extend_from_slice(&pps);
        let report = AvcDecoderConfigurationRecord::inspect_slice(&config);
        assert_eq!(
            report
                .tree
                .find_by_path("second_chroma_qp_index_offset")
                .unwrap()
                .value,
            SyntaxValue::Int(2)
        );
        let record = report.parsed.unwrap();
        let decoded = &record.picture_parameter_sets[0].parameter_set;
        assert_eq!(
            decoded
                .more_data
                .as_ref()
                .unwrap()
                .second_chroma_qp_index_offset,
            2
        );
        let mut state = ParameterSets::from_avcc(&record);
        assert_eq!(
            state.pps_chroma(&pps[1..]),
            Some(ChromaFormatIdc::Chroma444)
        );
        assert!(!state.observe_bytes(pps.into()));
    }

    #[test]
    fn bad_or_missing_headers_do_not_change_plain_nal_decoding() {
        for raw in [&[][..], &[0x81], &[0xe5, 0x80]] {
            assert!(NalUnit::decode_from_slice(raw).is_err());
            assert!(NalUnit::inspect_slice_with(raw, &sets()).parsed.is_err());
        }
        let slice = [0x65, 0x80];
        assert_eq!(
            NalUnit::decode_from_slice(&slice).unwrap().body.as_ref(),
            &slice[1..]
        );
        let report = NalUnit::inspect_slice_with(&slice, &sets());
        assert_eq!(
            report.tree.find_by_path("slice_type").unwrap().status,
            NodeStatus::Truncated
        );
        let aud = NalUnit::inspect_slice(&[9, 0xf0]);
        assert_eq!(
            aud.tree
                .find_by_path("primary_pic_type")
                .unwrap()
                .span
                .start,
            BitPos::from_byte(1)
        );
        let sei = NalUnit::inspect_slice(&[
            6, 5, 16, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0x80,
        ]);
        assert_eq!(
            sei.tree.find_by_path("payload_type").unwrap().span.start,
            BitPos::from_byte(1)
        );
    }

    #[test]
    fn escaped_prefix_maps_back_to_physical_byte_and_rejects_bad_escape() {
        let mut w = MsbBitWriter::new();
        w.write_ue(1 << 22).unwrap();
        w.write_ue(2).unwrap();
        w.write_ue(0).unwrap();
        let ebsp = w.into_ebsp_bytes();
        let header = NaluHeader::try_from(0x41).unwrap();
        let report = SliceHeader::inspect_ebsp(header, &ebsp, None);
        assert!(matches!(
            report.tree.node_at_bit(BitPos::new(2, 0)),
            BitHit::EmulationPreventionByte { .. }
        ));
        assert_eq!(
            report.tree.find_by_path("slice_type").unwrap().value,
            SyntaxValue::UInt(2)
        );
        let bad = SliceHeader::inspect_ebsp(header, &[0, 0, 3, 8, 0xff], None);
        assert!(bad.tree.diagnostics[0].message.contains("EBSP"));
    }
}
