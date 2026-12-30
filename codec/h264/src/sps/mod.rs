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
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.1", semantics = "7.4.2.1.1")]
pub struct ProfileIdcRelated {
    /// Chroma sampling relative to luma. When absent the inferred format is 4:2:0.
    #[wire(values = ChromaFormatIdc)]
    pub chroma_format_idc: ChromaFormatIdc,
    // if( chroma_format_idc == 3 ) {
    /// Present only for 4:4:4 chroma. When true, codes the three colour planes as separate monochrome pictures (defaults to false).
    pub separate_colour_plane_flag: Option<bool>, // u(1)
    /// Luma bit depth minus eight. If absent, the bit depth defaults to eight.
    pub bit_depth_luma_minus8: u64, // ue(v)
    /// Chroma bit depth minus eight. If absent, the bit depth defaults to eight.
    pub bit_depth_chroma_minus8: u64, // ue(v)
    /// Enables lossless bypass of transform, scaling, and deblocking whenever the luma quantization parameter QP'Y equals 0.
    pub qpprime_y_zero_transform_bypass_flag: bool, // u(1)
    /// Indicates whether SPS-level scaling list presence flags and optional custom scaling lists follow.
    #[allow(unused)]
    seq_scaling_matrix_present_flag: bool, // u(1),
    // if seq_scaling_matrix_present_flag {
    #[wire(skip)]
    pub seq_scaling_matrix: Option<SeqScalingMatrix>,
    // }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.1", semantics = "7.4.2.1.1")]
pub struct PicOrderCntType1 {
    /// When true, omits delta_pic_order_cnt fields from slice headers and infers their values as 0.
    pub delta_pic_order_always_zero_flag: bool, // u(1)
    /// Signed picture order count offset applied to non-reference pictures.
    pub offset_for_non_ref_pic: i64, // se(v)
    /// Signed picture order count offset from the top field to the bottom field of a coded frame.
    pub offset_for_top_to_bottom_field: i64, // se(v)
    /// Number of reference-frame entries (0 to 255) in the repeating picture order count cycle.
    #[allow(unused)]
    num_ref_frames_in_pic_order_cnt_cycle: u64, // ue(v)
    /// Signed picture order count offsets for each reference frame in the cycle, repeated num_ref_frames_in_pic_order_cnt_cycle times.
    pub offset_for_ref_frame: Vec<i64>, // se(v)
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.1", semantics = "7.4.2.1.1")]
pub struct FrameCropping {
    /// Left-edge cropping offset in horizontal crop units (multiplied by CropUnitX to get luma samples).
    pub frame_crop_left_offset: u64, // ue(v)
    /// Right-edge cropping offset in horizontal crop units (multiplied by CropUnitX to get luma samples).
    pub frame_crop_right_offset: u64, // ue(v)
    /// Top-edge cropping offset in vertical crop units (multiplied by CropUnitY, which doubles when frame_mbs_only_flag is false).
    pub frame_crop_top_offset: u64, // ue(v)
    /// Bottom-edge cropping offset in vertical crop units (multiplied by CropUnitY, which doubles when frame_mbs_only_flag is false).
    pub frame_crop_bottom_offset: u64, // ue(v)
}

/// Sequence parameter set data.
#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "7.3.2.1.1", semantics = "7.4.2.1.1")]
#[wire(name = "h264_sps")]
#[wire_scope(
    rbsp,
    doc = "RBSP bitstream of the sequence parameter set after emulation-prevention removal."
)]
pub struct Sps {
    /// AVC profile code, such as 66 for Baseline, 77 for Main or 100 for High. The profile determines whether additional SPS fields follow.
    pub profile_idc: u8, // u(8)
    /// Indicates conformance to the Baseline profile constraints when true.
    pub constraint_set0_flag: bool, // u(1)
    /// Indicates conformance to the Main profile constraints when true.
    pub constraint_set1_flag: bool, // u(1)
    /// Indicates conformance to the Extended profile constraints when true.
    pub constraint_set2_flag: bool, // u(1)
    /// Profile-dependent constraint flag (for example, selects Level 1b when level_idc is 11 in Baseline, Main, or Extended profiles).
    pub constraint_set3_flag: bool, // u(1)
    /// Profile-dependent constraint flag (for example, indicates Progressive High constraints when profile_idc is 100).
    pub constraint_set4_flag: bool, // u(1)
    /// Profile-dependent constraint flag (for example, indicates Constrained High constraints when profile_idc is 100).
    pub constraint_set5_flag: bool, // u(1)
    /// Two bits reserved as zero between constraint_set5_flag and level_idc.
    pub reserved_zero_2bits: u8, // u(2), equal to 0
    /// Level identifier encoded as ten times the level number (for example, 31 for Level 3.1).
    pub level_idc: u8, // u(8)
    /// Identifier of this sequence parameter set (0 to 31), referenced by picture parameter sets.
    pub seq_parameter_set_id: u8, // ue(v), value shoud be in [0, 31]
    // if( profile_idc == 100 || profile_idc == 110 ||
    //     profile_idc == 122 || profile_idc == 244 || profile_idc == 44 ||
    //     profile_idc == 83  || profile_idc == 86  || profile_idc == 118 ||
    //     profile_idc == 128 || profile_idc == 138 || profile_idc == 139 ||
    //     profile_idc == 134 || profile_idc == 135 ) {
    /// Chroma format, bit-depth, lossless bypass, and scaling-matrix parameters present only for High, 4:4:4, Scalable, and Multiview profile_idc values.
    pub profile_idc_related: Option<ProfileIdcRelated>,
    // }
    /// Bit width minus 4 of slice header frame_num (actual width is value + 4 bits, giving MaxFrameNum = 2^(value + 4)).
    pub log2_max_frame_num_minus4: u64, // ue(v)
    /// Picture order count decoding method (0 explicit LSB, 1 cycle-based delta, 2 derived from frame_num), selecting the following POC syntax.
    pub pic_order_cnt_type: u64, // ue(v)
    // if pic_order_cnt_type == 0 {
    /// Width in bits of pic_order_cnt_lsb minus four, signaled for picture order count type 0.
    pub log2_max_pic_order_cnt_lsb_minus4: Option<u64>, // ue(v)
    // } else if pic_order_cnt_type == 1 {
    /// Cycle-based picture order count offset parameters present only when pic_order_cnt_type is 1.
    pub pic_order_cnt_type_1: Option<PicOrderCntType1>,
    // }
    /// Maximum number of short-term and long-term reference frames that may be used for inter prediction.
    pub max_num_ref_frames: u64, // ue(v),
    /// Indicates whether gaps in slice header frame_num values are permitted in the coded video sequence.
    pub gaps_in_frame_num_value_allowed_flag: bool, // u(1)
    /// Coded picture width in 16-sample macroblocks minus 1 (uncropped luma width is (value + 1) * 16 samples).
    pub pic_width_in_mbs_minus1: u64, // ue(v)
    /// Coded picture height in map units minus 1 (uncropped frame height is (value + 1) * 16 * (2 - frame_mbs_only_flag) luma samples).
    pub pic_height_in_map_units_minus1: u64, // ue(v)
    /// When true, restricts the sequence to frame macroblocks only. When false, allows fields and includes mb_adaptive_frame_field_flag.
    frame_mbs_only_flag: bool, // u(1),
    // if !frame_mbs_only_flag {
    /// Enables macroblock-adaptive frame and field coding when frame-only coding is disabled. Defaults to false.
    pub mb_adaptive_frame_field_flag: Option<bool>, // u(1)
    // }
    /// Selects 8x8 motion vector derivation for B_Skip and B_Direct modes (required to be true when frame_mbs_only_flag is false).
    pub direct_8x8_inference_flag: bool, // u(1)
    /// Indicates whether the frame cropping offset parameters follow to trim the decoded frame dimensions.
    #[allow(unused)]
    frame_cropping_flag: bool, // u(1)
    // if frame_cropping_flag {
    /// Cropping offsets defining the output display rectangle, present only when frame_cropping_flag is true.
    pub frame_cropping: Option<FrameCropping>,
    // }
    /// Indicates whether Video Usability Information (VUI) parameters follow in this SPS.
    #[allow(unused)]
    vui_parameters_present_flag: bool, // u(1)
    // if vui_parameters_present_flag {
    /// Video Usability Information block (aspect ratio, colour, timing, HRD, and buffering limits), present only when vui_parameters_present_flag is true.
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
        let chroma = self.effective_chroma_format();
        let mono = chroma == ChromaFormatIdc::Monochrome;
        let independent = self.separate_colour_planes();
        if independent && chroma != ChromaFormatIdc::Chroma444 {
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
            .effective_chroma_format()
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

    /// The field as signalled. See [`Self::effective_chroma_format`] for decoding.
    pub fn get_chroma_format_idc(&self) -> Option<ChromaFormatIdc> {
        self.profile_idc_related
            .as_ref()
            .map(|v| v.chroma_format_idc)
    }

    /// H.264 §7.4.2.1.1 infers 4:2:0 when this SPS omits chroma_format_idc.
    pub fn effective_chroma_format(&self) -> ChromaFormatIdc {
        self.get_chroma_format_idc()
            .unwrap_or(ChromaFormatIdc::Chroma420)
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
