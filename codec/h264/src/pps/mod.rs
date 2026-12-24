use wire_codec::{BitEncode, BitWrite, MsbBitWriter, RbspBitReader, WireSchema};

use crate::{
    errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader, nalu_type::NALUType,
    scaling_list::SeqScalingMatrix, sps::chroma_format_idc::ChromaFormatIdc,
};

pub mod reader;
pub mod writer;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire_scope(run)]
pub struct SliceGroupMapType0 {
    pub run_length_minus1: Vec<u64>, // ue(v), in [0, PicSizeInMapUnits - 1]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
pub struct SliceGroupMaptype2Item {
    pub top_left: u64,     // ue(v)
    pub bottom_right: u64, // ue(v)
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire_scope(rectangle)]
pub struct SliceGroupMapType2 {
    /// top_left[i] shall be less than or equal to bottom_right[i] and bottom_right[i] shall be less than PicSizeInMapUnits.
    /// (top_left[i] % PicWidthInMbs) shall be less than or equal to the value of (bottom_right[i] % PicWidthInMbs)
    #[wire(skip)]
    pub items: Vec<SliceGroupMaptype2Item>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
pub struct SliceGroupMapType345 {
    pub slice_group_change_direction_flag: bool, // u(1)
    pub slice_group_change_rate_minus1: u64,     // ue(v), in [0, PicSizeInMapUnits - 1]
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire_scope(map_unit)]
pub struct SliceGroupMapType6 {
    #[allow(unused)]
    pic_size_in_map_units_minus1: u64, // ue(v), equal to PicSizeInMapUnits − 1
    #[wire(skip)]
    bits_cnt: u32, // for slice_group_id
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
pub struct NumSliceGroupsMinus1Positive {
    pub slice_group_map_type: u8, // ue(v), in [0, 6]
    #[wire(skip)]
    pub slice_group_map_type_related: SliceGroupMapTypeRelated,
}

#[derive(Debug, Clone, WireSchema)]
#[wire_transient(pic_scaling_list_present_flag)]
pub struct MoreData {
    pub transform_8x8_flag: bool, // u(1)
    #[allow(unused)]
    pic_scaling_matrix_present_flag: bool, // u(1)
    #[wire(skip)]
    pub pic_scaling_matrix: Option<SeqScalingMatrix>,
    pub second_chroma_qp_index_offset: i64, // se(v)
}

/// @see: Recommendation  ITU-T H.264 (V15) (08/2024)   – Coding of moving video
/// Section 7.3.2.2 Picture parameter set RBSP syntax
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "h264_pps")]
#[wire_scope(rbsp)]
pub struct Pps {
    pub pic_parameter_set_id: u8,       // ue(v), in [0, 255]
    pub seq_parameter_set_id: u8,       // ue(v), in [0, 31]
    pub entropy_coding_mode_flag: bool, // u(1)
    pub bottom_field_pic_order_in_frame_present_flag: bool, // u(1)
    pub num_slice_groups_minus1: u64,   // ue(v)
    // if num_slice_groups_minus1 > 0 {
    #[wire(rename = "slice_group")]
    pub num_slice_groups_minus1_positive: Option<NumSliceGroupsMinus1Positive>,
    // }
    #[wire(rename = "num_ref_idx_l0_default_active_minus1")]
    pub num_ref_idx_10_default_active_minus1: u8, // ue(v), in [0, 31]
    #[wire(rename = "num_ref_idx_l1_default_active_minus1")]
    pub num_ref_idx_11_default_active_minus1: u8, // ue(v), in [0, 31]
    pub weighted_pred_flag: bool,                     // u(1)
    pub weighted_bipred_idc: u8,                      // u(2), in [0, 2]
    pub pic_init_qp_minus26: i8,                      // se(v), in [−(26 + QpBdOffsetY), 25]
    pub pic_init_qs_minus26: i8,                      // se(v), in [-26, 25]
    pub chroma_qp_index_offset: i8,                   // se(v), in [-12, 12]
    pub deblocking_filter_control_present_flag: bool, // u(1)
    pub constrained_intra_pred_flag: bool,            // u(1)
    pub redundant_pic_cnt_present_flag: bool,         // u(1)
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
