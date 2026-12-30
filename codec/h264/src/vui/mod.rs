use hrd_parameters::HrdParameters;
use wire_codec::WireSchema;

pub use codec_h26x::vui::{AspectRatioIdc, VideoFormat};

pub mod hrd_parameters;
pub mod reader;
#[cfg(test)]
mod test_vui;
pub mod writer;

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct AspectRatioInfoExtendedSAR {
    /// Horizontal component of an extended sample aspect ratio. A zero component leaves the ratio unspecified.
    #[wire(domain = Numeric)]
    pub sar_width: u16, // u(16)
    /// Vertical component of an extended sample aspect ratio. A zero component leaves the ratio unspecified.
    #[wire(domain = Numeric)]
    pub sar_height: u16, // u(16)
}

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct AspectRatioInfo {
    /// Sample aspect ratio preset code (0 unspecified, 1 square, 2 to 16 preset ratios, 255 for custom extended_sar).
    #[wire(values = AspectRatioIdc)]
    pub aspect_ratio_idc: AspectRatioIdc, // u(8), see: Table E-1 – Meaning of sample aspect ratio indicator
    // if aspect_ratio_idc == Extended_SAR {
    /// Explicit sar_width and sar_height pair present only when aspect_ratio_idc is 255 (Extended_SAR).
    #[wire(domain = Structure, rename = "extended_sar")]
    pub aspect_ratio_info_extended_sar: Option<AspectRatioInfoExtendedSAR>, // }
}

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct ColourDescription {
    /// Chromaticity coordinates code identifying the source colour primaries (for example, 1 for BT.709, 2 unspecified).
    #[wire(
        values = wire_codec::cicp::CicpColorPrimariesV4,
        reference(spec = media_standards::H264_V15, clause = "Table E-3", role = value_table),
    )]
    pub colour_primaries: u8,
    /// Opto-electronic transfer function code for the source signal (for example, 1 for BT.709, 2 unspecified).
    #[wire(
        values = wire_codec::cicp::CicpTransferCharacteristicsV4,
        reference(spec = media_standards::H264_V15, clause = "Table E-4", role = value_table),
    )]
    pub transfer_characteristics: u8,
    /// Matrix coefficients code used to derive luma and chroma signals from RGB primaries (for example, 1 for BT.709, 2 unspecified).
    #[wire(
        values = wire_codec::cicp::CicpMatrixCoefficientsV4,
        reference(spec = media_standards::H264_V15, clause = "Table E-5", role = value_table),
        note = "Codes 0, 16 and 17 require equal luma and chroma bit depths and 4:4:4 chroma.",
    )]
    pub matrix_coefficients: u8,
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
#[wire_transient(
    colour_description_present_flag,
    domain = Flag,
    doc = "Indicates whether explicit colour_primaries, transfer_characteristics, and matrix_coefficients codes follow."
)]
pub struct VideoSignalType {
    /// Source video signal representation before encoding (0 component, 1 PAL, 2 NTSC, 3 SECAM, 4 MAC, 5 unspecified).
    #[wire(values = VideoFormat)]
    pub video_format: VideoFormat, // u(3), see: Table E-2 – Meaning of video_format
    /// Selects full-range luma and chroma sample levels when true, or limited studio range when false (defaults to false).
    #[wire(domain = Flag)]
    pub video_full_range_flag: bool, // u(1)
    // colour_description_present_flag {
    /// Explicit colour primaries, transfer function, and matrix coefficients present only when colour_description_present_flag is true.
    #[wire(domain = Structure)]
    pub colour_description: Option<ColourDescription>,
}

#[derive(Debug, Clone, Copy, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct ChromaLocInfo {
    /// 4:2:0 chroma sample position index (0 to 5) relative to the luma grid for top fields and progressive frames.
    #[wire(values = codec_h26x::vui::ChromaSampleLocType)]
    pub chroma_sample_loc_type_top_field: u8, // ue(v), in [0, 5]
    /// 4:2:0 chroma sample position index (0 to 5) relative to the luma grid for bottom fields.
    #[wire(values = codec_h26x::vui::ChromaSampleLocType)]
    pub chroma_sample_loc_type_bottom_field: u8, // ue(v), in [0, 5]
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct TimingInfo {
    /// Nonzero count of timing units per clock tick. Dividing this by time_scale gives the tick duration in seconds.
    #[wire(domain = Numeric)]
    pub num_units_in_tick: u32, // u(32), in (0, )
    /// Clock units per second. For progressive video a common frame rate is time_scale / (2 * num_units_in_tick).
    #[wire(domain = Numeric)]
    pub time_scale: u32, // u(32), in (0, )
    /// When true, constrains the temporal distance between consecutive output pictures in display order to a fixed multiple of clock ticks.
    #[wire(domain = Flag)]
    pub fixed_frame_rate_flag: bool, // u(1)
}

#[derive(Debug, Clone, WireSchema)]
#[wire(spec = media_standards::H264_V15, syntax = "Annex E.1.1", semantics = "Annex E.2.1")]
pub struct BitstreamRestriction {
    /// When false, prohibits motion vectors from referencing samples outside picture boundaries (defaults to true when absent).
    #[wire(domain = Flag)]
    pub motion_vectors_over_pic_boundaries_flag: bool, // u(1),
    /// Divisor limiting the combined VCL NAL unit size of a picture in bytes. Zero disables this bound and the inferred value is 2.
    #[wire(domain = Numeric)]
    pub max_bytes_per_pic_denom: u8, // ue(v), in [0, 16]
    /// Divisor limiting the coded size of a macroblock in bits. Zero disables this bound and the inferred value is 1.
    #[wire(domain = Numeric)]
    pub max_bits_per_mb_denom: u8, // ue(v), in [0, 16]
    /// Base-2 logarithm bounding horizontal motion vector components to [-2^value, 2^value - 1] in quarter-luma-sample units.
    #[wire(domain = Numeric)]
    pub log2_max_mv_length_horizontal: u8, // ue(v), in [0, 15]
    /// Base-2 logarithm bounding vertical motion vector components to [-2^value, 2^value - 1] in quarter-luma-sample units.
    #[wire(domain = Numeric)]
    pub log2_max_mv_length_vertical: u8, // ue(v), in [0, 15]
    /// Maximum number of pictures that can precede a picture in decoding order while following it in output order (0 disables reordering).
    #[wire(domain = Numeric)]
    pub max_num_reorder_frames: u64, // ue(v), in [0, max_dec_frame_buffering]
    /// Required decoded picture buffer capacity in frame buffers (at least max_num_ref_frames and max_num_reorder_frames).
    #[wire(domain = Numeric)]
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
#[wire_transient(
    aspect_ratio_info_present_flag,
    domain = Flag,
    doc = "Indicates whether sample aspect ratio parameters (aspect_ratio_info) follow."
)]
#[wire_transient(
    overscan_info_present_flag,
    domain = Flag,
    doc = "Indicates whether overscan_appropriate_flag follows."
)]
#[wire_transient(
    video_signal_type_present_flag,
    domain = Flag,
    doc = "Indicates whether video_signal_type (format, range, and optional colour description) follows."
)]
#[wire_transient(
    chroma_loc_info_present_flag,
    domain = Flag,
    doc = "Indicates whether 4:2:0 chroma sample location indices (chroma_loc_info) follow."
)]
#[wire_transient(
    timing_info_present_flag,
    domain = Flag,
    doc = "Indicates whether clock tick and frame-rate timing parameters (timing_info) follow."
)]
#[wire_transient(
    nal_hrd_parameters_present_flag,
    domain = Flag,
    doc = "Indicates whether NAL-level HRD parameters follow."
)]
#[wire_transient(
    vcl_hrd_parameters_present_flag,
    domain = Flag,
    doc = "Indicates whether VCL-level HRD parameters follow."
)]
#[wire_transient(
    bitstream_restriction_flag,
    domain = Flag,
    doc = "Indicates whether decoded picture buffering and motion-vector restriction parameters follow."
)]
pub struct VuiParameters {
    /// Sample aspect ratio parameters present only when aspect_ratio_info_present_flag is true.
    #[wire(domain = Structure)]
    pub aspect_ratio_info: Option<AspectRatioInfo>,
    /// Indicates whether cropping the displayed picture for overscan is appropriate.
    #[wire(domain = Flag)]
    pub overscan_appropriate_flag: Option<bool>, // u(1)
    /// Video signal format, sample range, and optional colour description present only when video_signal_type_present_flag is true.
    #[wire(domain = Structure)]
    pub video_signal_type: Option<VideoSignalType>,
    /// Top-field and bottom-field 4:2:0 chroma sample locations present only when chroma_loc_info_present_flag is true.
    #[wire(domain = Structure)]
    pub chroma_loc_info: Option<ChromaLocInfo>,
    /// Clock tick duration, time scale, and fixed-frame-rate indicator present only when timing_info_present_flag is true.
    #[wire(domain = Structure)]
    pub timing_info: Option<TimingInfo>,
    /// NAL-level Hypothetical Reference Decoder parameters present only when nal_hrd_parameters_present_flag is true.
    #[wire(domain = Structure)]
    pub nal_hrd_parameters: Option<HrdParameters>,
    /// VCL-level Hypothetical Reference Decoder parameters present only when vcl_hrd_parameters_present_flag is true.
    #[wire(domain = Structure)]
    pub vcl_hrd_parameters: Option<HrdParameters>,
    // if nal_hrd_parameters_present_flag || vcl_hrd_parameters_present_flag {
    /// Enables low-delay buffering when NAL or VCL HRD parameters are present, permitting later removal of large pictures.
    #[wire(domain = Flag)]
    pub low_delay_hrd_flag: Option<bool>, // u(1)
    /// Indicates whether picture timing SEI messages include pic_struct and clock timestamp display metadata.
    #[wire(domain = Flag)]
    pub pic_struct_present_flag: bool, // u(1)
    /// Motion-vector, bitrate-density, reordering, and DPB size limits present only when bitstream_restriction_flag is true.
    #[wire(domain = Structure)]
    pub bitstream_restriction: Option<BitstreamRestriction>,
}
