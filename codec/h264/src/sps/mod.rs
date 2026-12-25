use wire_codec::{BitDecode, BitEncode, BitWrite, MsbBitWriter, RbspBitReader, WireSchema};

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

#[derive(Debug, Clone, WireSchema)]
pub struct ProfileIdcRelated {
    pub chroma_format_idc: ChromaFormatIdc, // ue(v), should be in [0, 3]
    // if( chroma_format_idc == 3 ) {
    pub separate_colour_plane_flag: Option<bool>, // u(1)
    pub bit_depth_luma_minus8: u64,               // ue(v)
    pub bit_depth_chroma_minus8: u64,             // ue(v)
    pub qpprime_y_zero_transform_bypass_flag: bool, // u(1)
    #[allow(unused)]
    seq_scaling_matrix_present_flag: bool, // u(1),
    // if seq_scaling_matrix_present_flag {
    #[wire(skip)]
    pub seq_scaling_matrix: Option<SeqScalingMatrix>,
    // }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
pub struct PicOrderCntType1 {
    pub delta_pic_order_always_zero_flag: bool, // u(1)
    pub offset_for_non_ref_pic: i64,            // se(v)
    pub offset_for_top_to_bottom_field: i64,    // se(v)
    #[allow(unused)]
    num_ref_frames_in_pic_order_cnt_cycle: u64, // ue(v)
    pub offset_for_ref_frame: Vec<i64>,         // se(v)
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
pub struct FrameCropping {
    pub frame_crop_left_offset: u64,   // ue(v)
    pub frame_crop_right_offset: u64,  // ue(v)
    pub frame_crop_top_offset: u64,    // ue(v)
    pub frame_crop_bottom_offset: u64, // ue(v)
}

/// @see: Recommendation  ITU-T H.264 (V15) (08/2024)   – Coding of moving video
/// Section 7.3.2.1.1 Sequence parameter set data syntax
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "h264_sps")]
#[wire_scope(rbsp)]
pub struct Sps {
    pub profile_idc: u8,            // u(8)
    pub constraint_set0_flag: bool, // u(1)
    pub constraint_set1_flag: bool, // u(1)
    pub constraint_set2_flag: bool, // u(1)
    pub constraint_set3_flag: bool, // u(1)
    pub constraint_set4_flag: bool, // u(1)
    pub constraint_set5_flag: bool, // u(1)
    pub reserved_zero_2bits: u8,    // u(2), equal to 0
    pub level_idc: u8,              // u(8)
    pub seq_parameter_set_id: u8,   // ue(v), value shoud be in [0, 31]
    // if( profile_idc == 100 || profile_idc == 110 ||
    //     profile_idc == 122 || profile_idc == 244 || profile_idc == 44 ||
    //     profile_idc == 83  || profile_idc == 86  || profile_idc == 118 ||
    //     profile_idc == 128 || profile_idc == 138 || profile_idc == 139 ||
    //     profile_idc == 134 || profile_idc == 135 ) {
    pub profile_idc_related: Option<ProfileIdcRelated>,
    // }
    pub log2_max_frame_num_minus4: u64, // ue(v)
    pub pic_order_cnt_type: u64,        // ue(v)
    // if pic_order_cnt_type == 0 {
    pub log2_max_pic_order_cnt_lsb_minus4: Option<u64>, // ue(v)
    // } else if pic_order_cnt_type == 1 {
    pub pic_order_cnt_type_1: Option<PicOrderCntType1>,
    // }
    pub max_num_ref_frames: u64,                    // ue(v),
    pub gaps_in_frame_num_value_allowed_flag: bool, // u(1)
    pub pic_width_in_mbs_minus1: u64,               // ue(v)
    pub pic_height_in_map_units_minus1: u64,        // ue(v)
    frame_mbs_only_flag: bool,                      // u(1),
    // if !frame_mbs_only_flag {
    pub mb_adaptive_frame_field_flag: Option<bool>, // u(1)
    // }
    pub direct_8x8_inference_flag: bool, // u(1)
    #[allow(unused)]
    frame_cropping_flag: bool, // u(1)
    // if frame_cropping_flag {
    pub frame_cropping: Option<FrameCropping>,
    // }
    #[allow(unused)]
    vui_parameters_present_flag: bool, // u(1)
    // if vui_parameters_present_flag {
    pub vui_parameters: Option<VuiParameters>,
    // }
}

impl Sps {
    /// Video signal attached to this sequence, independent of pixel decoding.
    pub fn video_signal(&self) -> Option<codec_h26x::VideoSignal> {
        let signal = self
            .vui_parameters
            .as_ref()
            .and_then(|vui| vui.video_signal_type.as_ref());
        signal.map(|v| codec_h26x::VideoSignal {
            full_range: v.video_full_range_flag,
            colour: v.colour_description.map(|c| codec_h26x::ColourDescription {
                primaries: c.colour_primaries,
                transfer: c.transfer_characteristics,
                matrix: c.matrix_coefficients,
            }),
        })
    }

    pub fn frame_mbs_only(&self) -> bool {
        self.frame_mbs_only_flag
    }

    /// §7.4.2.1.1. With ChromaArrayType 0 each independent plane
    /// uses the luma depth, prediction and quantization rules.
    pub fn separate_colour_planes(&self) -> bool {
        self.profile_idc_related
            .as_ref()
            .and_then(|p| p.separate_colour_plane_flag)
            == Some(true)
    }

    /// Sample-format eligibility only. Slice tools and picture budgets
    /// are checked using the active parameter sets by the decoder.
    pub fn supports_reconstruction(&self) -> bool {
        self.reconstruction_limit().is_none()
    }

    pub(crate) fn reconstruction_limit(&self) -> Option<&'static str> {
        let depth = self.get_bit_depth_luma_minus8().unwrap_or(0);
        let chroma_depth = self.get_bit_depth_chroma_minus8().unwrap_or(0);
        // §7.4.2.1.1. A monochrome sequence still carries both fields,
        // but only the luma bit depth is used to reconstruct samples.
        let mono = self.get_chroma_format_idc() == Some(ChromaFormatIdc::Monochrome);
        let independent = self.separate_colour_planes();
        if independent && self.get_chroma_format_idc() != Some(ChromaFormatIdc::Chroma444) {
            Some("invalid independent colour format")
        } else if depth > 6 || chroma_depth > 6 || (!mono && !independent && chroma_depth != depth)
        {
            Some("sample bit depth")
        } else {
            None
        }
    }

    // H.264 §7.4.2.1.1. A field pair doubles the vertical crop unit.
    pub(crate) fn crop_units(&self) -> (u64, u64) {
        let (x, y) = self
            .get_chroma_format_idc()
            .unwrap_or(ChromaFormatIdc::Chroma420)
            .subsampling()
            .unwrap_or((0, 0));
        (1 << x, (2 - self.frame_mbs_only_flag as u64) << y)
    }

    /// H.264 (7-18). Map units in a field-capable sequence are two
    /// macroblocks high even when the selected picture is a frame.
    pub(crate) fn frame_height_in_mbs(&self) -> u64 {
        self.pic_height_in_map_units_minus1
            .saturating_add(1)
            .saturating_mul(2 - u64::from(self.frame_mbs_only_flag))
    }

    pub fn get_video_height(&self) -> u64 {
        let raw_h = self.frame_height_in_mbs().saturating_mul(16);
        let cropped = self.frame_cropping.as_ref().map_or(0, |v| {
            v.frame_crop_top_offset
                .saturating_add(v.frame_crop_bottom_offset)
                .saturating_mul(self.crop_units().1)
        });
        raw_h.saturating_sub(cropped)
    }

    pub fn get_video_width(&self) -> u64 {
        let raw_w = self
            .pic_width_in_mbs_minus1
            .saturating_add(1)
            .saturating_mul(16);
        let cropped = self.frame_cropping.as_ref().map_or(0, |v| {
            v.frame_crop_left_offset
                .saturating_add(v.frame_crop_right_offset)
                .saturating_mul(self.crop_units().0)
        });
        raw_w.saturating_sub(cropped)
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

    pub fn try_to_nalu(&self) -> Result<NalUnit, H264CodecError> {
        let mut writer = MsbBitWriter::with_capacity(32);
        self.encode_bits(&mut writer)?;
        writer.write_rbsp_trailing_bits();
        Ok(NalUnit {
            header: NaluHeader {
                forbidden_zero_bit: false,
                nal_ref_idc: 3,
                nal_unit_type: NALUType::SPS,
            },
            body: writer.into_ebsp_bytes(),
        })
    }
}

impl From<&Sps> for NalUnit {
    fn from(value: &Sps) -> Self {
        value.try_to_nalu().expect("valid H.264 Sps encoding")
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
