//! Context-free parameter set syntax. Parameter-set activation, DPB limits
//! and relationships between different NAL units belong to a sequence parser.

use crate::{VvcCodecError, VvcCodecResult, VvcLayerId, VvcProfileTierLevel};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireSchema};

pub(crate) const MAX_TEMPORAL_ID: u8 = 6;
pub(crate) const SPS_VPS_ID_BITS: u32 = 4;
const PPS_ID_BITS: u32 = 6;
pub(crate) const MAX_PPS_ID: u8 = (1 << PPS_ID_BITS) - 1;
const MIN_DIMENSION_MULTIPLE: u64 = 8;

pub(crate) fn bounded_bits(
    b: &mut impl BitCursor,
    field: FieldSpec,
    bits: u32,
    max: u8,
) -> VvcCodecResult<u8> {
    b.try_map_bits(field, bits, |v| {
        if v > u64::from(max) {
            Err(VvcCodecError::invalid(field, v))
        } else {
            Ok(v as u8)
        }
    })
}

pub(crate) fn ue32(b: &mut impl BitCursor, field: FieldSpec) -> VvcCodecResult<u32> {
    b.try_map_ue(field, |v| {
        u32::try_from(v).map_err(|_| VvcCodecError::invalid(field, v))
    })
}

pub(crate) fn bounded_ue(b: &mut impl BitCursor, field: FieldSpec, max: u8) -> VvcCodecResult<u8> {
    b.try_map_ue(field, |v| {
        if v > u64::from(max) {
            Err(VvcCodecError::invalid(field, v))
        } else {
            Ok(v as u8)
        }
    })
}

// MinCbSizeY may impose a stronger condition once the full SPS is available.
fn dimension(b: &mut impl BitCursor, field: FieldSpec) -> VvcCodecResult<u32> {
    b.try_map_ue(field, |v| {
        if v == 0 || !v.is_multiple_of(MIN_DIMENSION_MULTIPLE) {
            return Err(VvcCodecError::invalid(field, v));
        }
        u32::try_from(v).map_err(|_| VvcCodecError::invalid(field, v))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "video_parameter_set_prefix", spec = media_standards::H266_V4, syntax = "7.3.2.3", semantics = "7.4.3.3")]
#[wire_scope(layer, doc = "First layer in the VPS.")]
pub struct VvcVpsPrefix {
    /// Nonzero identifier used by sequence parameter sets to select this VPS.
    #[wire(domain = Identifier)]
    pub vps_video_parameter_set_id: u8,
    /// Maximum number of layers in a coded video sequence minus one.
    #[wire(domain = Numeric)]
    pub vps_max_layers_minus1: u8,
    /// Maximum number of temporal sublayers in the VPS minus one.
    #[wire(domain = Numeric)]
    pub vps_max_sublayers_minus1: u8,
    /// Use the VPS maximum temporal identifier for profile, buffering and timing information.
    #[wire(domain = Flag)]
    pub vps_default_ptl_dpb_hrd_max_tid_flag: Option<bool>,
    /// All layers decode without inter-layer prediction.
    #[wire(domain = Flag)]
    pub vps_all_independent_layers_flag: Option<bool>,
    /// NAL layer identifier of the first layer in the VPS.
    #[wire(domain = Identifier)]
    pub vps_layer_id: VvcLayerId,
}

impl VvcVpsPrefix {
    pub(crate) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let vps_video_parameter_set_id =
            b.try_map_bits(f.vps_video_parameter_set_id, SPS_VPS_ID_BITS, |v| {
                if v == 0 {
                    Err(VvcCodecError::invalid(f.vps_video_parameter_set_id, v))
                } else {
                    Ok(v as u8)
                }
            })?;
        let vps_max_layers_minus1 =
            bounded_bits(b, f.vps_max_layers_minus1, 6, VvcLayerId::MAX_ASSIGNED)?;
        let vps_max_sublayers_minus1 =
            bounded_bits(b, f.vps_max_sublayers_minus1, 3, MAX_TEMPORAL_ID)?;
        let vps_default_ptl_dpb_hrd_max_tid_flag = (vps_max_layers_minus1 > 0
            && vps_max_sublayers_minus1 > 0)
            .then(|| b.bit(f.vps_default_ptl_dpb_hrd_max_tid_flag))
            .transpose()?;
        let vps_all_independent_layers_flag = (vps_max_layers_minus1 > 0)
            .then(|| b.bit(f.vps_all_independent_layers_flag))
            .transpose()?;
        let vps_layer_id = b.scope_indexed(f.layer, 0, |b| {
            // Remaining layers have strictly increasing identifiers.
            VvcLayerId::try_from(bounded_bits(
                b,
                f.vps_layer_id,
                6,
                VvcLayerId::MAX_ASSIGNED - vps_max_layers_minus1,
            )?)
        })?;
        Ok(Self {
            vps_video_parameter_set_id,
            vps_max_layers_minus1,
            vps_max_sublayers_minus1,
            vps_default_ptl_dpb_hrd_max_tid_flag,
            vps_all_independent_layers_flag,
            vps_layer_id,
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "vvc.sps_chroma_format_idc", spec = media_standards::H266_V4, clause = "6.2")]
pub enum VvcChromaFormat {
    #[inspect(label = "Monochrome")]
    Monochrome = 0,
    #[inspect(label = "4:2:0")]
    Yuv420 = 1,
    #[inspect(label = "4:2:2")]
    Yuv422 = 2,
    #[inspect(label = "4:4:4")]
    Yuv444 = 3,
}

impl VvcChromaFormat {
    pub(crate) fn decode(b: &mut impl BitCursor, field: FieldSpec) -> VvcCodecResult<Self> {
        b.try_map_bits(field, 2, |v| {
            Ok(match v {
                0 => Self::Monochrome,
                1 => Self::Yuv420,
                2 => Self::Yuv422,
                _ => Self::Yuv444,
            })
        })
    }

    pub(crate) fn units(self) -> (u32, u32) {
        match self {
            Self::Monochrome | Self::Yuv444 => (1, 1),
            Self::Yuv420 => (2, 2),
            Self::Yuv422 => (2, 1),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sps_conformance_window", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
pub struct VvcSpsWindow {
    /// Left crop offset in horizontal conformance window units.
    #[wire(domain = Numeric)]
    pub sps_conf_win_left_offset: u32,
    /// Right crop offset in horizontal conformance window units.
    #[wire(domain = Numeric)]
    pub sps_conf_win_right_offset: u32,
    /// Top crop offset in vertical conformance window units.
    #[wire(domain = Numeric)]
    pub sps_conf_win_top_offset: u32,
    /// Bottom crop offset in vertical conformance window units.
    #[wire(domain = Numeric)]
    pub sps_conf_win_bottom_offset: u32,
}

impl VvcSpsWindow {
    fn decode(
        b: &mut impl BitCursor,
        chroma: VvcChromaFormat,
        width: u32,
        height: u32,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let [left, right, top, bottom] = conformance_offsets(
            b,
            [
                f.sps_conf_win_left_offset,
                f.sps_conf_win_right_offset,
                f.sps_conf_win_top_offset,
                f.sps_conf_win_bottom_offset,
            ],
            chroma,
            width,
            height,
        )?;
        Ok(Self {
            sps_conf_win_left_offset: left,
            sps_conf_win_right_offset: right,
            sps_conf_win_top_offset: top,
            sps_conf_win_bottom_offset: bottom,
        })
    }
}

/// §§7.4.3.4–5 use the same chroma units and nonempty crop requirement.
pub(crate) fn conformance_offsets(
    b: &mut impl BitCursor,
    fields: [FieldSpec; 4],
    chroma: VvcChromaFormat,
    width: u32,
    height: u32,
) -> VvcCodecResult<[u32; 4]> {
    let (x, y) = chroma.units();
    let mut offset = |field: FieldSpec, limit: u32| {
        b.try_map_ue(field, |v| {
            if v >= u64::from(limit) {
                Err(VvcCodecError::invalid(field, v))
            } else {
                Ok(v as u32)
            }
        })
    };
    let left = offset(fields[0], width / x)?;
    let right = offset(fields[1], width / x - left)?;
    let top = offset(fields[2], height / y)?;
    let bottom = offset(fields[3], height / y - top)?;
    Ok([left, right, top, bottom])
}

/// Sample format following the optional subpicture table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sps_sample_format", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
pub struct VvcSampleFormat {
    /// Number of bits per coded sample minus eight.
    #[wire(domain = Numeric)]
    pub sps_bitdepth_minus8: u8,
    /// Enable entropy coding synchronization at coding tree unit row boundaries.
    #[wire(domain = Flag)]
    pub sps_entropy_coding_sync_enabled_flag: bool,
    /// Signal byte offsets to entry points in slice headers when applicable.
    #[wire(domain = Flag)]
    pub sps_entry_point_offsets_present_flag: bool,
    /// Number of low picture order count bits minus four.
    #[wire(domain = Numeric)]
    pub sps_log2_max_pic_order_cnt_lsb_minus4: u8,
}

impl VvcSampleFormat {
    pub(crate) const MAX_BIT_DEPTH: u8 = 16;

    pub(crate) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        Ok(Self {
            sps_bitdepth_minus8: bounded_ue(b, f.sps_bitdepth_minus8, Self::MAX_BIT_DEPTH - 8)?,
            sps_entropy_coding_sync_enabled_flag: b.bit(f.sps_entropy_coding_sync_enabled_flag)?,
            sps_entry_point_offsets_present_flag: b.bit(f.sps_entry_point_offsets_present_flag)?,
            sps_log2_max_pic_order_cnt_lsb_minus4: bounded_bits(
                b,
                f.sps_log2_max_pic_order_cnt_lsb_minus4,
                4,
                12,
            )?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "seq_parameter_set_prefix", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
#[wire_scope(
    profile_tier_level,
    doc = "Sequence profile, tier, level and constraints.",
    syntax = "7.3.3.1",
    semantics = "7.4.4.1"
)]
#[wire_transient(
    sps_ptl_dpb_hrd_params_present_flag,
    domain = Flag,
    doc = "Whether profile-tier-level and DPB syntax are present and HRD syntax may follow."
)]
#[wire_transient(
    sps_conformance_window_flag,
    domain = Flag,
    doc = "Whether conformance offsets are present."
)]
#[wire_transient(
    sps_subpic_info_present_flag,
    domain = Flag,
    doc = "Selects subpicture syntax instead of the immediate sample format."
)]
pub struct VvcSpsPrefix {
    /// Identifier used by picture parameter sets to select this SPS.
    #[wire(domain = Identifier)]
    pub sps_seq_parameter_set_id: u8,
    /// Referenced VPS identifier, or zero when the sequence uses no VPS.
    #[wire(domain = Identifier)]
    pub sps_video_parameter_set_id: u8,
    /// Maximum number of temporal sublayers in this sequence minus one.
    #[wire(domain = Numeric)]
    pub sps_max_sublayers_minus1: u8,
    /// Chroma sampling format of the coded pictures.
    #[wire(values = VvcChromaFormat)]
    pub sps_chroma_format_idc: VvcChromaFormat,
    /// Base-two logarithm of the luma coding tree unit size minus five. V4 reserves the value three.
    #[wire(domain = Numeric)]
    pub sps_log2_ctu_size_minus5: u8,
    #[wire(skip)]
    pub profile_tier_level: Option<Box<VvcProfileTierLevel>>,
    /// Allow gradual decoding refresh pictures in this sequence.
    #[wire(domain = Flag)]
    pub sps_gdr_enabled_flag: bool,
    /// Allow resampling of reference pictures for inter prediction.
    #[wire(domain = Flag)]
    pub sps_ref_pic_resampling_enabled_flag: bool,
    /// Allow picture resolution to change within a coded layer video sequence.
    #[wire(domain = Flag)]
    pub sps_res_change_in_clvs_allowed_flag: Option<bool>,
    /// Maximum coded picture width in luma samples before cropping.
    #[wire(domain = Numeric)]
    pub sps_pic_width_max_in_luma_samples: u32,
    /// Maximum coded picture height in luma samples before cropping.
    #[wire(domain = Numeric)]
    pub sps_pic_height_max_in_luma_samples: u32,
    #[wire(skip)]
    pub conformance_window: Option<VvcSpsWindow>,
    /// The context-free prefix stops before an optional subpicture grid.
    /// The complete SPS resolves the sample format after decoding that grid.
    #[wire(skip)]
    pub sample_format: Option<VvcSampleFormat>,
}

impl VvcSpsPrefix {
    pub(crate) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let sps_seq_parameter_set_id = b.u8_bits(f.sps_seq_parameter_set_id, SPS_VPS_ID_BITS)?;
        let sps_video_parameter_set_id =
            b.u8_bits(f.sps_video_parameter_set_id, SPS_VPS_ID_BITS)?;
        let sps_max_sublayers_minus1 =
            bounded_bits(b, f.sps_max_sublayers_minus1, 3, MAX_TEMPORAL_ID)?;
        let sps_chroma_format_idc = VvcChromaFormat::decode(b, f.sps_chroma_format_idc)?;
        let sps_log2_ctu_size_minus5 = bounded_bits(b, f.sps_log2_ctu_size_minus5, 2, 2)?;
        let has_ptl = b.try_map_bit(f.sps_ptl_dpb_hrd_params_present_flag, |v| {
            if !v && sps_video_parameter_set_id == 0 {
                return Err(VvcCodecError::invalid(
                    f.sps_ptl_dpb_hrd_params_present_flag,
                    v,
                ));
            }
            Ok(v)
        })?;
        let profile_tier_level = has_ptl
            .then(|| {
                b.scope(f.profile_tier_level, |b| {
                    VvcProfileTierLevel::decode(b, sps_max_sublayers_minus1).map(Box::new)
                })
            })
            .transpose()?;
        let sps_gdr_enabled_flag = b.bit(f.sps_gdr_enabled_flag)?;
        let sps_ref_pic_resampling_enabled_flag = b.bit(f.sps_ref_pic_resampling_enabled_flag)?;
        let sps_res_change_in_clvs_allowed_flag = sps_ref_pic_resampling_enabled_flag
            .then(|| b.bit(f.sps_res_change_in_clvs_allowed_flag))
            .transpose()?;
        let width = dimension(b, f.sps_pic_width_max_in_luma_samples)?;
        let height = dimension(b, f.sps_pic_height_max_in_luma_samples)?;
        let conformance_window = b
            .bit(f.sps_conformance_window_flag)?
            .then(|| VvcSpsWindow::decode(b, sps_chroma_format_idc, width, height))
            .transpose()?;
        let has_subpics = b.try_map_bit(f.sps_subpic_info_present_flag, |present| {
            if present && sps_res_change_in_clvs_allowed_flag == Some(true) {
                return Err(VvcCodecError::invalid(
                    f.sps_subpic_info_present_flag,
                    present,
                ));
            }
            Ok(present)
        })?;
        let sample_format = (!has_subpics)
            .then(|| VvcSampleFormat::decode(b))
            .transpose()?;
        Ok(Self {
            sps_seq_parameter_set_id,
            sps_video_parameter_set_id,
            sps_max_sublayers_minus1,
            sps_chroma_format_idc,
            sps_log2_ctu_size_minus5,
            profile_tier_level,
            sps_gdr_enabled_flag,
            sps_ref_pic_resampling_enabled_flag,
            sps_res_change_in_clvs_allowed_flag,
            sps_pic_width_max_in_luma_samples: width,
            sps_pic_height_max_in_luma_samples: height,
            conformance_window,
            sample_format,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "pic_parameter_set_prefix", spec = media_standards::H266_V4, syntax = "7.3.2.5", semantics = "7.4.3.5")]
pub struct VvcPpsPrefix {
    /// Identifier used by picture headers to select this PPS.
    #[wire(domain = Identifier)]
    pub pps_pic_parameter_set_id: u8,
    /// Sequence parameter set referenced by this PPS.
    #[wire(domain = Identifier)]
    pub pps_seq_parameter_set_id: u8,
    /// Each picture has multiple VCL NAL unit types when set and a single VCL type when clear.
    #[wire(domain = Flag)]
    pub pps_mixed_nalu_types_in_pic_flag: bool,
    /// Coded width in luma samples of pictures using this PPS.
    #[wire(domain = Numeric)]
    pub pps_pic_width_in_luma_samples: u32,
    /// Coded height in luma samples of pictures using this PPS.
    #[wire(domain = Numeric)]
    pub pps_pic_height_in_luma_samples: u32,
    // End of the prefix relative to its RBSP origin. Both dimensions use
    // canonical ue(v), so equal prefixes have the same length even with EPBs.
    #[wire(skip)]
    pub(crate) prefix_bits: u32,
}

impl VvcPpsPrefix {
    pub(crate) fn decode(b: &mut impl wire_codec::RbspByteCursor) -> VvcCodecResult<Self> {
        let start = b.rbsp_position();
        let f = &Self::F;
        Ok(Self {
            pps_pic_parameter_set_id: b.u8_bits(f.pps_pic_parameter_set_id, PPS_ID_BITS)?,
            pps_seq_parameter_set_id: b.u8_bits(f.pps_seq_parameter_set_id, SPS_VPS_ID_BITS)?,
            pps_mixed_nalu_types_in_pic_flag: b.bit(f.pps_mixed_nalu_types_in_pic_flag)?,
            pps_pic_width_in_luma_samples: dimension(b, f.pps_pic_width_in_luma_samples)?,
            pps_pic_height_in_luma_samples: dimension(b, f.pps_pic_height_in_luma_samples)?,
            prefix_bits: b.rbsp_position() - start,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, InspectLabel)]
#[inspect(table = "vvc.aps_params_type", spec = media_standards::H266_V4, clause = "Table 6")]
pub enum VvcApsType {
    #[inspect(value = 0, label = "ALF_APS")]
    Alf,
    #[inspect(value = 1, label = "LMCS_APS")]
    Lmcs,
    #[inspect(value = 2, label = "SCALING_APS")]
    Scaling,
    #[inspect(range = 3..=7, label = "Reserved", status = reserved)]
    Reserved(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "adaptation_parameter_set_prefix", spec = media_standards::H266_V4, syntax = "7.3.2.6", semantics = "7.4.3.6")]
pub struct VvcApsPrefix {
    /// Type of adaptation parameters carried by this APS.
    #[wire(values = VvcApsType)]
    pub aps_params_type: VvcApsType,
    /// Identifier within the selected adaptation parameter type.
    #[wire(domain = Identifier)]
    pub aps_adaptation_parameter_set_id: u8,
    /// Chroma syntax elements may be present in this APS.
    #[wire(domain = Flag)]
    pub aps_chroma_present_flag: bool,
}

impl VvcApsPrefix {
    pub(crate) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let aps_params_type = b.try_map_bits(f.aps_params_type, 3, |v| {
            Ok::<_, VvcCodecError>(match v {
                0 => VvcApsType::Alf,
                1 => VvcApsType::Lmcs,
                2 => VvcApsType::Scaling,
                v => VvcApsType::Reserved(v as u8),
            })
        })?;
        let max = match aps_params_type {
            VvcApsType::Alf | VvcApsType::Scaling => 7,
            VvcApsType::Lmcs => 3,
            VvcApsType::Reserved(_) => 31,
        };
        Ok(Self {
            aps_params_type,
            aps_adaptation_parameter_set_id: bounded_bits(
                b,
                f.aps_adaptation_parameter_set_id,
                5,
                max,
            )?,
            aps_chroma_present_flag: b.bit(f.aps_chroma_present_flag)?,
        })
    }
}
