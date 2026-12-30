//! H.265 Annex E. The stored syntax includes all temporal CPB schedules.
//! Buffering-period and picture-timing SEIs only need a projection of layer zero.

use std::num::NonZeroU32;

use codec_h26x::{
    ColourDescription, VideoSignal,
    vui::{AspectRatioIdc, ChromaSampleLocType, VideoFormat},
};
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

use crate::slice::ue;

const MAX_UE: u64 = u32::MAX as u64 - 1;
const MAX_CPB_CNT_MINUS1: u64 = 31;
const MAX_LOG2_MV_LENGTH: u64 = 15;

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
#[wire_transient(
    aspect_ratio_info_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether aspect_ratio_idc (and optional extended SAR) follows."
)]
#[wire_transient(
    overscan_info_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether overscan_appropriate_flag follows."
)]
#[wire_transient(
    video_signal_type_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether video_format, video_full_range_flag, and colour description flags follow."
)]
#[wire_transient(
    chroma_loc_info_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether top- and bottom-field 4:2:0 chroma sample siting codes follow."
)]
#[wire_transient(
    default_display_window_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether default display window cropping offsets follow."
)]
#[wire_transient(
    vui_timing_info_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether VUI clock timing, POC proportionality, and HRD presence flags follow."
)]
#[wire_transient(
    bitstream_restriction_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether bitstream restriction parameters follow."
)]
pub struct Vui {
    /// Sample aspect ratio including explicitly signaled dimensions.
    #[wire(domain = Structure)]
    pub aspect_ratio: Option<AspectRatio>,
    /// 1-bit flag indicating whether cropped pictures are suitable for overscan display (1) or should avoid overscan (0).
    #[wire(domain = Flag)]
    pub overscan_appropriate_flag: Option<bool>,
    /// Source signal format, range and optional colour primaries.
    #[wire(domain = Structure)]
    pub video_signal: Option<Signal>,
    /// Chroma sample location for top and bottom fields.
    #[wire(domain = Structure)]
    pub chroma_loc: Option<ChromaLocation>,
    /// When set, all decoded chroma samples equal the neutral value 2^(BitDepthC - 1). When clear, no value is implied.
    #[wire(domain = Flag)]
    pub neutral_chroma_indication_flag: bool,
    /// 1-bit flag indicating whether coded pictures represent fields (1) or frames (0).
    #[wire(domain = Flag)]
    pub field_seq_flag: bool,
    /// Whether picture timing SEI carries pic_struct, source_scan_type and duplicate_flag.
    #[wire(domain = Flag)]
    pub frame_field_info_present_flag: bool,
    /// Recommended display cropping offsets.
    #[wire(domain = Structure)]
    pub default_display_window: Option<DisplayWindow>,
    /// Clock parameters, POC timing and HRD syntax.
    #[wire(domain = Structure)]
    pub timing: Option<Timing>,
    /// Bitstream restriction parameters.
    #[wire(domain = Structure)]
    pub bitstream_restriction: Option<Restrictions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
pub struct AspectRatio {
    /// 8-bit sample aspect ratio indicator. Value 255 (Extended_SAR) causes sar_width and sar_height to follow.
    #[wire(values = AspectRatioIdc)]
    pub aspect_ratio_idc: AspectRatioIdc,
    /// Extended SAR dimensions for aspect_ratio_idc 255.
    #[wire(domain = Structure)]
    pub extended: Option<ExtendedSar>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
pub struct ExtendedSar {
    /// 16-bit horizontal sample aspect ratio numerator, present only when aspect_ratio_idc is 255.
    #[wire(domain = Numeric)]
    pub sar_width: u16,
    /// 16-bit vertical sample aspect ratio denominator, present only when aspect_ratio_idc is 255.
    #[wire(domain = Numeric)]
    pub sar_height: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
#[wire_transient(
    colour_description_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether colour_primaries, transfer_characteristics, and matrix_coeffs follow."
)]
pub struct Signal {
    /// 3-bit pre-coding video representation format (0 = Component, 1 = PAL, 2 = NTSC, 3 = SECAM, 4 = MAC, 5 = Unspecified).
    #[wire(values = VideoFormat)]
    pub video_format: VideoFormat,
    /// Indicates full-range sample values when set and restricted-range sample values when clear.
    #[wire(domain = Flag)]
    pub video_full_range_flag: bool,
    /// Explicit H.273 colour description.
    #[wire(domain = Structure)]
    pub colour: Option<Colour>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
pub struct Colour {
    /// 8-bit CICP colour primaries code specifying source chromaticity coordinates.
    #[wire(
        values = wire_codec::cicp::CicpColorPrimariesV4,
        reference(spec = media_standards::H265_V10, clause = "Table E.3", role = value_table),
    )]
    pub colour_primaries: u8,
    /// 8-bit CICP transfer characteristics code specifying the opto-electronic transfer function.
    #[wire(
        values = wire_codec::cicp::CicpTransferCharacteristicsV4,
        reference(spec = media_standards::H265_V10, clause = "Table E.4", role = value_table),
    )]
    pub transfer_characteristics: u8,
    /// Identifies the matrix used to derive luma and chroma from the colour components.
    #[wire(
        values = wire_codec::cicp::CicpMatrixCoefficientsV4,
        reference(spec = media_standards::H265_V10, clause = "Table E.5", role = value_table),
        note = "Codes 0, 16 and 17 require equal luma and chroma bit depths and 4:4:4 chroma.",
    )]
    pub matrix_coeffs: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
pub struct ChromaLocation {
    /// 4:2:0 chroma sample siting type for top fields or progressive frames (ue(v), 0..=5).
    #[wire(values = ChromaSampleLocType)]
    pub chroma_sample_loc_type_top_field: u8,
    /// 4:2:0 chroma sample siting type for bottom fields (ue(v), 0..=5).
    #[wire(values = ChromaSampleLocType)]
    pub chroma_sample_loc_type_bottom_field: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
pub struct DisplayWindow {
    /// Left default display window offset in SubWidthC luma-sample units (ue(v)).
    #[wire(domain = Numeric)]
    pub def_disp_win_left_offset: u32,
    /// Right default display window offset in SubWidthC luma-sample units (ue(v)).
    #[wire(domain = Numeric)]
    pub def_disp_win_right_offset: u32,
    /// Top default display window offset in SubHeightC luma-sample units (ue(v)).
    #[wire(domain = Numeric)]
    pub def_disp_win_top_offset: u32,
    /// Bottom default display window offset in SubHeightC luma-sample units (ue(v)).
    #[wire(domain = Numeric)]
    pub def_disp_win_bottom_offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
#[wire_transient(
    vui_poc_proportional_to_timing_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether POC differences are proportional to output times and vui_num_ticks_poc_diff_one_minus1 follows."
)]
#[wire_transient(
    vui_hrd_parameters_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether the VUI hrd_parameters structure follows."
)]
pub struct Timing {
    /// Non-zero 32-bit clock units per tick at vui_time_scale Hz (tick duration = vui_num_units_in_tick / vui_time_scale seconds).
    #[wire(domain = Numeric)]
    pub vui_num_units_in_tick: NonZeroU32,
    /// Non-zero 32-bit timing clock frequency in time units per second (Hz).
    #[wire(domain = Numeric)]
    pub vui_time_scale: NonZeroU32,
    /// Number of clock ticks per unit POC difference minus 1 (ue(v), ticks = value + 1).
    #[wire(domain = Numeric)]
    pub vui_num_ticks_poc_diff_one_minus1: Option<u32>,
    /// Hypothetical Reference Decoder timing, delay bit-widths, and per-sub-layer CPB schedule parameters.
    #[wire(domain = Structure)]
    pub hrd_parameters: Option<Hrd>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.1", semantics = "Annex E.3.1")]
pub struct Restrictions {
    /// 1-bit flag indicating whether all active PPSs in the sequence share identical tile boundaries and tile loop-filter settings.
    #[wire(domain = Flag)]
    pub tiles_fixed_structure_flag: bool,
    /// 1-bit flag indicating whether motion vectors may reference samples outside picture boundaries (1) or stay within them (0).
    #[wire(domain = Flag)]
    pub motion_vectors_over_pic_boundaries_flag: bool,
    /// 1-bit flag indicating whether all inter slices of a picture share identical reference picture lists (1) or may vary (0).
    #[wire(domain = Flag)]
    pub restricted_ref_pic_lists_flag: bool,
    /// Minimum spatial segmentation indicator (ue(v), 0..=4095). 0 means no bound, non-zero values cap independent spatial segment area.
    #[wire(domain = Numeric)]
    pub min_spatial_segmentation_idc: u16,
    /// Divisor limiting the combined VCL NAL unit size of a picture in bytes. Zero disables this bound.
    #[wire(domain = Numeric)]
    pub max_bytes_per_pic_denom: u8,
    /// Divisor limiting the coded bits of a coding unit based on the minimum coding unit size. Zero disables this bound.
    #[wire(domain = Numeric)]
    pub max_bits_per_min_cu_denom: u8,
    /// Horizontal motion vector bound n (0..=15). Components range from -2^n to 2^n - 1 in quarter-luma-sample units.
    #[wire(domain = Numeric)]
    pub log2_max_mv_length_horizontal: u8,
    /// Vertical motion vector bound n (0..=15). Components range from -2^n to 2^n - 1 in quarter-luma-sample units.
    #[wire(domain = Numeric)]
    pub log2_max_mv_length_vertical: u8,
}

impl Vui {
    pub(crate) fn decode(b: &mut impl BitCursor, max_layer: u32) -> WireCodecResult<Self> {
        let f = Self::F;
        let aspect_ratio = if b.bit(f.aspect_ratio_info_present_flag)? {
            let aspect_ratio_idc =
                AspectRatioIdc::from(b.u8_bits(AspectRatio::F.aspect_ratio_idc, 8)?);
            let extended = if aspect_ratio_idc == AspectRatioIdc::ExtendedSAR {
                Some(ExtendedSar {
                    sar_width: b.u16_bits(ExtendedSar::F.sar_width, 16)?,
                    sar_height: b.u16_bits(ExtendedSar::F.sar_height, 16)?,
                })
            } else {
                None
            };
            Some(AspectRatio {
                aspect_ratio_idc,
                extended,
            })
        } else {
            None
        };
        let overscan_appropriate_flag = b
            .bit(f.overscan_info_present_flag)?
            .then(|| b.bit(f.overscan_appropriate_flag))
            .transpose()?;
        let video_signal = if b.bit(f.video_signal_type_present_flag)? {
            let v = Signal::F;
            let video_format =
                b.try_map_bits(v.video_format, 3, |n| VideoFormat::try_from(n as u8))?;
            let video_full_range_flag = b.bit(v.video_full_range_flag)?;
            let colour = if b.bit(v.colour_description_present_flag)? {
                let c = Colour::F;
                Some(Colour {
                    colour_primaries: b.u8_bits(c.colour_primaries, 8)?,
                    transfer_characteristics: b.u8_bits(c.transfer_characteristics, 8)?,
                    matrix_coeffs: b.u8_bits(c.matrix_coeffs, 8)?,
                })
            } else {
                None
            };
            Some(Signal {
                video_format,
                video_full_range_flag,
                colour,
            })
        } else {
            None
        };
        let chroma_loc = if b.bit(f.chroma_loc_info_present_flag)? {
            let c = ChromaLocation::F;
            Some(ChromaLocation {
                chroma_sample_loc_type_top_field: ue(b, c.chroma_sample_loc_type_top_field, 5)?
                    as u8,
                chroma_sample_loc_type_bottom_field: ue(
                    b,
                    c.chroma_sample_loc_type_bottom_field,
                    5,
                )? as u8,
            })
        } else {
            None
        };
        let neutral_chroma_indication_flag = b.bit(f.neutral_chroma_indication_flag)?;
        let field_seq_flag = b.bit(f.field_seq_flag)?;
        let frame_field_info_present_flag = b.bit(f.frame_field_info_present_flag)?;
        let default_display_window = if b.bit(f.default_display_window_flag)? {
            let w = DisplayWindow::F;
            Some(DisplayWindow {
                def_disp_win_left_offset: ue(b, w.def_disp_win_left_offset, MAX_UE)? as u32,
                def_disp_win_right_offset: ue(b, w.def_disp_win_right_offset, MAX_UE)? as u32,
                def_disp_win_top_offset: ue(b, w.def_disp_win_top_offset, MAX_UE)? as u32,
                def_disp_win_bottom_offset: ue(b, w.def_disp_win_bottom_offset, MAX_UE)? as u32,
            })
        } else {
            None
        };
        let timing = b
            .bit(f.vui_timing_info_present_flag)?
            .then(|| Timing::decode(b, max_layer))
            .transpose()?;
        let bitstream_restriction = if b.bit(f.bitstream_restriction_flag)? {
            let r = Restrictions::F;
            Some(Restrictions {
                tiles_fixed_structure_flag: b.bit(r.tiles_fixed_structure_flag)?,
                motion_vectors_over_pic_boundaries_flag: b
                    .bit(r.motion_vectors_over_pic_boundaries_flag)?,
                restricted_ref_pic_lists_flag: b.bit(r.restricted_ref_pic_lists_flag)?,
                min_spatial_segmentation_idc: ue(b, r.min_spatial_segmentation_idc, 4095)? as u16,
                max_bytes_per_pic_denom: ue(b, r.max_bytes_per_pic_denom, 16)? as u8,
                max_bits_per_min_cu_denom: ue(b, r.max_bits_per_min_cu_denom, 16)? as u8,
                log2_max_mv_length_horizontal: ue(
                    b,
                    r.log2_max_mv_length_horizontal,
                    MAX_LOG2_MV_LENGTH,
                )? as u8,
                log2_max_mv_length_vertical: ue(
                    b,
                    r.log2_max_mv_length_vertical,
                    MAX_LOG2_MV_LENGTH,
                )? as u8,
            })
        } else {
            None
        };
        Ok(Self {
            aspect_ratio,
            overscan_appropriate_flag,
            video_signal,
            chroma_loc,
            neutral_chroma_indication_flag,
            field_seq_flag,
            frame_field_info_present_flag,
            default_display_window,
            timing,
            bitstream_restriction,
        })
    }

    pub fn signal(&self) -> Option<VideoSignal> {
        self.video_signal.map(|s| VideoSignal {
            full_range: s.video_full_range_flag,
            colour: s.colour.map(|c| ColourDescription {
                primaries: c.colour_primaries,
                transfer: c.transfer_characteristics,
                matrix: c.matrix_coeffs,
            }),
        })
    }

    pub(crate) fn sei_hrd(&self) -> Option<SeiHrd> {
        let hrd = self.timing.as_ref()?.hrd_parameters.as_ref()?;
        let common = hrd.common?;
        let layer = hrd.sub_layer.first()?;
        Some(SeiHrd {
            initial_bits: common.initial_bits,
            delays: common.delays,
            nal_hrd_parameters_present_flag: !layer.nal_sub_layer_hrd_parameters.is_empty(),
            vcl_hrd_parameters_present_flag: !layer.vcl_sub_layer_hrd_parameters.is_empty(),
            cpb_count: layer
                .nal_sub_layer_hrd_parameters
                .len()
                .max(layer.vcl_sub_layer_hrd_parameters.len()) as u32,
        })
    }
}

impl Timing {
    fn decode(b: &mut impl BitCursor, max_layer: u32) -> WireCodecResult<Self> {
        fn clock(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<NonZeroU32> {
            b.try_map_bits(field, 32, |v| {
                NonZeroU32::new(v as u32).ok_or(WireCodecError::InvalidData(
                    "zero HEVC timing clock parameter",
                ))
            })
        }
        let f = Self::F;
        Ok(Self {
            vui_num_units_in_tick: clock(b, f.vui_num_units_in_tick)?,
            vui_time_scale: clock(b, f.vui_time_scale)?,
            vui_num_ticks_poc_diff_one_minus1: if b.bit(f.vui_poc_proportional_to_timing_flag)? {
                Some(ue(b, f.vui_num_ticks_poc_diff_one_minus1, MAX_UE)? as u32)
            } else {
                None
            },
            hrd_parameters: if b.bit(f.vui_hrd_parameters_present_flag)? {
                Some(b.scope(f.hrd_parameters, |b| Hrd::decode(b, max_layer))?)
            } else {
                None
            },
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.2", semantics = "Annex E.3.2")]
pub struct SubPicture {
    /// 8-bit clock tick divisor minus 2 (sub-tick = clock tick / (value + 2)) for sub-picture CPB timing.
    #[wire(domain = Numeric)]
    pub tick_divisor_minus2: u8,
    /// 5-bit bit-width minus 1 (1..=32 bits) of decoding-unit CPB removal delay increments in picture timing SEI.
    #[wire(domain = Numeric, rename = "du_cpb_removal_delay_increment_length_minus1")]
    pub du_increment_bits: u32,
    /// 1-bit flag indicating whether sub-picture CPB removal parameters appear in picture timing SEI messages (1) or DU info SEI (0).
    #[wire(domain = Flag, rename = "sub_pic_cpb_params_in_pic_timing_sei_flag")]
    pub in_pic_timing: bool,
    /// 5-bit bit-width minus 1 (1..=32 bits) of pic_dpb_output_du_delay in picture timing SEI messages.
    #[wire(domain = Numeric, rename = "dpb_output_delay_du_length_minus1")]
    pub dpb_delay_du_bits: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.2", semantics = "Annex E.3.2")]
pub struct Delays {
    /// 5-bit bit-width minus 1 (1..=32 bits) of access-unit CPB removal delay and delay-offset fields in SEI messages.
    #[wire(domain = Numeric, rename = "au_cpb_removal_delay_length_minus1")]
    pub au_bits: u32,
    /// 5-bit bit-width minus 1 (1..=32 bits) of DPB output delay and delay-offset fields in SEI messages.
    #[wire(domain = Numeric, rename = "dpb_output_delay_length_minus1")]
    pub dpb_bits: u32,
    /// Decoding-unit timing for sub-picture HRD.
    #[wire(domain = Structure)]
    pub sub_pic: Option<SubPicture>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.2", semantics = "Annex E.3.2")]
#[wire_transient(
    sub_pic_hrd_params_present_flag,
    domain = Flag,
    doc = "1-bit flag enabling sub-picture (decoding-unit) HRD parameters, DU scale/delay lengths, and DU CPB schedules."
)]
pub struct CommonHrd {
    /// 4-bit scale exponent (2^(6 + value)) converting bit_rate_value_minus1 and bit_rate_du_value_minus1 to bits/s.
    #[wire(domain = Numeric)]
    pub bit_rate_scale: u8,
    /// 4-bit scale exponent (2^(4 + value)) converting cpb_size_value_minus1 to CPB size in bits.
    #[wire(domain = Numeric)]
    pub cpb_size_scale: u8,
    /// 4-bit scale exponent (2^(4 + value)) converting cpb_size_du_value_minus1 to sub-picture CPB size in bits.
    #[wire(domain = Numeric)]
    pub cpb_size_du_scale: Option<u8>,
    /// 5-bit bit-width minus 1 (1..=32 bits) of initial CPB removal delay and offset fields in buffering-period SEI.
    #[wire(domain = Numeric, rename = "initial_cpb_removal_delay_length_minus1")]
    pub initial_bits: u32,
    /// Delay widths shared by all sub-layers.
    #[wire(domain = Structure)]
    pub delays: Delays,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.2", semantics = "Annex E.3.2")]
#[wire_transient(
    nal_hrd_parameters_present_flag,
    domain = Flag,
    doc = "Whether NAL CPB schedules are present for every layer."
)]
#[wire_transient(
    vcl_hrd_parameters_present_flag,
    domain = Flag,
    doc = "Whether VCL CPB schedules are present for every layer."
)]
pub struct Hrd {
    /// Common HRD scales and delays if at least one schedule type is present.
    #[wire(domain = Structure)]
    pub common: Option<CommonHrd>,
    /// Per-sub-layer HRD rate flags, CPB count, and optional NAL/VCL CPB schedules, indexed by temporal sub-layer ID (0..=max).
    #[wire(domain = Structure)]
    pub sub_layer: Vec<HrdLayer>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.2", semantics = "Annex E.3.2")]
pub struct HrdLayer {
    /// 1-bit flag indicating fixed picture rate across the sequence. When 1, fixed_pic_rate_within_cvs_flag is omitted and elemental_duration_in_tc_minus1 follows.
    #[wire(domain = Flag)]
    pub fixed_pic_rate_general_flag: bool,
    /// Conditional 1-bit flag (when fixed_pic_rate_general_flag is 0) indicating fixed picture rate within each CVS.
    #[wire(domain = Flag)]
    pub fixed_pic_rate_within_cvs_flag: Option<bool>,
    /// Time between consecutive pictures at a fixed picture rate, expressed in clock ticks minus one.
    #[wire(domain = Numeric)]
    pub elemental_duration_in_tc_minus1: Option<u16>,
    /// Conditional 1-bit low-delay HRD mode flag (when picture rate is not fixed). When 1, omits cpb_cnt_minus1 and sets CPB count to 1.
    #[wire(domain = Flag)]
    pub low_delay_hrd_flag: Option<bool>,
    /// Number of CPB schedules minus one for this temporal sub-layer. A low-delay HRD infers a single schedule.
    #[wire(domain = Numeric, rename = "cpb_cnt_minus1")]
    pub unscheduled_cpb_cnt_minus1: Option<u8>,
    /// NAL-level CPB delivery schedule entry indexed by schedule index (0..cpb_count), present when nal_hrd_parameters_present_flag is 1.
    #[wire(domain = Structure)]
    pub nal_sub_layer_hrd_parameters: Vec<CpbSchedule>,
    /// VCL-level CPB delivery schedule entry indexed by schedule index (0..cpb_count), present when vcl_hrd_parameters_present_flag is 1.
    #[wire(domain = Structure)]
    pub vcl_sub_layer_hrd_parameters: Vec<CpbSchedule>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.2", semantics = "Annex E.3.2")]
pub struct CpbSchedule {
    /// Maximum CPB input bit rate mantissa minus 1 (ue(v)). Actual rate is (value + 1) * 2^(6 + bit_rate_scale) bits/s.
    #[wire(domain = Numeric)]
    pub bit_rate_value_minus1: u32,
    /// CPB buffer size mantissa minus 1 (ue(v)). Actual size is (value + 1) * 2^(4 + cpb_size_scale) bits.
    #[wire(domain = Numeric)]
    pub cpb_size_value_minus1: u32,
    /// Sub-picture HRD size and bit rate of a decoding unit.
    #[wire(domain = Structure)]
    pub decoding_unit: Option<DecodingUnit>,
    /// 1-bit flag selecting constant bit rate (1) or intermittent/variable bit rate (0) operation for this CPB schedule.
    #[wire(domain = Flag)]
    pub cbr_flag: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "Annex E.2.2", semantics = "Annex E.3.2")]
pub struct DecodingUnit {
    /// Sub-picture CPB buffer size mantissa minus 1 (ue(v)). Actual size is (value + 1) * 2^(4 + cpb_size_du_scale) bits.
    #[wire(domain = Numeric)]
    pub cpb_size_du_value_minus1: u32,
    /// Sub-picture CPB input bit rate mantissa minus 1 (ue(v)). Actual rate is (value + 1) * 2^(6 + bit_rate_scale) bits/s.
    #[wire(domain = Numeric)]
    pub bit_rate_du_value_minus1: u32,
}

/// Non-nested SEI messages use the base temporal layer's schedule counts.
pub(crate) struct SeiHrd {
    pub(crate) nal_hrd_parameters_present_flag: bool,
    pub(crate) vcl_hrd_parameters_present_flag: bool,
    pub(crate) initial_bits: u32,
    pub(crate) delays: Delays,
    pub(crate) cpb_count: u32,
}

impl CommonHrd {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let sub_pic = if b.bit(f.sub_pic_hrd_params_present_flag)? {
            let p = SubPicture::F;
            Some(SubPicture {
                tick_divisor_minus2: b.u8_bits(p.tick_divisor_minus2, 8)?,
                du_increment_bits: b.u32_bits(p.du_increment_bits, 5)? + 1,
                in_pic_timing: b.bit(p.in_pic_timing)?,
                dpb_delay_du_bits: b.u32_bits(p.dpb_delay_du_bits, 5)? + 1,
            })
        } else {
            None
        };
        let d = Delays::F;
        Ok(Self {
            bit_rate_scale: b.u8_bits(f.bit_rate_scale, 4)?,
            cpb_size_scale: b.u8_bits(f.cpb_size_scale, 4)?,
            cpb_size_du_scale: sub_pic
                .map(|_| b.u8_bits(f.cpb_size_du_scale, 4))
                .transpose()?,
            initial_bits: b.u32_bits(f.initial_bits, 5)? + 1,
            delays: Delays {
                au_bits: b.u32_bits(d.au_bits, 5)? + 1,
                dpb_bits: b.u32_bits(d.dpb_bits, 5)? + 1,
                sub_pic,
            },
        })
    }
}

impl Hrd {
    fn decode(b: &mut impl BitCursor, max_layer: u32) -> WireCodecResult<Self> {
        let f = Self::F;
        let nal = b.bit(f.nal_hrd_parameters_present_flag)?;
        let vcl = b.bit(f.vcl_hrd_parameters_present_flag)?;
        let common = (nal || vcl).then(|| CommonHrd::decode(b)).transpose()?;
        // Fixed-rate syntax is present even when there are no CPB tables.
        // The SPS has already limited the highest temporal layer to six.
        let mut sub_layer = Vec::with_capacity(max_layer as usize + 1);
        for i in 0..=max_layer {
            sub_layer.push(b.scope_indexed(f.sub_layer, i, |b| {
                HrdLayer::decode(
                    b,
                    nal,
                    vcl,
                    common.is_some_and(|c| c.delays.sub_pic.is_some()),
                )
            })?);
        }
        Ok(Self { common, sub_layer })
    }
}

impl HrdLayer {
    fn decode(
        b: &mut impl BitCursor,
        nal: bool,
        vcl: bool,
        sub_pic: bool,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let fixed_pic_rate_general_flag = b.bit(f.fixed_pic_rate_general_flag)?;
        let fixed_pic_rate_within_cvs_flag = (!fixed_pic_rate_general_flag)
            .then(|| b.bit(f.fixed_pic_rate_within_cvs_flag))
            .transpose()?;
        let fixed = fixed_pic_rate_within_cvs_flag.unwrap_or(true);
        let elemental_duration_in_tc_minus1 = if fixed {
            Some(ue(b, f.elemental_duration_in_tc_minus1, 2047)? as u16)
        } else {
            None
        };
        let low_delay_hrd_flag = (!fixed).then(|| b.bit(f.low_delay_hrd_flag)).transpose()?;
        let cpb_cnt_minus1 = if low_delay_hrd_flag == Some(true) {
            None
        } else {
            Some(ue(b, f.unscheduled_cpb_cnt_minus1, MAX_CPB_CNT_MINUS1)? as u8)
        };
        let count = u32::from(cpb_cnt_minus1.unwrap_or(0)) + 1;
        let mut schedules = |present, scope| -> WireCodecResult<Vec<CpbSchedule>> {
            if !present {
                return Ok(Vec::new());
            }
            let mut entries = Vec::with_capacity(count as usize);
            for i in 0..count {
                entries.push(b.scope_indexed(scope, i, |b| CpbSchedule::decode(b, sub_pic))?);
            }
            Ok(entries)
        };
        Ok(Self {
            fixed_pic_rate_general_flag,
            fixed_pic_rate_within_cvs_flag,
            elemental_duration_in_tc_minus1,
            low_delay_hrd_flag,
            unscheduled_cpb_cnt_minus1: if nal || vcl { None } else { cpb_cnt_minus1 },
            nal_sub_layer_hrd_parameters: schedules(nal, f.nal_sub_layer_hrd_parameters)?,
            vcl_sub_layer_hrd_parameters: schedules(vcl, f.vcl_sub_layer_hrd_parameters)?,
        })
    }
}

impl CpbSchedule {
    fn decode(b: &mut impl BitCursor, sub_pic: bool) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            bit_rate_value_minus1: ue(b, f.bit_rate_value_minus1, MAX_UE)? as u32,
            cpb_size_value_minus1: ue(b, f.cpb_size_value_minus1, MAX_UE)? as u32,
            decoding_unit: if sub_pic {
                let d = DecodingUnit::F;
                Some(DecodingUnit {
                    cpb_size_du_value_minus1: ue(b, d.cpb_size_du_value_minus1, MAX_UE)? as u32,
                    bit_rate_du_value_minus1: ue(b, d.bit_rate_du_value_minus1, MAX_UE)? as u32,
                })
            } else {
                None
            },
            cbr_flag: b.bit(f.cbr_flag)?,
        })
    }
}
#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, BitWrite, MsbBitWriter, NodeStatus, inspect_rbsp};

    use super::*;
    use crate::slice::SliceSps;

    #[test]
    fn both_motion_vector_bounds_use_the_same_inclusive_limit() {
        use wire_codec::{MsbBitReader, SyntaxValue};

        // Only bitstream_restriction_flag is set. The three restriction flags
        // are 010, followed by three ue(0) codes and the two motion bounds.
        for (bytes, limit, consumed) in [
            (&[0x00, 0x57, 0xc0][..], 0, 18),
            (&[0x00, 0x57, 0x08, 0x04, 0x00][..], 15, 34),
        ] {
            let mut reader = MsbBitReader::new(bytes);
            let plain = Vui::decode(&mut reader, 0).unwrap();
            let report = inspect_rbsp(SliceSps::F.vui_parameters, bytes, |b| Vui::decode(b, 0));
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(reader.position_bits(), consumed);
            assert_eq!(
                report.tree.root().unwrap().span.effective_bits as usize,
                consumed
            );
            let bounds = plain.bitstream_restriction.unwrap();
            assert_eq!(bounds.log2_max_mv_length_horizontal, limit);
            assert_eq!(bounds.log2_max_mv_length_vertical, limit);
        }

        for (bytes, field, start, consumed) in [
            (
                [0x00, 0x57, 0x08, 0x84, 0x00],
                "log2_max_mv_length_horizontal",
                BitPos::new(2, 0),
                25,
            ),
            (
                [0x00, 0x57, 0x08, 0x04, 0x40],
                "log2_max_mv_length_vertical",
                BitPos::new(3, 1),
                34,
            ),
        ] {
            let mut reader = MsbBitReader::new(&bytes);
            let plain = Vui::decode(&mut reader, 0);
            let report = inspect_rbsp(SliceSps::F.vui_parameters, &bytes, |b| Vui::decode(b, 0));
            for result in [plain, report.parsed] {
                assert!(
                    matches!(result, Err(WireCodecError::Malformed(ref reason)) if reason == &format!("{field} exceeds 15"))
                );
            }
            assert_eq!(reader.position_bits(), consumed);
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, SyntaxValue::UInt(16));
            assert_eq!(node.span.start, start);
            assert_eq!(node.span.effective_bits, 9);
            assert_eq!(report.tree.node_at_bit(start), BitHit::Node(node.id));
        }
    }

    #[test]
    fn an_invalid_vui_invalidates_the_active_sps_without_losing_the_prefix() {
        use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind};
        use wire_codec::{WireDecode, WireInspect};

        use crate::{nalu::HevcNalUnit, params::HevcSps, slice::HevcParameterSets};

        // 64x64 Main SPS 0. Both bounds are ue(15), after three escape bytes.
        let mut bytes = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 3, 0, 0xb0, 0, 0, 3, 0, 0, 3, 0, 0x78, 0xa0, 0x20,
            0x81, 0x05, 0x94, 0xbf, 0xc2, 0x20, 0x0a, 0xe1, 0x00, 0x82,
        ];
        let nal = HevcNalUnit::decode_exact(&bytes[..]).unwrap();
        let sps = HevcSps::from_complete_ebsp(&nal.payload).unwrap();
        assert_eq!(HevcSps::inspect_slice(&bytes).parsed.unwrap(), sps);
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe(&nal));
        let before = sets.clone();

        bytes[28] = 0x10; // Only change the horizontal bound to ue(16).
        let invalid = HevcNalUnit::decode_exact(&bytes[..]).unwrap();
        assert_eq!(HevcSps::from_nalu(&invalid).unwrap(), sps);
        assert!(HevcSps::from_complete_ebsp(&invalid.payload).is_err());
        let report = HevcSps::inspect_slice(&bytes);
        assert!(report.parsed.is_err());
        let field = report
            .tree
            .find_by_path("sps_rbsp.vui_parameters.log2_max_mv_length_horizontal")
            .unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.start, BitPos::new(27, 3));
        let key = ParameterKey::new(ParameterKind::Sps, 0);
        assert!(sets.observe_with(&invalid, |effect| assert_eq!(
            effect,
            ParameterEffect::Invalidated(key)
        )));
        assert!(sets.vui(sps.sps_id).is_none());
        assert!(before.vui(sps.sps_id).is_some());
    }

    #[test]
    fn display_metadata_and_restrictions_do_not_imply_delay_fields() {
        let mut b = MsbBitWriter::new();
        b.write_bit(true); // extended SAR
        b.write_bits(8, 255).unwrap();
        b.write_bits(16, 4).unwrap();
        b.write_bits(16, 3).unwrap();
        b.write_bits(2, 0b10).unwrap(); // overscan present
        b.write_bits(6, 0b110111).unwrap(); // full range, colour description
        b.write_bytes(&[9, 16, 9]).unwrap();
        b.write_bit(true); // chroma location
        b.write_ue(1).unwrap();
        b.write_ue(2).unwrap();
        b.write_bits(4, 0b0011).unwrap(); // frame info and default window
        for offset in [0, 1, 2, 3] {
            b.write_ue(offset).unwrap();
        }
        b.write_bit(true); // timing clock
        b.write_bits(32, 1).unwrap();
        b.write_bits(32, 50).unwrap();
        b.write_bit(true);
        b.write_ue(1).unwrap();
        b.write_bit(true); // HRD with neither NAL nor VCL CPB
        b.write_bits(4, 0b0001).unwrap(); // general rate unset, fixed in CVS
        b.write_ue(1).unwrap();
        b.write_ue(0).unwrap();
        b.write_bits(4, 0b1101).unwrap(); // bitstream restrictions
        for value in [100, 3, 1, 15, 12] {
            b.write_ue(value).unwrap();
        }
        let bits = b.bits_written();
        let bytes = b.into_ebsp_bytes();
        let report = inspect_rbsp(SliceSps::F.vui_parameters, &bytes, |b| Vui::decode(b, 0));
        let vui = report.parsed.unwrap();
        assert_eq!(
            vui.signal(),
            Some(VideoSignal {
                full_range: true,
                colour: Some(ColourDescription {
                    primaries: 9,
                    transfer: 16,
                    matrix: 9
                }),
            })
        );
        assert!(vui.frame_field_info_present_flag);
        assert!(vui.sei_hrd().is_none());
        let sar = vui.aspect_ratio.unwrap().extended.unwrap();
        assert_eq!((sar.sar_width, sar.sar_height), (4, 3));
        assert_eq!(vui.overscan_appropriate_flag, Some(false));
        assert_eq!(
            vui.chroma_loc.unwrap().chroma_sample_loc_type_bottom_field,
            2
        );
        assert_eq!(
            vui.default_display_window
                .unwrap()
                .def_disp_win_bottom_offset,
            3
        );
        assert_eq!(
            vui.bitstream_restriction
                .unwrap()
                .min_spatial_segmentation_idc,
            100
        );
        let timing = vui.timing.unwrap();
        assert_eq!(
            (
                timing.vui_num_units_in_tick.get(),
                timing.vui_time_scale.get()
            ),
            (1, 50)
        );
        assert_eq!(timing.vui_num_ticks_poc_diff_one_minus1, Some(1));
        let hrd = timing.hrd_parameters.unwrap();
        assert!(hrd.common.is_none());
        assert_eq!(hrd.sub_layer[0].elemental_duration_in_tc_minus1, Some(1));
        assert_eq!(hrd.sub_layer[0].unscheduled_cpb_cnt_minus1, Some(0));
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(tree.root().unwrap().span.effective_bits as usize, bits);
        for (field, label) in [
            ("aspect_ratio_idc", "Extended_SAR"),
            ("video_format", "Unspecified"),
            ("chroma_sample_loc_type_top_field", "Centre"),
            ("chroma_sample_loc_type_bottom_field", "TopLeft"),
        ] {
            let node = tree.find_by_path(field).unwrap();
            assert_eq!(node.value_info().unwrap().label, label);
            assert!(
                node.semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::H265_V10)
            );
        }
        for (i, field) in [
            "colour_primaries",
            "transfer_characteristics",
            "matrix_coeffs",
        ]
        .into_iter()
        .enumerate()
        {
            let node = tree.find_by_path(field).unwrap();
            let start = 6 + i;
            assert_eq!(node.span.start, BitPos::new(start as u32, 1));
            assert_eq!(node.span.end, BitPos::new(start as u32 + 1, 1));
            assert_eq!(node.span.effective_bits, 8);
            assert_eq!(
                node.value_info().unwrap().label,
                ["BT.2020", "PQ (SMPTE 2084)", "BT.2020 NCL"][i]
            );
            assert!(
                node.semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::H273_V4)
            );
            assert_eq!(
                tree.node_at_bit(BitPos::new(start as u32 + 1, 0)),
                BitHit::Node(node.id)
            );
            let cut = inspect_rbsp(SliceSps::F.vui_parameters, &bytes[..start + 1], |b| {
                Vui::decode(b, 0)
            });
            assert!(cut.parsed.is_err());
            let partial = cut.tree.find_by_path(field).unwrap();
            assert_eq!(partial.status, NodeStatus::Truncated);
            assert!(partial.value_info().is_none());
            assert_eq!(partial.span.start, node.span.start);
        }
        for (field, value) in [
            ("sar_width", 4),
            ("colour_primaries", 9),
            ("transfer_characteristics", 16),
            ("matrix_coeffs", 9),
            ("def_disp_win_bottom_offset", 3),
            ("vui_num_ticks_poc_diff_one_minus1", 1),
            ("elemental_duration_in_tc_minus1", 1),
            ("log2_max_mv_length_vertical", 12),
        ] {
            assert_eq!(
                tree.find_by_path(field).unwrap().value,
                wire_codec::SyntaxValue::UInt(value)
            );
        }
    }
}
