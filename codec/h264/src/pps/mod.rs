use wire_codec::{BitEncode, BitWrite, MsbBitWriter, RbspBitReader, WireSchema};

use crate::{
    errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader, nalu_type::NALUType,
    scaling_list::SeqScalingMatrix, sps::chroma_format_idc::ChromaFormatIdc,
};

pub mod reader;
pub mod writer;

wire_codec::value_table! {
    SliceGroupMapType, "h264.slice_group_map_type", media_standards::H264_V15, "8.2.2",
    [
        (Exact(0), Assigned, "Interleaved", "Repeat the runs of map units specified for each group."),
        (Exact(1), Assigned, "Dispersed", "Distribute map units over groups using their row and column."),
        (Exact(2), Assigned, "Foreground and background", "Rectangles identify foreground groups and the last group covers the background."),
        (Exact(3), Assigned, "Box-out", "Grow group zero from the centre in a spiral."),
        (Exact(4), Assigned, "Raster scan", "Assign map units in forward or reverse raster order."),
        (Exact(5), Assigned, "Wipe", "Assign map units column by column from the left or right."),
        (Exact(6), Assigned, "Explicit", "Signal the group of each map unit individually."),
    ]
}

wire_codec::value_table! {
    EntropyCodingMode, "h264.entropy_coding_mode_flag", media_standards::H264_V15, "7.4.2.2",
    [
        (Exact(0), Assigned, "CAVLC", "Use variable-length coding, including CAVLC for residual blocks."),
        (Exact(1), Assigned, "CABAC", "Use context-adaptive binary arithmetic coding for arithmetic-coded slice data."),
    ]
}

wire_codec::value_table! {
    WeightedBipredIdc, "h264.weighted_bipred_idc", media_standards::H264_V15, "7.4.2.2",
    [
        (Exact(0), Assigned, "Default", "Apply default weighted prediction to B slices."),
        (Exact(1), Assigned, "Explicit", "Use the prediction weight table in the B slice header."),
        (Exact(2), Assigned, "Implicit", "Derive B slice prediction weights from picture order counts."),
        (Exact(3), Forbidden, "Forbidden", "The two-bit field is restricted to values 0 through 2."),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
#[wire_scope(
    run,
    doc = "Run length for one slice group in the repeating interleaved map."
)]
pub struct SliceGroupMapType0 {
    /// Consecutive map units assigned to each interleaved slice group minus 1 (actual run length is value + 1), one entry per group.
    #[wire(domain = Numeric)]
    pub run_length_minus1: Vec<u64>, // ue(v), in [0, PicSizeInMapUnits - 1]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
pub struct SliceGroupMaptype2Item {
    /// Raster-scan map-unit address of the top-left corner of a foreground rectangular slice group.
    #[wire(domain = Numeric)]
    pub top_left: u64, // ue(v)
    /// Raster-scan map-unit address of the bottom-right corner of a foreground rectangular slice group.
    #[wire(domain = Numeric)]
    pub bottom_right: u64, // ue(v)
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
#[wire_scope(
    rectangle,
    doc = "Top-left and bottom-right map unit addresses delimiting one foreground slice group."
)]
pub struct SliceGroupMapType2 {
    /// top_left[i] shall be less than or equal to bottom_right[i] and bottom_right[i] shall be less than PicSizeInMapUnits.
    /// (top_left[i] % PicWidthInMbs) shall be less than or equal to the value of (bottom_right[i] % PicWidthInMbs)
    #[wire(skip)]
    pub items: Vec<SliceGroupMaptype2Item>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
pub struct SliceGroupMapType345 {
    /// For slice_group_map_type 3, false selects clockwise box-out and true counter-clockwise. For 4 they select raster and reverse raster scan, and for 5 wipe right and wipe left.
    #[wire(domain = Contextual, reference(spec = media_standards::H264_V15, clause = "Table 8-1", role = semantics))]
    pub slice_group_change_direction_flag: bool, // u(1)
    /// Map-unit granularity minus 1 for slice group boundary changes between pictures (actual rate is value + 1 map units).
    #[wire(domain = Numeric)]
    pub slice_group_change_rate_minus1: u64, // ue(v), in [0, PicSizeInMapUnits - 1]
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
#[wire_scope(
    map_unit,
    doc = "Explicit slice group assignment for one map unit in raster scan order."
)]
pub struct SliceGroupMapType6 {
    /// Number of slice group map units in the picture minus 1 (determines the count of following slice_group_id entries as value + 1).
    #[allow(unused)]
    #[wire(domain = Numeric)]
    pic_size_in_map_units_minus1: u64, // ue(v), equal to PicSizeInMapUnits − 1
    #[wire(skip)]
    bits_cnt: u32, // for slice_group_id
    /// Explicit slice group index for each map unit in raster scan order (pic_size_in_map_units_minus1 + 1 entries, each ceil(log2(num_slice_groups_minus1 + 1)) bits).
    #[wire(domain = Identifier)]
    pub slice_group_id: Vec<u64>, // u(v), v = Ceil(Log2(num_slice_groups_minus1 + 1)) bits., in [0, num_slice_groups_minus1]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SliceGroupMapTypeRelated {
    Type0(SliceGroupMapType0),
    Type1,
    Type2(SliceGroupMapType2),
    Type345(SliceGroupMapType345),
    Type6(SliceGroupMapType6),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
pub struct NumSliceGroupsMinus1Positive {
    /// Slice group mapping pattern (0 interleaved, 1 dispersed, 2 foreground rectangles, 3-5 changing, 6 explicit), selecting the following map syntax.
    #[wire(values = SliceGroupMapType)]
    pub slice_group_map_type: u8, // ue(v), in [0, 6]
    #[wire(skip)]
    pub slice_group_map_type_related: SliceGroupMapTypeRelated,
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
#[wire_transient(
    pic_scaling_list_present_flag,
    domain = Flag,
    doc = "Per-slot flag indicating whether an explicit PPS scaling list follows (6 slots without 8x8 transform, or 8 for non-4:4:4 and 12 for 4:4:4 with it)."
)]
pub struct MoreData {
    /// Enables the 8x8 transform decoding process and adds 8x8 scaling list slots when a PPS scaling matrix is present.
    #[wire(domain = Flag)]
    pub transform_8x8_flag: bool, // u(1)
    /// Indicates whether PPS-level scaling list presence flags and optional custom scaling lists follow.
    #[allow(unused)]
    #[wire(domain = Flag)]
    pic_scaling_matrix_present_flag: bool, // u(1)
    #[wire(skip)]
    pub pic_scaling_matrix: Option<SeqScalingMatrix>,
    /// Signed offset added to luma QP to derive the Cr chroma quantization parameter (defaults to chroma_qp_index_offset when absent).
    #[wire(domain = Numeric)]
    pub second_chroma_qp_index_offset: i64, // se(v)
}

/// Picture parameter set RBSP.
#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.2", semantics = "7.4.2.2")]
#[wire(name = "h264_pps")]
#[wire_scope(
    rbsp,
    doc = "RBSP bitstream of the picture parameter set after emulation-prevention removal."
)]
pub struct Pps {
    /// Identifier of this picture parameter set (0 to 255), referenced by slice headers.
    #[wire(domain = Identifier)]
    pub pic_parameter_set_id: u8, // ue(v), in [0, 255]
    /// Identifier of the referenced sequence parameter set (0 to 31).
    #[wire(domain = Identifier)]
    pub seq_parameter_set_id: u8, // ue(v), in [0, 31]
    /// Selects the entropy coding method for syntax elements (false for CAVLC, true for CABAC).
    #[wire(values = EntropyCodingMode)]
    pub entropy_coding_mode_flag: bool, // u(1)
    /// Indicates whether bottom-field picture order count delta fields appear in slice headers of coded frames.
    #[wire(domain = Flag)]
    pub bottom_field_pic_order_in_frame_present_flag: bool, // u(1)
    /// Number of slice groups in the picture minus one. A nonzero value introduces the slice group map.
    #[wire(domain = Numeric)]
    pub num_slice_groups_minus1: u64, // ue(v)
    // if num_slice_groups_minus1 > 0 {
    /// Slice group mapping parameters present only when num_slice_groups_minus1 is greater than 0.
    #[wire(domain = Structure, rename = "slice_group")]
    pub num_slice_groups_minus1_positive: Option<NumSliceGroupsMinus1Positive>,
    // }
    /// Default number of active reference picture list 0 entries minus 1 (actual count is value + 1) when not overridden in a slice header.
    #[wire(domain = Numeric, rename = "num_ref_idx_l0_default_active_minus1")]
    pub num_ref_idx_10_default_active_minus1: u8, // ue(v), in [0, 31]
    /// Default number of active reference picture list 1 entries minus 1 (actual count is value + 1) when not overridden in a slice header.
    #[wire(domain = Numeric, rename = "num_ref_idx_l1_default_active_minus1")]
    pub num_ref_idx_11_default_active_minus1: u8, // ue(v), in [0, 31]
    /// Enables explicit weighted prediction for P and SP slices and includes weight tables in their slice headers.
    #[wire(domain = Flag)]
    pub weighted_pred_flag: bool, // u(1)
    /// Weighted biprediction mode for B slices (0 default, 1 explicit weight table in slice header, 2 implicit).
    #[wire(values = WeightedBipredIdc)]
    pub weighted_bipred_idc: u8, // u(2), in [0, 2]
    /// Initial slice luma quantization parameter minus 26 (base value is value + 26 before applying slice_qp_delta).
    #[wire(domain = Numeric)]
    pub pic_init_qp_minus26: i8, // se(v), in [−(26 + QpBdOffsetY), 25]
    /// Initial quantization parameter minus 26 for SP and SI slices (base value is value + 26 before applying slice_qs_delta).
    #[wire(domain = Numeric)]
    pub pic_init_qs_minus26: i8, // se(v), in [-26, 25]
    /// Signed offset added to luma QP to derive the Cb chroma quantization parameter (and Cr when second_chroma_qp_index_offset is absent).
    #[wire(domain = Numeric)]
    pub chroma_qp_index_offset: i8, // se(v), in [-12, 12]
    /// Indicates whether deblocking filter mode and threshold offset fields are present in slice headers.
    #[wire(domain = Flag)]
    pub deblocking_filter_control_present_flag: bool, // u(1)
    /// Restricts intra prediction in inter slices to use only neighboring intra-coded macroblocks.
    #[wire(domain = Flag)]
    pub constrained_intra_pred_flag: bool, // u(1)
    /// Indicates whether redundant_pic_cnt appears in slice headers referencing this PPS.
    #[wire(domain = Flag)]
    pub redundant_pic_cnt_present_flag: bool, // u(1)
    /// Optional High-profile extension (8x8 transform, PPS scaling matrix, and Cr QP offset) present when additional RBSP data follows.
    #[wire(domain = Structure)]
    pub more_data: Option<MoreData>,
}

impl Pps {
    // The PPS itself fixes the layout and group count. The referenced
    // SPS determines whether those entries fit the active picture.
    pub(super) fn valid_groups(&self) -> bool {
        use SliceGroupMapTypeRelated::*;
        let Some(groups) = &self.num_slice_groups_minus1_positive else {
            return self.num_slice_groups_minus1 == 0;
        };
        if !(1..=7).contains(&self.num_slice_groups_minus1) {
            return false;
        }
        let n = self.num_slice_groups_minus1 as usize;
        match (
            groups.slice_group_map_type,
            &groups.slice_group_map_type_related,
        ) {
            (0, Type0(runs)) => runs.run_length_minus1.len() == n + 1,
            (1, Type1) => true,
            (2, Type2(rects)) => {
                rects.items.len() == n && rects.items.iter().all(|r| r.top_left <= r.bottom_right)
            }
            (3..=5, Type345(_)) => n == 1,
            (6, Type6(explicit)) => {
                (1..=1_048_576).contains(&explicit.slice_group_id.len())
                    && explicit.bits_cnt == u64::BITS - self.num_slice_groups_minus1.leading_zeros()
                    && explicit
                        .slice_group_id
                        .iter()
                        .all(|&id| id <= self.num_slice_groups_minus1)
            }
            _ => false,
        }
    }

    pub(crate) fn groups_fit(&self, sps: &crate::sps::Sps) -> bool {
        use SliceGroupMapTypeRelated::*;
        let Some(groups) = &self.num_slice_groups_minus1_positive else {
            return true;
        };
        let width = sps.pic_width_in_mbs_minus1 + 1;
        let size = width * (sps.pic_height_in_map_units_minus1 + 1);
        match &groups.slice_group_map_type_related {
            Type0(runs) => runs.run_length_minus1.iter().all(|&x| x < size),
            Type1 => true,
            Type2(rects) => rects
                .items
                .iter()
                .all(|r| r.bottom_right < size && r.top_left % width <= r.bottom_right % width),
            Type345(change) => change.slice_group_change_rate_minus1 < size,
            Type6(map) => map.slice_group_id.len() as u64 == size,
        }
    }

    pub fn try_to_nalu(&self) -> Result<NalUnit, H264CodecError> {
        let mut writer = MsbBitWriter::with_capacity(16);
        self.encode_bits(&mut writer)?;
        writer.write_rbsp_trailing_bits();
        Ok(NalUnit {
            header: NaluHeader {
                forbidden_zero_bit: false,
                nal_ref_idc: 3,
                nal_unit_type: NALUType::PPS,
            },
            body: writer.into_ebsp_bytes(),
        })
    }
}

impl From<&Pps> for NalUnit {
    fn from(value: &Pps) -> Self {
        value.try_to_nalu().expect("valid H.264 Pps encoding")
    }
}

impl TryFrom<(ChromaFormatIdc, &NalUnit)> for Pps {
    type Error = H264CodecError;

    fn try_from(
        (chroma_format_idc, nalu): (ChromaFormatIdc, &NalUnit),
    ) -> Result<Self, Self::Error> {
        if nalu.header.nal_unit_type != NALUType::PPS {
            return Err(H264CodecError::UnknownNaluType(
                nalu.header.nal_unit_type.into(),
            ));
        }
        let mut reader = RbspBitReader::new(&nalu.body);
        Self::decode_rbsp(chroma_format_idc, &mut reader)
    }
}
