use hrd_parameters::HrdParameters;
use wire_codec::WireSchema;

use crate::errors::H264CodecError;

pub mod hrd_parameters;
pub mod reader;
#[cfg(test)]
mod test_vui;
pub mod writer;

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct AspectRatioInfoExtendedSAR {
    /// Horizontal component of an extended sample aspect ratio. A zero component leaves the ratio unspecified.
    pub sar_width: u16, // u(16)
    /// Vertical component of an extended sample aspect ratio. A zero component leaves the ratio unspecified.
    pub sar_height: u16, // u(16)
}

/// @see: Table E-1 – Meaning of sample aspect ratio indicator
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AspectRatioIdc {
    Unspecified = 0,
    Square = 1,
    Ratio12_11 = 2,
    Ratio10_11 = 3,
    Ratio16_11 = 4,
    Ratio40_30 = 5,
    Ratio24_11 = 6,
    Ratio20_11 = 7,
    Ratio32_11 = 8,
    Ratio80_33 = 9,
    Ratio18_11 = 10,
    Ratio15_11 = 11,
    Ratio64_33 = 12,
    Ratio160_99 = 13,
    Ratio4_3 = 14,
    Ratio3_2 = 15,
    Ratio2_1 = 16,
    Reserved(u8),
    ExtendedSAR = 255,
}

impl From<u8> for AspectRatioIdc {
    fn from(value: u8) -> Self {
        match value {
            0 => AspectRatioIdc::Unspecified,
            1 => AspectRatioIdc::Square,
            2 => AspectRatioIdc::Ratio12_11,
            3 => AspectRatioIdc::Ratio10_11,
            4 => AspectRatioIdc::Ratio16_11,
            5 => AspectRatioIdc::Ratio40_30,
            6 => AspectRatioIdc::Ratio24_11,
            7 => AspectRatioIdc::Ratio20_11,
            8 => AspectRatioIdc::Ratio32_11,
            9 => AspectRatioIdc::Ratio80_33,
            10 => AspectRatioIdc::Ratio18_11,
            11 => AspectRatioIdc::Ratio15_11,
            12 => AspectRatioIdc::Ratio64_33,
            13 => AspectRatioIdc::Ratio160_99,
            14 => AspectRatioIdc::Ratio4_3,
            15 => AspectRatioIdc::Ratio3_2,
            16 => AspectRatioIdc::Ratio2_1,
            255 => AspectRatioIdc::ExtendedSAR,
            reserved => AspectRatioIdc::Reserved(reserved),
        }
    }
}

impl From<AspectRatioIdc> for u8 {
    fn from(value: AspectRatioIdc) -> Self {
        match value {
            AspectRatioIdc::Unspecified => 0,
            AspectRatioIdc::Square => 1,
            AspectRatioIdc::Ratio12_11 => 2,
            AspectRatioIdc::Ratio10_11 => 3,
            AspectRatioIdc::Ratio16_11 => 4,
            AspectRatioIdc::Ratio40_30 => 5,
            AspectRatioIdc::Ratio24_11 => 6,
            AspectRatioIdc::Ratio20_11 => 7,
            AspectRatioIdc::Ratio32_11 => 8,
            AspectRatioIdc::Ratio80_33 => 9,
            AspectRatioIdc::Ratio18_11 => 10,
            AspectRatioIdc::Ratio15_11 => 11,
            AspectRatioIdc::Ratio64_33 => 12,
            AspectRatioIdc::Ratio160_99 => 13,
            AspectRatioIdc::Ratio4_3 => 14,
            AspectRatioIdc::Ratio3_2 => 15,
            AspectRatioIdc::Ratio2_1 => 16,
            AspectRatioIdc::ExtendedSAR => 255,
            AspectRatioIdc::Reserved(value) => value,
        }
    }
}

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct AspectRatioInfo {
    /// Sample aspect ratio preset code (0 unspecified, 1 square, 2 to 16 preset ratios, 255 for custom extended_sar).
    pub aspect_ratio_idc: AspectRatioIdc, // u(8), see: Table E-1 – Meaning of sample aspect ratio indicator
    // if aspect_ratio_idc == Extended_SAR {
    /// Explicit sar_width and sar_height pair present only when aspect_ratio_idc is 255 (Extended_SAR).
    #[wire(rename = "extended_sar")]
    pub aspect_ratio_info_extended_sar: Option<AspectRatioInfoExtendedSAR>, // }
}

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct ColourDescription {
    /// Chromaticity coordinates code identifying the source colour primaries (for example, 1 for BT.709, 2 unspecified).
    pub colour_primaries: u8, // u(8), see: Table E-3 – Colour primaries interpretation using colour_primaries syntax element
    /// Opto-electronic transfer function code for the source signal (for example, 1 for BT.709, 2 unspecified).
    pub transfer_characteristics: u8, // u(8), see: Table E-4 – Transfer characteristics interpretation using transfer_characteristics syntax element
    /// Matrix coefficients code used to derive luma and chroma signals from RGB primaries (for example, 1 for BT.709, 2 unspecified).
    pub matrix_coefficients: u8, // u(8), see: Table E-5 – Matrix coefficients interpretation using the matrix_coefficients syntax element
}

/// @see: Table E-2 – Meaning of video_format
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormat {
    Component = 0,
    PAL = 1,
    NTSC = 2,
    SECAM = 3,
    MAC = 4,
    Unspecified = 5,
    Reserved6 = 6,
    Reserved7 = 7,
}

impl TryFrom<u8> for VideoFormat {
    type Error = H264CodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(VideoFormat::Component),
            1 => Ok(VideoFormat::PAL),
            2 => Ok(VideoFormat::NTSC),
            3 => Ok(VideoFormat::SECAM),
            4 => Ok(VideoFormat::MAC),
            5 => Ok(VideoFormat::Unspecified),
            6 => Ok(VideoFormat::Reserved6),
            7 => Ok(VideoFormat::Reserved7),
            _ => Err(H264CodecError::UnknownVideoFormat(value)),
        }
    }
}

impl From<VideoFormat> for u8 {
    fn from(value: VideoFormat) -> Self {
        match value {
            VideoFormat::Component => 0,
            VideoFormat::PAL => 1,
            VideoFormat::NTSC => 2,
            VideoFormat::SECAM => 3,
            VideoFormat::MAC => 4,
            VideoFormat::Unspecified => 5,
            VideoFormat::Reserved6 => 6,
            VideoFormat::Reserved7 => 7,
        }
    }
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct VideoSignalType {
    /// Source video signal representation before encoding (0 component, 1 PAL, 2 NTSC, 3 SECAM, 4 MAC, 5 unspecified).
    pub video_format: VideoFormat, // u(3), see: Table E-2 – Meaning of video_format
    /// Selects full-range luma and chroma sample levels when true, or limited studio range when false (defaults to false).
    pub video_full_range_flag: bool, // u(1)
    /// Indicates whether explicit colour_primaries, transfer_characteristics, and matrix_coefficients codes follow.
    #[allow(unused)]
    pub(crate) colour_description_present_flag: bool, // u(1)
    // colour_description_present_flag {
    /// Explicit colour primaries, transfer function, and matrix coefficients present only when colour_description_present_flag is true.
    pub colour_description: Option<ColourDescription>,
    // }
}

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct ChromaLocInfo {
    /// 4:2:0 chroma sample position index (0 to 5) relative to the luma grid for top fields and progressive frames.
    pub chroma_sample_loc_type_top_field: u8, // ue(v), in [0, 5]
    /// 4:2:0 chroma sample position index (0 to 5) relative to the luma grid for bottom fields.
    pub chroma_sample_loc_type_bottom_field: u8, // ue(v), in [0, 5]
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct TimingInfo {
    /// Nonzero count of timing units per clock tick. Dividing this by time_scale gives the tick duration in seconds.
    pub num_units_in_tick: u32, // u(32), in (0, )
    /// Clock units per second. For progressive video a common frame rate is time_scale / (2 * num_units_in_tick).
    pub time_scale: u32, // u(32), in (0, )
    /// When true, constrains the temporal distance between consecutive output pictures in display order to a fixed multiple of clock ticks.
    pub fixed_frame_rate_flag: bool, // u(1)
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct BitstreamRestriction {
    /// When false, prohibits motion vectors from referencing samples outside picture boundaries (defaults to true when absent).
    pub motion_vectors_over_pic_boundaries_flag: bool, // u(1),
    /// Divisor limiting the combined VCL NAL unit size of a picture in bytes. Zero disables this bound and the inferred value is 2.
    pub max_bytes_per_pic_denom: u8, // ue(v), in [0, 16]
    /// Divisor limiting the coded size of a macroblock in bits. Zero disables this bound and the inferred value is 1.
    pub max_bits_per_mb_denom: u8, // ue(v), in [0, 16]
    /// Base-2 logarithm bounding horizontal motion vector components to [-2^value, 2^value - 1] in quarter-luma-sample units.
    pub log2_max_mv_length_horizontal: u8, // ue(v), in [0, 15]
    /// Base-2 logarithm bounding vertical motion vector components to [-2^value, 2^value - 1] in quarter-luma-sample units.
    pub log2_max_mv_length_vertical: u8, // ue(v), in [0, 15]
    /// Maximum number of pictures that can precede a picture in decoding order while following it in output order (0 disables reordering).
    pub max_num_reorder_frames: u64, // ue(v), in [0, max_dec_frame_buffering]
    /// Required decoded picture buffer capacity in frame buffers (at least max_num_ref_frames and max_num_reorder_frames).
    pub max_dec_frame_buffering: u64, // ue(v)
}

/// VUI parameters.
#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
#[wire(name = "h264_vui_parameters")]
#[wire_scope(
    rbsp,
    doc = "RBSP bitstream of standalone VUI parameters after emulation-prevention removal."
)]
pub struct VuiParameters {
    /// Indicates whether sample aspect ratio parameters (aspect_ratio_info) follow.
    #[allow(unused)]
    pub(crate) aspect_ratio_info_present_flag: bool, // u(1)
    // if aspect_ratio_info_present_flag {
    /// Sample aspect ratio parameters present only when aspect_ratio_info_present_flag is true.
    pub aspect_ratio_info: Option<AspectRatioInfo>,
    // }
    /// Indicates whether overscan_appropriate_flag follows.
    #[allow(unused)]
    pub(crate) overscan_info_present_flag: bool, // u(1)
    // if overscan_info_present_flag {
    /// Indicates whether cropping the displayed picture for overscan is appropriate.
    pub overscan_appropriate_flag: Option<bool>, // u(1)
    // }
    /// Indicates whether video_signal_type (format, range, and optional colour description) follows.
    #[allow(unused)]
    pub(crate) video_signal_type_present_flag: bool, // u(1)
    // if video_signal_type_present_flag {
    /// Video signal format, sample range, and optional colour description present only when video_signal_type_present_flag is true.
    pub video_signal_type: Option<VideoSignalType>,
    // }
    /// Indicates whether 4:2:0 chroma sample location indices (chroma_loc_info) follow.
    #[allow(unused)]
    pub(crate) chroma_loc_info_present_flag: bool, // u(1)
    // if chroma_loc_info_present_flag {
    /// Top-field and bottom-field 4:2:0 chroma sample locations present only when chroma_loc_info_present_flag is true.
    pub chroma_loc_info: Option<ChromaLocInfo>,
    // }
    /// Indicates whether clock tick and frame-rate timing parameters (timing_info) follow.
    #[allow(unused)]
    pub(crate) timing_info_present_flag: bool, // u(1)
    // if timing_info_present_flag {
    /// Clock tick duration, time scale, and fixed-frame-rate indicator present only when timing_info_present_flag is true.
    pub timing_info: Option<TimingInfo>,
    // }
    /// Indicates whether NAL-level HRD parameters follow.
    #[allow(unused)]
    pub(crate) nal_hrd_parameters_present_flag: bool, // u(1)
    // if nal_hrd_parameters_present_flag {
    /// NAL-level Hypothetical Reference Decoder parameters present only when nal_hrd_parameters_present_flag is true.
    pub nal_hrd_parameters: Option<HrdParameters>,
    // }
    /// Indicates whether VCL-level HRD parameters follow.
    #[allow(unused)]
    pub(crate) vcl_hrd_parameters_present_flag: bool, // u(1)
    // if vcl_hrd_parameters_present_flag {
    /// VCL-level Hypothetical Reference Decoder parameters present only when vcl_hrd_parameters_present_flag is true.
    pub vcl_hrd_parameters: Option<HrdParameters>,
    // }
    // if nal_hrd_parameters_present_flag || vcl_hrd_parameters_present_flag {
    /// Enables low-delay buffering when NAL or VCL HRD parameters are present, permitting later removal of large pictures.
    pub low_delay_hrd_flag: Option<bool>, // u(1)
    // }
    /// Indicates whether picture timing SEI messages include pic_struct and clock timestamp display metadata.
    pub pic_struct_present_flag: bool, // u(1)
    /// Indicates whether decoded picture buffering and motion-vector restriction parameters follow.
    #[allow(unused)]
    pub(crate) bitstream_restriction_flag: bool, // u(1)
    // if bitstream_restriction_flag {
    /// Motion-vector, bitrate-density, reordering, and DPB size limits present only when bitstream_restriction_flag is true.
    pub bitstream_restriction: Option<BitstreamRestriction>,
    // }
}
