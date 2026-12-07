use wire_codec::{BitDecode, BitEncode, BitWrite, MsbBitWriter, RbspBitReader};

use crate::{
    errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader, nalu_type::NALUType,
    scaling_list::SeqScalingMatrix, vui::VuiParameters,
};
use chroma_format_idc::ChromaFormatIdc;

pub mod chroma_format_idc;
pub mod reader;
#[cfg(test)]
mod sps_test;
pub mod writer;

#[derive(Debug, Clone)]
pub struct ProfileIdcRelated {
    pub chroma_format_idc: ChromaFormatIdc,
    pub separate_colour_plane_flag: Option<bool>,
    pub bit_depth_luma_minus8: u64,
    pub bit_depth_chroma_minus8: u64,
    pub qpprime_y_zero_transform_bypass_flag: bool,
    #[allow(unused)]
    seq_scaling_matrix_present_flag: bool,
    pub seq_scaling_matrix: Option<SeqScalingMatrix>,
}

#[derive(Debug, Clone)]
pub struct PicOrderCntType1 {
    pub delta_pic_order_always_zero_flag: bool,
    pub offset_for_non_ref_pic: i64,
    pub offset_for_top_to_bottom_field: i64,
    #[allow(unused)]
    num_ref_frames_in_pic_order_cnt_cycle: u64,
    pub offset_for_ref_frame: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct FrameCropping {
    pub frame_crop_left_offset: u64,
    pub frame_crop_right_offset: u64,
    pub frame_crop_top_offset: u64,
    pub frame_crop_bottom_offset: u64,
}

/// @see: Recommendation ITU-T H.264 Section 7.3.2.1.1 Sequence parameter set data syntax
#[derive(Debug, Clone)]
pub struct Sps {
    pub profile_idc: u8,
    pub constraint_set0_flag: bool,
    pub constraint_set1_flag: bool,
    pub constraint_set2_flag: bool,
    pub constraint_set3_flag: bool,
    pub constraint_set4_flag: bool,
    pub constraint_set5_flag: bool,
    pub reserved_zero_2bits: u8,
    pub level_idc: u8,
    pub seq_parameter_set_id: u8,
    pub profile_idc_related: Option<ProfileIdcRelated>,
    pub log2_max_frame_num_minus4: u64,
    pub pic_order_cnt_type: u64,
    pub log2_max_pic_order_cnt_lsb_minus4: Option<u64>,
    pub pic_order_cnt_type_1: Option<PicOrderCntType1>,
    pub max_num_ref_frames: u64,
    pub gaps_in_frame_num_value_allowed_flag: bool,
    pub pic_width_in_mbs_minus1: u64,
    pub pic_height_in_map_units_minus1: u64,
    #[allow(unused)]
    frame_mbs_only_flag: bool,
    pub mb_adaptive_frame_field_flag: Option<bool>,
    pub direct_8x8_inference_flag: bool,
    #[allow(unused)]
    frame_cropping_flag: bool,
    pub frame_cropping: Option<FrameCropping>,
    #[allow(unused)]
    vui_parameters_present_flag: bool,
    pub vui_parameters: Option<VuiParameters>,
}

impl Sps {
    pub fn get_video_height(&self) -> u64 {
        let field_factor = 2u64.saturating_sub(self.frame_mbs_only_flag as u64);
        let raw_h = self
            .pic_height_in_map_units_minus1
            .saturating_add(1)
            .saturating_mul(16)
            .saturating_mul(field_factor);
        let crop_top = self
            .frame_cropping
            .as_ref()
            .map_or(0, |v| v.frame_crop_top_offset.saturating_mul(2));
        let crop_bottom = self
            .frame_cropping
            .as_ref()
            .map_or(0, |v| v.frame_crop_bottom_offset.saturating_mul(2));
        raw_h.saturating_sub(crop_top).saturating_sub(crop_bottom)
    }

    pub fn get_video_width(&self) -> u64 {
        let raw_w = self
            .pic_width_in_mbs_minus1
            .saturating_add(1)
            .saturating_mul(16);
        let crop_left = self
            .frame_cropping
            .as_ref()
            .map_or(0, |v| v.frame_crop_left_offset.saturating_mul(2));
        let crop_right = self
            .frame_cropping
            .as_ref()
            .map_or(0, |v| v.frame_crop_right_offset.saturating_mul(2));
        raw_w.saturating_sub(crop_left).saturating_sub(crop_right)
    }

    pub fn get_chroma_format_idc(&self) -> Option<ChromaFormatIdc> {
        self.profile_idc_related
            .as_ref()
            .map(|v| v.chroma_format_idc)
    }

    pub fn get_bit_depth_luma_minus8(&self) -> Option<u64> {
        self.profile_idc_related
            .as_ref()
            .map(|v| v.bit_depth_luma_minus8)
    }

    pub fn get_bit_depth_chroma_minus8(&self) -> Option<u64> {
        self.profile_idc_related
            .as_ref()
            .map(|v| v.bit_depth_chroma_minus8)
    }

    pub fn rbsp_bits_len(&self) -> usize {
        let mut writer = MsbBitWriter::with_capacity(32);
        if self.encode_bits(&mut writer).is_ok() {
            writer.bits_written()
        } else {
            0
        }
    }
}

impl From<&Sps> for NalUnit {
    fn from(value: &Sps) -> Self {
        let mut writer = MsbBitWriter::with_capacity(32);
        value
            .encode_bits(&mut writer)
            .expect("valid H.264 Sps encoding");
        writer.write_rbsp_trailing_bits();
        Self {
            header: NaluHeader {
                forbidden_zero_bit: false,
                nal_ref_idc: 3,
                nal_unit_type: NALUType::SPS,
            },
            body: writer.into_ebsp_bytes(),
        }
    }
}

impl TryFrom<&NalUnit> for Sps {
    type Error = H264CodecError;

    fn try_from(nalu: &NalUnit) -> Result<Self, Self::Error> {
        if nalu.header.nal_unit_type != NALUType::SPS {
            return Err(H264CodecError::UnknownNaluType(
                nalu.header.nal_unit_type.into(),
            ));
        }
        let mut reader = RbspBitReader::new(&nalu.body);
        Self::decode_bits(&mut reader)
    }
}
