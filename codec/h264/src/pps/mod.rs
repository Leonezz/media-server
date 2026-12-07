use wire_codec::{BitEncode, BitWrite, MsbBitWriter, RbspBitReader};

use crate::{
    errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader, nalu_type::NALUType,
    scaling_list::SeqScalingMatrix, sps::chroma_format_idc::ChromaFormatIdc,
};

pub mod reader;
pub mod writer;

#[derive(Debug, Clone)]
pub struct SliceGroupMapType0 {
    pub run_length_minus1: Vec<u64>,
}

#[derive(Debug, Clone, Copy)]
pub struct SliceGroupMaptype2Item {
    pub top_left: u64,
    pub bottom_right: u64,
}

#[derive(Debug, Clone)]
pub struct SliceGroupMapType2 {
    pub items: Vec<SliceGroupMaptype2Item>,
}

#[derive(Debug, Clone)]
pub struct SliceGroupMapType345 {
    pub slice_group_change_direction_flag: bool,
    pub slice_group_change_rate_minus1: u64,
}

#[derive(Debug, Clone)]
pub struct SliceGroupMapType6 {
    #[allow(unused)]
    pic_size_in_map_units_minus1: u64,
    bits_cnt: u32,
    pub slice_group_id: Vec<u64>,
}

#[derive(Debug, Clone)]
pub enum SliceGroupMapTypeRelated {
    Type0(SliceGroupMapType0),
    Type2(SliceGroupMapType2),
    Type345(SliceGroupMapType345),
    Type6(SliceGroupMapType6),
}

#[derive(Debug, Clone)]
pub struct NumSliceGroupsMinus1Positive {
    pub slice_group_map_type: u8,
    pub slice_group_map_type_related: SliceGroupMapTypeRelated,
}

#[derive(Debug, Clone)]
pub struct MoreData {
    pub transform_8x8_flag: bool,
    #[allow(unused)]
    pic_scaling_matrix_present_flag: bool,
    pub pic_scaling_matrix: Option<SeqScalingMatrix>,
    pub second_chroma_qp_index_offset: i64,
}

/// @see: Recommendation ITU-T H.264 Section 7.3.2.2 Picture parameter set RBSP syntax
#[derive(Debug, Clone)]
pub struct Pps {
    pub pic_parameter_set_id: u8,
    pub seq_parameter_set_id: u8,
    pub entropy_coding_mode_flag: bool,
    pub bottom_field_pic_order_in_frame_present_flag: bool,
    pub num_slice_groups_minus1: u64,
    pub num_slice_groups_minus1_positive: Option<NumSliceGroupsMinus1Positive>,
    pub num_ref_idx_10_default_active_minus1: u8,
    pub num_ref_idx_11_default_active_minus1: u8,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub deblocking_filter_control_present_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub redundant_pic_cnt_present_flag: bool,
    pub more_data: Option<MoreData>,
}

impl From<&Pps> for NalUnit {
    fn from(value: &Pps) -> Self {
        let mut writer = MsbBitWriter::with_capacity(16);
        value
            .encode_bits(&mut writer)
            .expect("valid H.264 Pps encoding");
        writer.write_rbsp_trailing_bits();
        Self {
            header: NaluHeader {
                forbidden_zero_bit: false,
                nal_ref_idc: 3,
                nal_unit_type: NALUType::PPS,
            },
            body: writer.into_ebsp_bytes(),
        }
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
