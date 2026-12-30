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
    BitCursor, FieldSpec, InspectLabel, InspectReport, InspectValues, RefRole, SyntaxValue,
    ValueInfo, ValueKey, ValueStatus, ValueTable, WireSchema,
    ebsp::invalid_escape,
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

fn invalid_header_escape(body: &[u8], end: usize) -> Option<usize> {
    // One byte of lookahead validates an EPB at the end of the prefix.
    invalid_escape(&body[..body.len().min(end + 1)]).filter(|&at| at < end)
}

impl AvcParameterSets {
    /// Parse the header of one complete type 1 or 5 NAL (no framing) and
    /// borrow its SPS from this snapshot. Never trace or scan the slice data.
    pub fn parse_slice(&self, nal: &[u8]) -> H264CodecResult<(SliceHeader, &Sps)> {
        self.slice_and_data(nal)
            .map(|(header, sps, _)| (header, sps))
    }

    /// Parse the header of one complete type 1 or 5 NAL (no framing) and return
    /// the physical byte offset immediately after the slice header (including
    /// the 1-byte NAL header and any emulation-prevention bytes inside the header).
    pub fn slice_and_data(&self, nal: &[u8]) -> H264CodecResult<(SliceHeader, &Sps, usize)> {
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
        let (parsed, sps) = parsed?;
        Ok((parsed, sps, 1 + end))
    }
}

// A normalized slice kind alone cannot select either of its two table rows.
// Keep the constraint alongside the kind until the header takes ownership.
struct SliceTypeCode {
    kind: SliceType,
    requires_uniform_type: bool,
}

impl InspectLabel for SliceTypeCode {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.kind.inspect_label()
    }

    fn value_info(&self) -> Option<&'static ValueInfo> {
        SliceType::TABLE.lookup(self.kind.code(self.requires_uniform_type).into())
    }
}

macro_rules! slice_types {
    ($($kind:ident = $single:literal | $uniform:literal, $description:literal;)+) => {
        /// Coding type shared by the two corresponding entries in Table 7-6.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
        pub enum SliceType {
            $(
                #[doc = $description]
                $kind,
            )+
        }

        impl SliceType {
            const fn code(self, requires_uniform_type: bool) -> u8 {
                match self {
                    $(Self::$kind => if requires_uniform_type { $uniform } else { $single },)+
                }
            }
        }

        impl TryFrom<u64> for SliceTypeCode {
            type Error = H264CodecError;

            fn try_from(code: u64) -> H264CodecResult<Self> {
                match code {
                    $($single | $uniform => Ok(Self {
                        kind: SliceType::$kind,
                        requires_uniform_type: code == $uniform,
                    }),)+
                    _ => Err(invalid("slice_type outside 0..=9")),
                }
            }
        }

        impl InspectValues for SliceType {
            const TABLE: &'static ValueTable = {
                static TABLE: ValueTable = ValueTable::new(
                    "h264.slice_type",
                    &[media_standards::H264_V15.reference(RefRole::ValueTable, Some("Table 7-6"))],
                    &[
                        $(slice_type_row($single, stringify!($kind), $description),)+
                        $(slice_type_row($uniform, stringify!($kind), concat!(
                            $description, " All other slices in the coded picture must have the same type."
                        )),)+
                    ],
                );
                &TABLE
            };
        }
    }
}

const fn slice_type_row(code: u64, label: &'static str, summary: &'static str) -> ValueInfo {
    ValueInfo {
        key: ValueKey::Exact(code),
        label,
        summary: Some(summary),
        status: ValueStatus::Assigned,
        refs: &[],
    }
}

slice_types! {
    P = 0 | 5, "Predictive slice.";
    B = 1 | 6, "Bi-predictive slice.";
    I = 2 | 7, "Intra slice.";
    SP = 3 | 8, "Switching predictive slice.";
    SI = 4 | 9, "Switching intra slice.";
}

wire_codec::value_table! {
    ColourPlaneId, "h264.colour_plane_id", media_standards::H264_V15, "7.4.3",
    [
        (Exact(0), Assigned, "Y", "Independently coded luma plane."),
        (Exact(1), Assigned, "Cb", "Independently coded blue-difference chroma plane."),
        (Exact(2), Assigned, "Cr", "Independently coded red-difference chroma plane."),
        (Exact(3), Forbidden, "Forbidden", "Only the three separate colour planes can be selected."),
    ]
}

wire_codec::value_table! {
    CabacInitIdc, "h264.cabac_init_idc", media_standards::H264_V15, "9.3.1.1",
    [
        (Exact(0), Assigned, "Initialization set 0", "Use the first set of inter-slice CABAC initialization parameters."),
        (Exact(1), Assigned, "Initialization set 1", "Use the second set of inter-slice CABAC initialization parameters."),
        (Exact(2), Assigned, "Initialization set 2", "Use the third set of inter-slice CABAC initialization parameters."),
    ]
}

// This schema covers the type 1 and 5 slice header in 7.3.3, not the
// scalable extension header with additional deblocking modes in Annex F.
wire_codec::value_table! {
    DeblockingMode, "h264.disable_deblocking_filter_idc", media_standards::H264_V15, "8.7",
    [
        (Exact(0), Assigned, "Enabled", "Apply the deblocking process including across slice boundaries."),
        (Exact(1), Assigned, "Disabled", "Disable deblocking for the slice."),
        (Exact(2), Assigned, "Within slice", "Exclude edges at slice boundaries from deblocking."),
    ]
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.3", semantics = "7.4.3")]
#[wire(name = "slice_header")]
#[wire_scope(
    poc,
    doc = "Type 1 picture order delta. Index 0 applies to a field or the top of a frame. Index 1 is optional for the bottom of a frame."
)]
#[wire_transient(
    num_ref_idx_active_override_flag,
    domain = Flag,
    doc = "When true, overrides the PPS default active reference picture list count(s) with slice-level values."
)]
#[wire_transient(
    num_ref_idx_l0_active_minus1,
    domain = Numeric,
    doc = "Maximum reference index (active count minus 1) for reference picture list 0 when overriding the PPS default."
)]
#[wire_transient(
    num_ref_idx_l1_active_minus1,
    domain = Numeric,
    doc = "Maximum reference index (active count minus 1) for reference picture list 1 in B slices when overriding the PPS default."
)]
#[wire_scope(
    ref_pic_list_modification,
    doc = "Reference picture list reordering flags and modification entries for list 0 and, in B slices, list 1."
)]
#[wire_transient(
    ref_pic_list_modification_flag_l0,
    domain = Flag,
    doc = "When true, reference picture list 0 modification entries follow."
)]
#[wire_transient(
    ref_pic_list_modification_flag_l1,
    domain = Flag,
    doc = "When true, reference picture list 1 modification entries follow in B slices."
)]
#[wire_scope(
    list0,
    doc = "List 0 entry indexed by reordering command or by reference slot in the prediction weight table."
)]
#[wire_scope(
    list1,
    doc = "List 1 entry in a B slice, indexed by reordering command or by reference slot in the prediction weight table."
)]
#[wire_transient(
    modification_of_pic_nums_idc,
    values = references::ModificationIdc,
    doc = "Reorders references by subtracting (0) or adding (1) a PicNum difference or selecting a long-term PicNum (2). Code 3 ends the list."
)]
#[wire_transient(
    abs_diff_pic_num_minus1,
    domain = Numeric,
    doc = "Absolute difference minus 1 between the target and predicted short-term PicNum for list reordering operations 0 and 1."
)]
#[wire_transient(
    long_term_pic_num,
    domain = Numeric,
    doc = "Identifies a long-term reference picture for list reordering (idc 2) or marking unused for reference (MMCO 2)."
)]
#[wire_scope(
    pred_weight_table,
    doc = "Explicit weighted prediction table containing log2 denominators and per-reference luma and chroma weights and offsets."
)]
#[wire_transient(
    luma_log2_weight_denom,
    domain = Numeric,
    doc = "Base-2 logarithm (0 to 7) of the scaling denominator applied to luma prediction weights."
)]
#[wire_transient(
    chroma_log2_weight_denom,
    domain = Numeric,
    doc = "Base-2 logarithm (0 to 7) of the scaling denominator applied to chroma prediction weights when chroma is coded."
)]
#[wire_transient(
    luma_weight_l0_flag,
    domain = Flag,
    doc = "When true, explicit luma weight and offset follow for this list 0 reference. Otherwise unit weight and zero offset apply."
)]
#[wire_transient(
    luma_weight_l0,
    domain = Numeric,
    doc = "Signed luma prediction scaling factor (-128 to 127) for this list 0 reference."
)]
#[wire_transient(
    luma_offset_l0,
    domain = Numeric,
    doc = "Signed additive luma prediction offset (-128 to 127) for this list 0 reference."
)]
#[wire_transient(
    chroma_weight_l0_flag,
    domain = Flag,
    doc = "When true, explicit Cb and Cr weights and offsets follow for this list 0 reference. Otherwise unit weight and zero offset apply."
)]
#[wire_scope(
    chroma,
    doc = "Chroma prediction weight and offset pair, indexed by component (0 for Cb, 1 for Cr)."
)]
#[wire_transient(
    chroma_weight_l0,
    domain = Numeric,
    doc = "Signed chroma prediction scaling factor (-128 to 127) for this list 0 reference and chroma component."
)]
#[wire_transient(
    chroma_offset_l0,
    domain = Numeric,
    doc = "Signed additive chroma prediction offset (-128 to 127) for this list 0 reference and chroma component."
)]
#[wire_transient(
    luma_weight_l1_flag,
    domain = Flag,
    doc = "When true, explicit luma weight and offset follow for this list 1 reference. Otherwise unit weight and zero offset apply."
)]
#[wire_transient(
    luma_weight_l1,
    domain = Numeric,
    doc = "Signed luma prediction scaling factor (-128 to 127) for this list 1 reference."
)]
#[wire_transient(
    luma_offset_l1,
    domain = Numeric,
    doc = "Signed additive luma prediction offset (-128 to 127) for this list 1 reference."
)]
#[wire_transient(
    chroma_weight_l1_flag,
    domain = Flag,
    doc = "When true, explicit Cb and Cr weights and offsets follow for this list 1 reference. Otherwise unit weight and zero offset apply."
)]
#[wire_transient(
    chroma_weight_l1,
    domain = Numeric,
    doc = "Signed chroma prediction scaling factor (-128 to 127) for this list 1 reference and chroma component."
)]
#[wire_transient(
    chroma_offset_l1,
    domain = Numeric,
    doc = "Signed additive chroma prediction offset (-128 to 127) for this list 1 reference and chroma component."
)]
#[wire_scope(
    dec_ref_pic_marking,
    doc = "Decoded reference picture marking syntax controlling DPB retention and eviction when nal_ref_idc is nonzero."
)]
#[wire_transient(
    long_term_reference_flag,
    domain = Flag,
    doc = "In IDR slices, marks the decoded picture as a long-term reference (index 0) when true, or a short-term reference when false."
)]
#[wire_transient(
    adaptive_ref_pic_marking_mode_flag,
    values = references::MarkingMode,
    doc = "In non-IDR reference slices, selects explicit MMCO operations when true or sliding-window reference marking when false."
)]
#[wire_scope(
    operation,
    doc = "Memory management control operation entry, indexed sequentially in bitstream order through the terminating operation 0."
)]
#[wire_transient(
    memory_management_control_operation,
    values = references::ControlOperation,
    doc = "DPB control command (0 end, 1 unmark short-term, 2 unmark long-term, 3 promote short-term to long-term, 4 set max long-term index, 5 clear DPB, 6 mark current long-term)."
)]
#[wire_transient(
    difference_of_pic_nums_minus1,
    domain = Numeric,
    doc = "Difference minus 1 subtracted from CurrPicNum to identify the target short-term reference picture for MMCO 1 or 3."
)]
#[wire_transient(
    long_term_frame_idx,
    domain = Numeric,
    doc = "Long-term frame index assigned to a short-term reference picture (MMCO 3) or to the current picture (MMCO 6)."
)]
#[wire_transient(
    max_long_term_frame_idx_plus1,
    domain = Numeric,
    doc = "One plus the maximum allowed long-term frame index for MMCO 4, or 0 to disallow all long-term reference pictures."
)]
#[wire_computed(
    slice_qp_y,
    domain = Numeric,
    doc = "Initial luma quantizer for this slice, equal to 26 + pic_init_qp_minus26 + slice_qp_delta."
)]
#[wire_transient(
    sp_for_switch_flag,
    domain = Flag,
    doc = "In SP slices, selects switching-mode decoding when true or normal SP decoding when false."
)]
#[wire_transient(
    slice_qs_delta,
    domain = Numeric,
    doc = "Signed offset added to the PPS initial QSy to derive the slice QSy quantizer (0 to 51) in SP and SI slices."
)]
pub struct SliceHeader {
    #[wire(skip)]
    pub nal_ref_idc: u8,
    /// Raster-scan address of the first macroblock (or macroblock pair in MBAFF frames) in this slice.
    #[wire(domain = Numeric)]
    pub first_mb_in_slice: u64,
    /// Coding type and optional picture-wide type constraint carried by one Exp-Golomb code.
    #[wire(values = SliceType)]
    pub slice_type: SliceType,
    /// This slice requires all other slices of the same coded picture to have its type.
    /// False makes no claim about the types of the other slices.
    #[wire(skip)]
    pub requires_uniform_slice_type: bool,
    /// Identifies the active picture parameter set (0 to 255) governing this slice.
    #[wire(domain = Identifier)]
    pub pic_parameter_set_id: u8,
    /// Identifies the independently coded colour plane (0 for Y, 1 for Cb or 2 for Cr) in a 4:4:4 picture.
    #[wire(values = ColourPlaneId)]
    pub colour_plane_id: Option<u8>,
    /// Wrapping frame identifier coded in log2_max_frame_num_minus4 + 4 bits, shared across slices of a frame and reset on IDR.
    #[wire(domain = Numeric)]
    pub frame_num: u16,
    /// Present when frame_mbs_only_flag is false. True for a coded field slice and false for a coded frame slice.
    #[wire(domain = Flag)]
    pub field_pic_flag: Option<bool>,
    /// Present when field_pic_flag is true. True for a bottom field and false for a top field.
    #[wire(domain = Flag)]
    pub bottom_field_flag: Option<bool>,
    /// Identifier from 0 through 65535 that distinguishes consecutive IDR pictures.
    #[wire(domain = Identifier)]
    pub idr_pic_id: Option<u16>,
    /// Low bits of the picture order count modulo MaxPicOrderCntLsb, present for picture order count type 0.
    #[wire(domain = Numeric)]
    pub pic_order_cnt_lsb: Option<u16>,
    /// Signed difference between the bottom-field and top-field picture order counts for a type-0 coded frame.
    #[wire(domain = Numeric)]
    pub delta_pic_order_cnt_bottom: i64,
    /// Signed picture order count offset from the expected type-1 cycle value for this frame or field.
    #[wire(domain = Numeric)]
    pub delta_pic_order_cnt: [i64; 2],
    /// Zero for primary coded slices, or a positive identifier (1 to 127) for redundant coded slices when enabled in the PPS.
    #[wire(domain = Numeric)]
    pub redundant_pic_cnt: u8,
    /// Selects spatial (1) or temporal (0) motion vector prediction for direct and skip modes in a B slice.
    #[wire(domain = Flag)]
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
    /// In IDR slices, discards earlier DPB pictures without output when true, or outputs them before clearing when false.
    #[wire(domain = Flag)]
    pub no_output_of_prior_pics_flag: Option<bool>,
    /// Selects one of the three CABAC context initialization tables (0 to 2) for inter slices when CABAC is active.
    #[wire(values = CabacInitIdc)]
    pub cabac_init_idc: Option<u8>,
    /// Signed offset added to the PPS initial QPy to derive the slice initial luma quantizer (SliceQPy).
    #[wire(domain = Numeric)]
    pub slice_qp_delta: i64,
    /// Deblocking filter mode (0 enabled, 1 disabled and offsets omitted, 2 disabled across slice boundaries only).
    #[wire(values = DeblockingMode)]
    pub disable_deblocking_filter_idc: Option<u8>,
    /// Half of the signed offset (-6 to 6, representing -12 to 12) applied to the deblocking filter alpha and tC0 thresholds.
    #[wire(domain = Numeric)]
    pub slice_alpha_c0_offset_div2: Option<i64>,
    /// Half of the signed offset (-6 to 6, representing -12 to 12) applied to the deblocking filter beta threshold.
    #[wire(domain = Numeric)]
    pub slice_beta_offset_div2: Option<i64>,
    /// Cycle count used with the PPS change rate to derive the size of slice group zero for map types 3 through 5.
    #[wire(domain = Numeric)]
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
    /// Recover the original Table 7-6 code, including the picture-wide constraint.
    pub const fn slice_type_code(&self) -> u8 {
        self.slice_type.code(self.requires_uniform_slice_type)
    }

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
        let SliceTypeCode {
            kind: slice_type,
            requires_uniform_type: requires_uniform_slice_type,
        } = c.try_map_ue(f.slice_type, SliceTypeCode::try_from)?;
        let pic_parameter_set_id = ue(c, f.pic_parameter_set_id, 255)? as u8;
        let (p, s) = sets
            .ok_or(H264CodecError::MissingPps {
                id: pic_parameter_set_id,
            })?
            .picture_parameters(pic_parameter_set_id)?;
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
                let chroma =
                    !separate_planes && s.effective_chroma_format() != ChromaFormatIdc::Monochrome;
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
            requires_uniform_slice_type,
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
