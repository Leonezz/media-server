//! Context-free H.274 V4 prefix syntax. Cancellation is the absence of
//! new parameters in the corresponding VvcSeiPayload variant. Persistence,
//! active parameter sets and applicability belong to the picture owner.

use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema,
    cicp::CicpTransferCharacteristics,
};

use super::MAX_SUBLAYERS;
use crate::vui::AspectRatioIdc;

// H.274 §8.9.2 forbids just the common endpoint of the two specified
// ranges. Out-of-range values individually mean unspecified.
pub(super) fn mastering_display(
    b: &mut impl BitCursor,
) -> WireCodecResult<crate::MasteringDisplay> {
    let display = crate::mastering_display(b)?;
    if display.max_display_mastering_luminance == 50_000
        && display.min_display_mastering_luminance == 50_000
    {
        return Err(b.field_error(
            crate::MasteringDisplay::F.min_display_mastering_luminance,
            WireCodecError::InvalidData("both mastering display luminance bounds equal 50000"),
        ));
    }
    Ok(display)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "parameter_sets_inclusion_indication", spec = media_standards::H274_V4, syntax = "8.7.1", semantics = "8.7.2")]
pub struct VvcParameterSetsInclusion {
    /// Parameter sets are available within this CLVS under the specified switching constraints.
    #[wire(domain = Flag)]
    pub psii_self_contained_clvs_flag: bool,
}

impl VvcParameterSetsInclusion {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        Ok(Self {
            psii_self_contained_clvs_flag: b.bit(Self::F.psii_self_contained_clvs_flag)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "alternative_transfer_characteristics", spec = media_standards::H274_V4, syntax = "8.12.1", semantics = "8.12.2")]
pub struct VvcAlternativeTransfer {
    /// Preferred transfer function in place of the VUI transfer characteristics.
    #[wire(
        values = wire_codec::cicp::CicpTransferCharacteristicsV4,
        reference(spec = media_standards::H273_V4, clause = "Table 3", role = value_table),
    )]
    pub preferred_transfer_characteristics: CicpTransferCharacteristics,
}

impl VvcAlternativeTransfer {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let preferred_transfer_characteristics =
            b.try_map_bits(Self::F.preferred_transfer_characteristics, 8, |v| {
                CicpTransferCharacteristics::from_u8_opt(v as u8).ok_or(
                    WireCodecError::InvalidData("forbidden H.273 transfer characteristics"),
                )
            })?;
        Ok(Self {
            preferred_transfer_characteristics,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "ambient_viewing_environment", spec = media_standards::H274_V4, syntax = "8.13.1", semantics = "8.13.2")]
pub struct VvcAmbientViewing {
    /// Environmental illuminance of the nominal viewing environment.
    #[wire(domain = Numeric, unit = "0.0001 lux")]
    pub ambient_illuminance: u32,
    /// CIE 1931 x coordinate of ambient light.
    #[wire(domain = Numeric, unit = "0.00002")]
    pub ambient_light_x: u16,
    /// CIE 1931 y coordinate of ambient light.
    #[wire(domain = Numeric, unit = "0.00002")]
    pub ambient_light_y: u16,
}

impl VvcAmbientViewing {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let coordinate = |v| {
            const MAX_COORDINATE: u64 = 50_000;
            (v <= MAX_COORDINATE)
                .then_some(v as u16)
                .ok_or(WireCodecError::InvalidData(
                    "ambient light coordinate exceeds 50000",
                ))
        };
        Ok(Self {
            ambient_illuminance: b.try_map_bits(f.ambient_illuminance, 32, |v| {
                (v != 0)
                    .then_some(v as u32)
                    .ok_or(WireCodecError::InvalidData("zero ambient illuminance"))
            })?,
            ambient_light_x: b.try_map_bits(f.ambient_light_x, 16, coordinate)?,
            ambient_light_y: b.try_map_bits(f.ambient_light_y, 16, coordinate)?,
        })
    }
}

/// Signed nominal content coordinates are distinct from the mastering display primaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "content_colour_primary", spec = media_standards::H274_V4, syntax = "8.14.1", semantics = "8.14.2")]
pub struct VvcContentPrimary {
    /// CIE 1931 x coordinate of the content primary.
    #[wire(domain = Numeric, unit = "0.00002")]
    pub ccv_primaries_x: i32,
    /// CIE 1931 y coordinate of the content primary.
    #[wire(domain = Numeric, unit = "0.00002")]
    pub ccv_primaries_y: i32,
}

pub(super) fn signed_in_range(
    b: &mut impl BitCursor,
    field: FieldSpec,
    range: std::ops::RangeInclusive<i32>,
) -> WireCodecResult<i32> {
    let value = b.signed_bits(field, 32)? as i32;
    if !range.contains(&value) {
        return Err(b.field_error(
            field,
            WireCodecError::InvalidData("signed SEI value out of range"),
        ));
    }
    Ok(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "content_colour_volume", spec = media_standards::H274_V4, syntax = "8.14.1", semantics = "8.14.2")]
#[wire_transient(
    ccv_cancel_flag,
    domain = Flag,
    doc = "Cancels previously persistent content colour volume information."
)]
#[wire_transient(
    ccv_primaries_present_flag,
    domain = Flag,
    doc = "Three content primary coordinate pairs follow."
)]
#[wire_transient(
    ccv_min_luminance_value_present_flag,
    domain = Flag,
    doc = "A minimum luminance value follows."
)]
#[wire_transient(
    ccv_max_luminance_value_present_flag,
    domain = Flag,
    doc = "A maximum luminance value follows."
)]
#[wire_transient(
    ccv_avg_luminance_value_present_flag,
    domain = Flag,
    doc = "An average luminance value follows."
)]
pub struct VvcContentColourVolume {
    /// The volume persists beyond the current picture in output order.
    #[wire(domain = Flag)]
    pub ccv_persistence_flag: bool,
    /// Reserved bits ignored by decoders.
    #[wire(domain = Reserved)]
    pub ccv_reserved_zero_2bits: u8,
    /// Content primaries in signalled order, if explicitly provided.
    #[wire(domain = Structure, rename = "primary")]
    pub primaries: Option<[VvcContentPrimary; 3]>,
    /// Normalized minimum content luminance.
    #[wire(domain = Numeric, unit = "0.0000001")]
    pub ccv_min_luminance_value: Option<u32>,
    /// Normalized maximum content luminance.
    #[wire(domain = Numeric, unit = "0.0000001")]
    pub ccv_max_luminance_value: Option<u32>,
    /// Normalized average content luminance.
    #[wire(domain = Numeric, unit = "0.0000001")]
    pub ccv_avg_luminance_value: Option<u32>,
}

impl VvcContentColourVolume {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.ccv_cancel_flag)? {
            return Ok(None);
        }
        let ccv_persistence_flag = b.bit(f.ccv_persistence_flag)?;
        let colours = b.bit(f.ccv_primaries_present_flag)?;
        let min = b.bit(f.ccv_min_luminance_value_present_flag)?;
        let max = b.bit(f.ccv_max_luminance_value_present_flag)?;
        let avg = b.try_map_bit(f.ccv_avg_luminance_value_present_flag, |v| {
            (colours || min || max || v)
                .then_some(v)
                .ok_or(WireCodecError::InvalidData("empty content colour volume"))
        })?;
        let ccv_reserved_zero_2bits = b.u8_bits(f.ccv_reserved_zero_2bits, 2)?;
        let primaries = if colours {
            let mut primary = |i| {
                b.scope_indexed(f.primaries, i, |b| -> WireCodecResult<_> {
                    const MAX: i32 = 5_000_000;
                    let p = VvcContentPrimary::F;
                    Ok(VvcContentPrimary {
                        ccv_primaries_x: signed_in_range(b, p.ccv_primaries_x, -MAX..=MAX)?,
                        ccv_primaries_y: signed_in_range(b, p.ccv_primaries_y, -MAX..=MAX)?,
                    })
                })
            };
            Some([primary(0)?, primary(1)?, primary(2)?])
        } else {
            None
        };
        let min = min
            .then(|| b.u32_bits(f.ccv_min_luminance_value, 32))
            .transpose()?;
        let max = max
            .then(|| {
                b.try_map_bits(f.ccv_max_luminance_value, 32, |value| {
                    min.is_none_or(|v| v <= value as u32)
                        .then_some(value as u32)
                        .ok_or(WireCodecError::InvalidData(
                            "maximum content luminance below minimum",
                        ))
                })
            })
            .transpose()?;
        let avg = avg
            .then(|| {
                b.try_map_bits(f.ccv_avg_luminance_value, 32, |value| {
                    let value = value as u32;
                    (min.is_none_or(|v| v <= value) && max.is_none_or(|v| value <= v))
                        .then_some(value)
                        .ok_or(WireCodecError::InvalidData(
                            "average content luminance out of range",
                        ))
                })
            })
            .transpose()?;
        Ok(Some(Self {
            ccv_persistence_flag,
            ccv_reserved_zero_2bits,
            primaries,
            ccv_min_luminance_value: min,
            ccv_max_luminance_value: max,
            ccv_avg_luminance_value: avg,
        }))
    }
}

/// Explicit sample shape, in arbitrary but common units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "extended_sample_aspect_ratio", spec = media_standards::H274_V4, syntax = "8.17.1", semantics = "8.17.2")]
pub struct VvcExtendedSar {
    /// Horizontal sample size. Zero indicates an unspecified aspect ratio.
    #[wire(domain = Numeric)]
    pub sari_sar_width: u16,
    /// Vertical sample size. Zero indicates an unspecified aspect ratio.
    #[wire(domain = Numeric)]
    pub sari_sar_height: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sample_aspect_ratio_info", spec = media_standards::H274_V4, syntax = "8.17.1", semantics = "8.17.2")]
#[wire_transient(
    sari_cancel_flag,
    domain = Flag,
    doc = "Cancels previously persistent sample aspect ratio information."
)]
pub struct VvcSampleAspectRatio {
    /// The signalled aspect ratio persists beyond this picture.
    #[wire(domain = Flag)]
    pub sari_persistence_flag: bool,
    /// H.273 aspect ratio code. Reserved codes are retained and interpreted as unspecified.
    #[wire(values = AspectRatioIdc)]
    pub sari_aspect_ratio_idc: AspectRatioIdc,
    /// Explicit horizontal and vertical sizes for the extended aspect ratio code.
    #[wire(skip)]
    pub extended: Option<VvcExtendedSar>,
}

impl VvcSampleAspectRatio {
    /// The declared luma sample shape. An unspecified update still
    /// replaces the prior SARI and does not select a default ratio.
    pub fn sample_size(&self) -> Option<(u16, u16)> {
        self.sari_aspect_ratio_idc.sample_size(
            self.extended
                .map(|ratio| (ratio.sari_sar_width, ratio.sari_sar_height)),
        )
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.sari_cancel_flag)? {
            return Ok(None);
        }
        let sari_persistence_flag = b.bit(f.sari_persistence_flag)?;
        let sari_aspect_ratio_idc = AspectRatioIdc::from(b.u8_bits(f.sari_aspect_ratio_idc, 8)?);
        let extended = if sari_aspect_ratio_idc == AspectRatioIdc::ExtendedSAR {
            let e = VvcExtendedSar::F;
            let sari_sar_width = b.u16_bits(e.sari_sar_width, 16)?;
            let sari_sar_height = b.try_map_bits(e.sari_sar_height, 16, |v| {
                let height = v as u16;
                if sari_sar_width != 0 && height != 0 {
                    let (mut x, mut y) = (sari_sar_width, height);
                    while y != 0 {
                        (x, y) = (y, x % y);
                    }
                    if x != 1 {
                        return Err(WireCodecError::InvalidData("unreduced sample aspect ratio"));
                    }
                }
                Ok(height)
            })?;
            Some(VvcExtendedSar {
                sari_sar_width,
                sari_sar_height,
            })
        } else {
            None
        };
        Ok(Some(Self {
            sari_persistence_flag,
            sari_aspect_ratio_idc,
            extended,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "phase_indication", spec = media_standards::H274_V4, syntax = "8.29.1", semantics = "8.29.2")]
pub struct VvcPhaseIndication {
    /// Horizontal position numerator in units of the horizontal sample spacing.
    #[wire(domain = Numeric)]
    pub pi_hor_phase_num: u8,
    /// Denominator of the horizontal sampling phase minus one.
    #[wire(domain = Numeric)]
    pub pi_hor_phase_den_minus1: u8,
    /// Vertical position numerator in units of the vertical sample spacing.
    #[wire(domain = Numeric)]
    pub pi_ver_phase_num: u8,
    /// Denominator of the vertical sampling phase minus one.
    #[wire(domain = Numeric)]
    pub pi_ver_phase_den_minus1: u8,
}

impl VvcPhaseIndication {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let mut axis = |num, den| -> WireCodecResult<_> {
            let n = b.u8_bits(num, 8)?;
            let d = b.try_map_bits(den, 8, |d| {
                (u64::from(n) <= d + 1)
                    .then_some(d as u8)
                    .ok_or(WireCodecError::InvalidData(
                        "sampling phase exceeds one interval",
                    ))
            })?;
            Ok((n, d))
        };
        let (pi_hor_phase_num, pi_hor_phase_den_minus1) =
            axis(f.pi_hor_phase_num, f.pi_hor_phase_den_minus1)?;
        let (pi_ver_phase_num, pi_ver_phase_den_minus1) =
            axis(f.pi_ver_phase_num, f.pi_ver_phase_den_minus1)?;
        Ok(Self {
            pi_hor_phase_num,
            pi_hor_phase_den_minus1,
            pi_ver_phase_num,
            pi_ver_phase_den_minus1,
        })
    }
}

/// H.274 Table 19, counterclockwise rotation before horizontal mirroring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
#[inspect(table = "h274.display_orientation_transform_type", spec = media_standards::H274_V4, clause = "Table 19")]
pub enum VvcDisplayTransform {
    Identity = 0,
    MirrorHorizontal = 1,
    Rotate180 = 2,
    Rotate180ThenMirror = 3,
    Rotate90ThenMirror = 4,
    Rotate90 = 5,
    Rotate270ThenMirror = 6,
    Rotate270 = 7,
}

impl VvcDisplayTransform {
    /// H.274 Table 19. Rotate the cropped picture before mirroring.
    pub const fn anticlockwise_degrees(self) -> u16 {
        match self {
            Self::Identity | Self::MirrorHorizontal => 0,
            Self::Rotate90 | Self::Rotate90ThenMirror => 90,
            Self::Rotate180 | Self::Rotate180ThenMirror => 180,
            Self::Rotate270 | Self::Rotate270ThenMirror => 270,
        }
    }

    pub const fn mirrors_horizontally(self) -> bool {
        matches!(
            self,
            Self::MirrorHorizontal
                | Self::Rotate90ThenMirror
                | Self::Rotate180ThenMirror
                | Self::Rotate270ThenMirror
        )
    }
}

impl TryFrom<u8> for VvcDisplayTransform {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        Ok(match value {
            0 => Self::Identity,
            1 => Self::MirrorHorizontal,
            2 => Self::Rotate180,
            3 => Self::Rotate180ThenMirror,
            4 => Self::Rotate90ThenMirror,
            5 => Self::Rotate90,
            6 => Self::Rotate270ThenMirror,
            7 => Self::Rotate270,
            _ => return Err(WireCodecError::InvalidData("invalid display transform")),
        })
    }
}

impl From<VvcDisplayTransform> for u8 {
    fn from(value: VvcDisplayTransform) -> Self {
        value as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "display_orientation", spec = media_standards::H274_V4, syntax = "8.25.1", semantics = "8.25.2")]
#[wire_transient(
    display_orientation_cancel_flag,
    domain = Flag,
    doc = "Cancels previously persistent display orientation information."
)]
pub struct VvcDisplayOrientation {
    /// The recommended transform persists beyond this picture.
    #[wire(domain = Flag)]
    pub display_orientation_persistence_flag: bool,
    /// Transformation of the cropped picture before display.
    #[wire(values = VvcDisplayTransform)]
    pub display_orientation_transform_type: VvcDisplayTransform,
    /// Reserved bits ignored by decoders.
    #[wire(domain = Reserved)]
    pub display_orientation_reserved_zero_3bits: u8,
}

impl VvcDisplayOrientation {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.display_orientation_cancel_flag)? {
            return Ok(None);
        }
        Ok(Some(Self {
            display_orientation_persistence_flag: b.bit(f.display_orientation_persistence_flag)?,
            display_orientation_transform_type: b.try_map_bits(
                f.display_orientation_transform_type,
                3,
                |v| VvcDisplayTransform::try_from(v as u8),
            )?,
            display_orientation_reserved_zero_3bits: b
                .u8_bits(f.display_orientation_reserved_zero_3bits, 3)?,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[repr(u8)]
#[inspect(table = "h274.ffi_source_scan_type", spec = media_standards::H274_V4, clause = "8.16.2")]
pub enum VvcSourceScanType {
    Interlaced = 0,
    Progressive = 1,
    #[inspect(status = unspecified)]
    Unspecified = 2,
    /// Retained on input and interpreted as unspecified.
    #[inspect(status = reserved)]
    Reserved = 3,
}

impl TryFrom<u8> for VvcSourceScanType {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        Ok(match value {
            0 => Self::Interlaced,
            1 => Self::Progressive,
            2 => Self::Unspecified,
            3 => Self::Reserved,
            _ => return Err(WireCodecError::InvalidData("invalid source scan type")),
        })
    }
}

impl From<VvcSourceScanType> for u8 {
    fn from(value: VvcSourceScanType) -> Self {
        value as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "field_info", spec = media_standards::H274_V4, syntax = "8.16.1", semantics = "8.16.2")]
#[wire_transient(
    ffi_pairing_indicated_flag,
    domain = Flag,
    doc = "Indicates that a field pairing direction follows."
)]
pub struct VvcFieldInfo {
    /// Whether this field is a bottom field.
    #[wire(domain = Flag)]
    pub ffi_bottom_field_flag: bool,
    /// Paired with the next rather than the preceding field, when pairing is indicated.
    #[wire(domain = Flag)]
    pub ffi_paired_with_next_field_flag: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "frame_info", spec = media_standards::H274_V4, syntax = "8.16.1", semantics = "8.16.2")]
#[wire_transient(
    ffi_display_fields_from_frame_flag,
    domain = Flag,
    doc = "Display individual fields sequentially from this frame."
)]
pub struct VvcFrameInfo {
    /// Whether the first displayed field is the top field, if displayed sequentially.
    #[wire(domain = Flag)]
    pub ffi_top_field_first_flag: Option<bool>,
    /// Number of elemental picture display periods minus one.
    #[wire(domain = Numeric)]
    pub ffi_display_elemental_periods_minus1: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcPictureStructure {
    Frame(VvcFrameInfo),
    Field(VvcFieldInfo),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "frame_field_info", spec = media_standards::H274_V4, syntax = "8.16.1", semantics = "8.16.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.6", role = semantics))]
#[wire_transient(
    ffi_field_pic_flag,
    domain = Flag,
    doc = "The picture is a field when set and a frame otherwise."
)]
pub struct VvcFrameFieldInfo {
    /// Field pairing or frame display order and duration.
    #[wire(skip)]
    pub structure: VvcPictureStructure,
    /// Original source scan code, including the reserved value.
    #[wire(values = VvcSourceScanType)]
    pub ffi_source_scan_type: VvcSourceScanType,
    /// This picture duplicates an earlier picture in output order.
    #[wire(domain = Flag)]
    pub ffi_duplicate_flag: bool,
}

impl VvcFrameFieldInfo {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let structure = if b.bit(f.ffi_field_pic_flag)? {
            let field = VvcFieldInfo::F;
            VvcPictureStructure::Field(VvcFieldInfo {
                ffi_bottom_field_flag: b.bit(field.ffi_bottom_field_flag)?,
                ffi_paired_with_next_field_flag: b
                    .bit(field.ffi_pairing_indicated_flag)?
                    .then(|| b.bit(field.ffi_paired_with_next_field_flag))
                    .transpose()?,
            })
        } else {
            let frame = VvcFrameInfo::F;
            VvcPictureStructure::Frame(VvcFrameInfo {
                ffi_top_field_first_flag: b
                    .bit(frame.ffi_display_fields_from_frame_flag)?
                    .then(|| b.bit(frame.ffi_top_field_first_flag))
                    .transpose()?,
                ffi_display_elemental_periods_minus1: b
                    .u8_bits(frame.ffi_display_elemental_periods_minus1, 8)?,
            })
        };
        Ok(Self {
            structure,
            ffi_source_scan_type: b.try_map_bits(f.ffi_source_scan_type, 2, |v| {
                VvcSourceScanType::try_from(v as u8)
            })?,
            ffi_duplicate_flag: b.bit(f.ffi_duplicate_flag)?,
        })
    }
}

/// Guard band content for rectangular and cubemap projections and packed regions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.erp_guard_band_type", spec = media_standards::H274_V4, clause = "8.15.2.2")]
pub enum VvcGuardBandType {
    #[inspect(value = 0, status = unspecified)]
    Unspecified,
    /// Enough neighbouring content for interpolation at fractional positions.
    #[inspect(value = 1)]
    Interpolation,
    /// Picture content with a gradual quality transition.
    #[inspect(value = 2)]
    GradualTransition,
    /// Picture content of a similar quality to the constituent picture.
    #[inspect(value = 3)]
    SimilarQuality,
    /// Retained on input and treated as unspecified.
    #[inspect(range = 4..=7, status = reserved)]
    Reserved(u8),
}

impl VvcGuardBandType {
    /// §8.15.2.2, §8.15.3.2 and §8.15.5.2 treat reserved codes as zero.
    pub fn effective(self) -> Self {
        match self {
            Self::Reserved(_) => Self::Unspecified,
            other => other,
        }
    }
}

impl TryFrom<u8> for VvcGuardBandType {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        Ok(match value {
            0 => Self::Unspecified,
            1 => Self::Interpolation,
            2 => Self::GradualTransition,
            3 => Self::SimilarQuality,
            4..=7 => Self::Reserved(value),
            _ => return Err(WireCodecError::InvalidData("invalid guard band type")),
        })
    }
}

impl From<VvcGuardBandType> for u8 {
    fn from(value: VvcGuardBandType) -> Self {
        match value {
            VvcGuardBandType::Unspecified => 0,
            VvcGuardBandType::Interpolation => 1,
            VvcGuardBandType::GradualTransition => 2,
            VvcGuardBandType::SimilarQuality => 3,
            VvcGuardBandType::Reserved(code) => code,
        }
    }
}

/// Width parity depends on ChromaFormatIdc from the active SPS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "guard_band", spec = media_standards::H274_V4, syntax = "8.15.2.1", semantics = "8.15.2.2")]
pub struct VvcGuardBand {
    /// Content of both guard bands.
    #[wire(values = VvcGuardBandType)]
    pub erp_guard_band_type: VvcGuardBandType,
    /// Width on the left of the constituent picture.
    #[wire(domain = Numeric, unit = "luma samples")]
    pub erp_left_guard_band_width: u8,
    /// Width on the right of the constituent picture.
    #[wire(domain = Numeric, unit = "luma samples")]
    pub erp_right_guard_band_width: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "equirectangular_projection", spec = media_standards::H274_V4, syntax = "8.15.2.1", semantics = "8.15.2.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.5", role = semantics))]
#[wire_transient(
    erp_cancel_flag,
    domain = Flag,
    doc = "Cancels a previous equirectangular projection."
)]
#[wire_transient(erp_guard_band_flag, domain = Flag, doc = "Guard band attributes are present.")]
pub struct VvcEquirectangularProjection {
    /// Projection persists in output order beyond this picture.
    #[wire(domain = Flag)]
    pub erp_persistence_flag: bool,
    /// Reserved bits ignored by decoders.
    #[wire(domain = Reserved)]
    pub erp_reserved_zero_2bits: u8,
    /// Absent guard bands have zero width.
    #[wire(domain = Structure)]
    pub guard_band: Option<VvcGuardBand>,
}

impl VvcEquirectangularProjection {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.erp_cancel_flag)? {
            return Ok(None);
        }
        let erp_persistence_flag = b.bit(f.erp_persistence_flag)?;
        let present = b.bit(f.erp_guard_band_flag)?;
        let erp_reserved_zero_2bits = b.u8_bits(f.erp_reserved_zero_2bits, 2)?;
        let guard_band = if present {
            Some(b.scope(f.guard_band, |b| -> WireCodecResult<_> {
                let g = VvcGuardBand::F;
                Ok(VvcGuardBand {
                    erp_guard_band_type: b.try_map_bits(g.erp_guard_band_type, 3, |v| {
                        VvcGuardBandType::try_from(v as u8)
                    })?,
                    erp_left_guard_band_width: b.u8_bits(g.erp_left_guard_band_width, 8)?,
                    erp_right_guard_band_width: b.u8_bits(g.erp_right_guard_band_width, 8)?,
                })
            })?)
        } else {
            None
        };
        Ok(Some(Self {
            erp_persistence_flag,
            erp_reserved_zero_2bits,
            guard_band,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "sphere_rotation", spec = media_standards::H274_V4, syntax = "8.15.4.1", semantics = "8.15.4.2")]
#[wire_transient(
    sphere_rotation_cancel_flag,
    domain = Flag,
    doc = "Cancels a previous sphere rotation."
)]
pub struct VvcSphereRotation {
    /// The rotation persists in output order beyond this picture.
    #[wire(domain = Flag)]
    pub sphere_rotation_persistence_flag: bool,
    /// Reserved bits ignored by decoders.
    #[wire(domain = Reserved)]
    pub sphere_rotation_reserved_zero_6bits: u8,
    /// Yaw angle of the sphere rotation.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub yaw_rotation: i32,
    /// Pitch angle of the sphere rotation.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub pitch_rotation: i32,
    /// Roll angle of the sphere rotation.
    #[wire(domain = Numeric, unit = "2^-16 degree")]
    pub roll_rotation: i32,
}

pub(super) const HALF_TURN: i32 = 180 << 16;
pub(super) const QUARTER_TURN: i32 = 90 << 16;

impl VvcSphereRotation {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.sphere_rotation_cancel_flag)? {
            return Ok(None);
        }
        Ok(Some(Self {
            sphere_rotation_persistence_flag: b.bit(f.sphere_rotation_persistence_flag)?,
            sphere_rotation_reserved_zero_6bits: b
                .u8_bits(f.sphere_rotation_reserved_zero_6bits, 6)?,
            yaw_rotation: signed_in_range(b, f.yaw_rotation, -HALF_TURN..=HALF_TURN - 1)?,
            pitch_rotation: signed_in_range(b, f.pitch_rotation, -QUARTER_TURN..=QUARTER_TURN)?,
            roll_rotation: signed_in_range(b, f.roll_rotation, -HALF_TURN..=HALF_TURN - 1)?,
        }))
    }
}

// H.266 V4 §7.4.3.4 limits sps_max_sublayers_minus1 to six. D.12.10
// requires a fixed interval when there is only one temporal sublayer.

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "shutter_sublayers", spec = media_standards::H274_V4, syntax = "8.27.1", semantics = "8.27.2")]
#[wire_scope(sublayer, doc = "Shutter interval for a temporal sublayer.")]
pub struct VvcShutterLayers {
    /// Highest temporal sublayer with a shutter interval.
    #[wire(domain = Numeric)]
    sii_max_sub_layers_minus1: u8,
    /// Shutter duration in time units for this temporal sublayer.
    #[wire(domain = Numeric, unit = "clock ticks")]
    sii_sub_layer_num_units_in_shutter_interval: [u32; MAX_SUBLAYERS],
}

impl VvcShutterLayers {
    /// Signalled durations in increasing temporal sublayer order.
    pub fn as_slice(&self) -> &[u32] {
        &self.sii_sub_layer_num_units_in_shutter_interval
            [..=self.sii_max_sub_layers_minus1 as usize]
    }
}

/// Shutter duration expressed in units of the clock specified by sii_time_scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcShutterDuration {
    Fixed(u32),
    SubLayers(VvcShutterLayers),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "shutter_interval_info", spec = media_standards::H274_V4, syntax = "8.27.1", semantics = "8.27.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.10", role = semantics))]
#[wire_transient(
    sii_fixed_shutter_interval_within_clvs_flag,
    domain = Flag,
    doc = "One duration applies to every temporal sublayer."
)]
pub struct VvcShutterInterval {
    /// Time units per second of the shutter clock.
    #[wire(domain = Numeric, unit = "Hz")]
    pub sii_time_scale: u32,
    /// Fixed duration for the CLVS or individual durations for each temporal sublayer.
    #[wire(domain = Numeric, rename = "sii_num_units_in_shutter_interval", unit = "clock ticks")]
    pub duration: VvcShutterDuration,
}

impl VvcShutterInterval {
    /// H.274 §8.27.2, equation (75). Exact numerator in ticks of
    /// `sii_time_scale` Hz. Zero is meaningful for non-camera content.
    /// Use the temporal ID of the associated picture, not the SEI carrier.
    pub fn ticks(&self, temporal_id: u8) -> Option<u32> {
        let i = usize::from(temporal_id);
        match &self.duration {
            VvcShutterDuration::Fixed(ticks) => (i < MAX_SUBLAYERS).then_some(*ticks),
            VvcShutterDuration::SubLayers(layers) => layers.as_slice().get(i).copied(),
        }
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let sii_time_scale = b.try_map_bits(f.sii_time_scale, 32, |v| {
            (v != 0)
                .then_some(v as u32)
                .ok_or(WireCodecError::InvalidData("zero shutter time scale"))
        })?;
        let duration = if b.bit(f.sii_fixed_shutter_interval_within_clvs_flag)? {
            VvcShutterDuration::Fixed(b.u32_bits(f.duration, 32)?)
        } else {
            let f = VvcShutterLayers::F;
            let max = b.try_map_bits(f.sii_max_sub_layers_minus1, 3, |max| {
                (1..MAX_SUBLAYERS as u64)
                    .contains(&max)
                    .then_some(max as u8)
                    .ok_or(WireCodecError::InvalidData(
                        "invalid number of VVC shutter sublayers",
                    ))
            })?;
            let mut units = [0; MAX_SUBLAYERS];
            for (i, ticks) in units[..=max as usize].iter_mut().enumerate() {
                *ticks = b.scope_indexed(f.sublayer, i as u32, |b| {
                    b.u32_bits(f.sii_sub_layer_num_units_in_shutter_interval, 32)
                })?;
            }
            VvcShutterDuration::SubLayers(VvcShutterLayers {
                sii_max_sub_layers_minus1: max,
                sii_sub_layer_num_units_in_shutter_interval: units,
            })
        };
        Ok(Self {
            sii_time_scale,
            duration,
        })
    }
}

/// H.274 §8.23.2. A reserved use identifies a message to be ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.alpha_channel_use_idc", spec = media_standards::H274_V4, clause = "8.23.2")]
pub enum VvcAlphaUse {
    /// Primary samples need multiplication by alpha.
    #[inspect(value = 0)]
    Straight,
    /// Primary samples already include multiplication by alpha.
    #[inspect(value = 1)]
    Premultiplied,
    #[inspect(value = 2, status = unspecified)]
    Unspecified,
    #[inspect(range = 3..=7, status = reserved)]
    Reserved(u8),
}

impl TryFrom<u8> for VvcAlphaUse {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        Ok(match value {
            0 => Self::Straight,
            1 => Self::Premultiplied,
            2 => Self::Unspecified,
            3..=7 => Self::Reserved(value),
            _ => return Err(WireCodecError::InvalidData("invalid alpha use")),
        })
    }
}

impl From<VvcAlphaUse> for u8 {
    fn from(value: VvcAlphaUse) -> Self {
        match value {
            VvcAlphaUse::Straight => 0,
            VvcAlphaUse::Premultiplied => 1,
            VvcAlphaUse::Unspecified => 2,
            VvcAlphaUse::Reserved(code) => code,
        }
    }
}

/// Interpretation of an auxiliary alpha layer. Association requires the SDI
/// message and the active primary picture's bit depth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "alpha_channel_info", spec = media_standards::H274_V4, syntax = "8.23.1", semantics = "8.23.2")]
#[wire_transient(
    alpha_channel_cancel_flag,
    domain = Flag,
    doc = "Cancels previous alpha channel information."
)]
#[wire_transient(alpha_channel_clip_flag, domain = Flag, doc = "An alpha clipping mode follows.")]
pub struct VvcAlphaChannel {
    /// How primary picture samples participate in alpha blending.
    #[wire(values = VvcAlphaUse)]
    pub alpha_channel_use_idc: VvcAlphaUse,
    /// Bit depth of the auxiliary luma plane minus eight.
    #[wire(domain = Numeric)]
    pub alpha_channel_bit_depth_minus8: u8,
    /// Interpretation sample corresponding to a transparent primary sample.
    #[wire(domain = Numeric)]
    pub alpha_transparent_value: u16,
    /// Interpretation sample corresponding to an opaque primary sample.
    #[wire(domain = Numeric)]
    pub alpha_opaque_value: u16,
    /// Increment samples above the lower endpoint.
    #[wire(domain = Flag)]
    pub alpha_channel_incr_flag: bool,
    /// No clipping when absent, midpoint threshold when false, range clamp when true.
    #[wire(domain = Flag)]
    pub alpha_channel_clip_type_flag: Option<bool>,
}

/// H.274 §8.23.2. An effective update, excluding reserved uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcAlphaSignal {
    Cancelled,
    Signalled(VvcAlphaChannel),
}

impl VvcAlphaSignal {
    pub(super) fn from_message(value: Option<VvcAlphaChannel>) -> Option<Self> {
        match value {
            Some(v) if matches!(v.alpha_channel_use_idc, VvcAlphaUse::Reserved(_)) => None,
            Some(v) => Some(Self::Signalled(v)),
            None => Some(Self::Cancelled),
        }
    }
}

impl VvcAlphaChannel {
    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.alpha_channel_cancel_flag)? {
            return Ok(None);
        }
        let alpha_channel_use_idc = b.try_map_bits(f.alpha_channel_use_idc, 3, |v| {
            VvcAlphaUse::try_from(v as u8)
        })?;
        let alpha_channel_bit_depth_minus8 = b.u8_bits(f.alpha_channel_bit_depth_minus8, 3)?;
        // Both endpoints use one bit more than the auxiliary samples.
        let width = u32::from(alpha_channel_bit_depth_minus8) + 9;
        let alpha_transparent_value = b.u16_bits(f.alpha_transparent_value, width)?;
        let alpha_opaque_value = b.u16_bits(f.alpha_opaque_value, width)?;
        let span = alpha_opaque_value.abs_diff(alpha_transparent_value);
        let alpha_channel_incr_flag = b.try_map_bit(f.alpha_channel_incr_flag, |incr| {
            (!incr
                || span.is_power_of_two()
                || matches!(alpha_channel_use_idc, VvcAlphaUse::Reserved(_)))
            .then_some(incr)
            .ok_or(WireCodecError::InvalidData(
                "invalid alpha endpoint span for increment",
            ))
        })?;
        let alpha_channel_clip_type_flag = b
            .bit(f.alpha_channel_clip_flag)?
            .then(|| b.bit(f.alpha_channel_clip_type_flag))
            .transpose()?;
        Ok(Some(Self {
            alpha_channel_use_idc,
            alpha_channel_bit_depth_minus8,
            alpha_transparent_value,
            alpha_opaque_value,
            alpha_channel_incr_flag,
            alpha_channel_clip_type_flag,
        }))
    }
}

/// Extended DRAP references are local to the CLVS. The current RAP picture
/// identifier is one greater than edrap_rap_id_minus1, possibly 65536.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "extended_drap_indication", spec = media_standards::H274_V4, syntax = "8.24.1", semantics = "8.24.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.8", role = semantics))]
#[wire_scope(reference, doc = "A referenceable IRAP or EDRAP picture.")]
pub struct VvcExtendedDrap {
    /// Current EDRAP picture identifier minus one.
    #[wire(domain = Identifier)]
    pub edrap_rap_id_minus1: u16,
    /// Additional constraints apply to decoding leading pictures.
    #[wire(domain = Flag)]
    pub edrap_leading_pictures_decodable_flag: bool,
    /// Reserved bits ignored by decoders.
    #[wire(domain = Reserved)]
    pub edrap_reserved_zero_12bits: u16,
    /// Index of the last reference in the fixed storage.
    #[wire(domain = Numeric)]
    edrap_num_ref_rap_pics_minus1: u8,
    /// RAP picture identifier. The associated IRAP uses identifier zero.
    #[wire(domain = Identifier)]
    edrap_ref_rap_id: [u16; 8],
}

impl VvcExtendedDrap {
    /// One to eight picture identifiers in decoding order.
    pub fn reference_ids(&self) -> &[u16] {
        &self.edrap_ref_rap_id[..=self.edrap_num_ref_rap_pics_minus1 as usize]
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let edrap_rap_id_minus1 = b.u16_bits(f.edrap_rap_id_minus1, 16)?;
        let edrap_leading_pictures_decodable_flag =
            b.bit(f.edrap_leading_pictures_decodable_flag)?;
        let edrap_reserved_zero_12bits = b.u16_bits(f.edrap_reserved_zero_12bits, 12)?;
        let last = b.u8_bits(f.edrap_num_ref_rap_pics_minus1, 3)?;
        let mut ids = [0; 8];
        for (i, value) in ids[..=last as usize].iter_mut().enumerate() {
            *value = b.scope_indexed(f.reference, i as u32, |b| {
                b.u16_bits(f.edrap_ref_rap_id, 16)
            })?;
        }
        Ok(Self {
            edrap_rap_id_minus1,
            edrap_leading_pictures_decodable_flag,
            edrap_reserved_zero_12bits,
            edrap_num_ref_rap_pics_minus1: last,
            edrap_ref_rap_id: ids,
        })
    }
}

/// Only application-defined identifiers can affect display (H.274 §8.6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.fp_arrangement_id", spec = media_standards::H274_V4, clause = "8.6.2")]
pub enum VvcPackingId {
    #[inspect(range = 0..=255, range = 512..=2147483647)]
    Application(u32),
    #[inspect(range = 256..=511, range = 2147483648..=4294967294, status = reserved)]
    Reserved(u32),
}

impl TryFrom<u64> for VvcPackingId {
    type Error = WireCodecError;

    fn try_from(value: u64) -> WireCodecResult<Self> {
        Ok(match value {
            0..=255 | 512..=2_147_483_647 => Self::Application(value as u32),
            256..=511 | 2_147_483_648..=4_294_967_294 => Self::Reserved(value as u32),
            _ => {
                return Err(WireCodecError::InvalidData(
                    "frame packing identifier out of range",
                ));
            }
        })
    }
}

impl From<VvcPackingId> for u32 {
    fn from(value: VvcPackingId) -> Self {
        match value {
            VvcPackingId::Application(id) | VvcPackingId::Reserved(id) => id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.fp_arrangement_type", spec = media_standards::H274_V4, clause = "Table 7")]
pub enum VvcPackingType {
    #[inspect(value = 3)]
    SideBySide,
    #[inspect(value = 4)]
    TopBottom,
    #[inspect(value = 5)]
    TemporalInterleaving,
    /// The receiver ignores this message.
    #[inspect(range = 0..=2, range = 6..=127, status = reserved)]
    Reserved(u8),
}

impl TryFrom<u8> for VvcPackingType {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        Ok(match value {
            3 => Self::SideBySide,
            4 => Self::TopBottom,
            5 => Self::TemporalInterleaving,
            0..=2 | 6..=127 => Self::Reserved(value),
            _ => return Err(WireCodecError::InvalidData("invalid frame packing type")),
        })
    }
}

impl From<VvcPackingType> for u8 {
    fn from(value: VvcPackingType) -> Self {
        match value {
            VvcPackingType::SideBySide => 3,
            VvcPackingType::TopBottom => 4,
            VvcPackingType::TemporalInterleaving => 5,
            VvcPackingType::Reserved(code) => code,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.fp_content_interpretation_type", spec = media_standards::H274_V4, clause = "Table 8")]
pub enum VvcStereoViews {
    #[inspect(value = 0, status = unspecified)]
    Unspecified,
    #[inspect(value = 1)]
    LeftThenRight,
    #[inspect(value = 2)]
    RightThenLeft,
    /// The receiver ignores this message.
    #[inspect(range = 3..=63, status = reserved)]
    Reserved(u8),
}

impl TryFrom<u8> for VvcStereoViews {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        Ok(match value {
            0 => Self::Unspecified,
            1 => Self::LeftThenRight,
            2 => Self::RightThenLeft,
            3..=63 => Self::Reserved(value),
            _ => {
                return Err(WireCodecError::InvalidData(
                    "invalid frame packing content interpretation",
                ));
            }
        })
    }
}

impl From<VvcStereoViews> for u8 {
    fn from(value: VvcStereoViews) -> Self {
        match value {
            VvcStereoViews::Unspecified => 0,
            VvcStereoViews::LeftThenRight => 1,
            VvcStereoViews::RightThenLeft => 2,
            VvcStereoViews::Reserved(code) => code,
        }
    }
}

/// Indices in H.274 §8.6.2. The interpretation of each frame as a
/// left or right view is signalled separately (Table 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcConstituentFrame {
    Frame0,
    Frame1,
}

/// Luma sampling positions. (0, 0) selects the arrangement's default and
/// (15, 15) is unspecified. Other positions use sixteenths of a grid step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "packing_grid", spec = media_standards::H274_V4, syntax = "8.6.1", semantics = "8.6.2")]
pub struct VvcPackingGrid {
    /// Horizontal position of constituent frame zero.
    #[wire(domain = Numeric)]
    pub fp_frame0_grid_position_x: u8,
    /// Vertical position of constituent frame zero.
    #[wire(domain = Numeric)]
    pub fp_frame0_grid_position_y: u8,
    /// Horizontal position of constituent frame one.
    #[wire(domain = Numeric)]
    pub fp_frame1_grid_position_x: u8,
    /// Vertical position of constituent frame one.
    #[wire(domain = Numeric)]
    pub fp_frame1_grid_position_y: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "packing_parameters", spec = media_standards::H274_V4, syntax = "8.6.1", semantics = "8.6.2")]
pub struct VvcPackingParameters {
    /// Spatial or temporal arrangement of the two constituent frames.
    #[wire(values = VvcPackingType)]
    pub fp_arrangement_type: VvcPackingType,
    /// Quincunx sampling replaces explicit grid positions.
    #[wire(domain = Flag)]
    pub fp_quincunx_sampling_flag: bool,
    /// Relationship of the two constituent frames.
    #[wire(values = VvcStereoViews)]
    pub fp_content_interpretation_type: VvcStereoViews,
    /// Spatial reversal of one constituent frame, ignored for temporal packing.
    #[wire(domain = Flag)]
    pub fp_spatial_flipping_flag: bool,
    /// Selects the reversed frame if spatial flipping is indicated.
    #[wire(domain = Flag)]
    pub fp_frame0_flipped_flag: bool,
    /// Reserved and ignored by current decoders.
    #[wire(domain = Flag)]
    pub fp_field_views_flag: bool,
    /// Identifies constituent frame zero in temporal interleaving.
    #[wire(domain = Flag)]
    pub fp_current_frame_is_frame0_flag: bool,
    /// Frame zero can be predicted without samples of frame one.
    #[wire(domain = Flag)]
    pub fp_frame0_self_contained_flag: bool,
    /// Frame one can be predicted without samples of frame zero.
    #[wire(domain = Flag)]
    pub fp_frame1_self_contained_flag: bool,
    /// Explicit sampling positions for spatial packing without quincunx sampling.
    #[wire(domain = Structure)]
    pub grid: Option<VvcPackingGrid>,
    /// Reserved byte ignored by decoders.
    #[wire(domain = Reserved)]
    pub fp_arrangement_reserved_byte: u8,
    /// Packing persists in output order beyond the current frame.
    #[wire(domain = Flag)]
    pub fp_arrangement_persistence_flag: bool,
}

impl VvcPackingParameters {
    /// Alignment in sixteenths of the constituent's luma sample grid
    /// spacing before upsampling, including the arrangement-specific
    /// default. None covers unspecified or absent grid information.
    pub fn grid_position(&self, frame: VvcConstituentFrame) -> Option<(u8, u8)> {
        let default = match self.fp_arrangement_type {
            VvcPackingType::SideBySide => (4, 8),
            VvcPackingType::TopBottom => (8, 4),
            _ => return None,
        };
        let grid = self.grid?;
        let position = match frame {
            VvcConstituentFrame::Frame0 => (
                grid.fp_frame0_grid_position_x,
                grid.fp_frame0_grid_position_y,
            ),
            VvcConstituentFrame::Frame1 => (
                grid.fp_frame1_grid_position_x,
                grid.fp_frame1_grid_position_y,
            ),
        };
        match position {
            (0, 0) => Some(default),
            (15, 15) => None,
            p => Some(p),
        }
    }

    /// Horizontally flipped for side-by-side, vertically for top-bottom.
    /// The raw flags are ignored in temporal packing.
    pub fn flipped_frame(&self) -> Option<VvcConstituentFrame> {
        if self.fp_spatial_flipping_flag
            && matches!(
                self.fp_arrangement_type,
                VvcPackingType::SideBySide | VvcPackingType::TopBottom
            )
        {
            Some(if self.fp_frame0_flipped_flag {
                VvcConstituentFrame::Frame0
            } else {
                VvcConstituentFrame::Frame1
            })
        } else {
            None
        }
    }

    /// Temporal identity on the picture *carrying* the message. Subsequent
    /// pictures alternate in output order while the arrangement persists.
    pub fn temporal_frame(&self) -> Option<VvcConstituentFrame> {
        (self.fp_arrangement_type == VvcPackingType::TemporalInterleaving).then_some(
            if self.fp_current_frame_is_frame0_flag {
                VvcConstituentFrame::Frame0
            } else {
                VvcConstituentFrame::Frame1
            },
        )
    }

    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let fp_arrangement_type = b.try_map_bits(f.fp_arrangement_type, 7, |v| {
            VvcPackingType::try_from(v as u8)
        })?;
        let temporal = fp_arrangement_type == VvcPackingType::TemporalInterleaving;
        let fp_quincunx_sampling_flag = b.try_map_bit(f.fp_quincunx_sampling_flag, |v| {
            (!temporal || !v)
                .then_some(v)
                .ok_or(WireCodecError::InvalidData(
                    "quincunx sampling with temporal frame packing",
                ))
        })?;
        let fp_content_interpretation_type =
            b.try_map_bits(f.fp_content_interpretation_type, 6, |v| {
                VvcStereoViews::try_from(v as u8)
            })?;
        let fp_spatial_flipping_flag = b.bit(f.fp_spatial_flipping_flag)?;
        let fp_frame0_flipped_flag = b.bit(f.fp_frame0_flipped_flag)?;
        let fp_field_views_flag = b.bit(f.fp_field_views_flag)?;
        let fp_current_frame_is_frame0_flag = b.bit(f.fp_current_frame_is_frame0_flag)?;
        let fp_frame0_self_contained_flag = b.bit(f.fp_frame0_self_contained_flag)?;
        let fp_frame1_self_contained_flag = b.bit(f.fp_frame1_self_contained_flag)?;
        let grid = if !fp_quincunx_sampling_flag && !temporal {
            Some(b.scope(f.grid, |b| -> WireCodecResult<_> {
                let g = VvcPackingGrid::F;
                Ok(VvcPackingGrid {
                    fp_frame0_grid_position_x: b.u8_bits(g.fp_frame0_grid_position_x, 4)?,
                    fp_frame0_grid_position_y: b.u8_bits(g.fp_frame0_grid_position_y, 4)?,
                    fp_frame1_grid_position_x: b.u8_bits(g.fp_frame1_grid_position_x, 4)?,
                    fp_frame1_grid_position_y: b.u8_bits(g.fp_frame1_grid_position_y, 4)?,
                })
            })?)
        } else {
            None
        };
        Ok(Self {
            fp_arrangement_type,
            fp_quincunx_sampling_flag,
            fp_content_interpretation_type,
            fp_spatial_flipping_flag,
            fp_frame0_flipped_flag,
            fp_field_views_flag,
            fp_current_frame_is_frame0_flag,
            fp_frame0_self_contained_flag,
            fp_frame1_self_contained_flag,
            grid,
            fp_arrangement_reserved_byte: b.u8_bits(f.fp_arrangement_reserved_byte, 8)?,
            fp_arrangement_persistence_flag: b.bit(f.fp_arrangement_persistence_flag)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "frame_packing_arrangement", spec = media_standards::H274_V4, syntax = "8.6.1", semantics = "8.6.2")]
#[wire_transient(
    fp_arrangement_cancel_flag,
    domain = Flag,
    doc = "Cancels a previous frame packing arrangement."
)]
pub struct VvcFramePacking {
    /// Identifier of the frame packing arrangement.
    #[wire(values = VvcPackingId)]
    pub fp_arrangement_id: VvcPackingId,
    /// Absent when the previous arrangement is cancelled.
    #[wire(domain = Structure)]
    pub arrangement: Option<VvcPackingParameters>,
    /// The indicated sample aspect ratio applies after upconversion.
    #[wire(domain = Flag)]
    pub fp_upsampled_aspect_ratio_flag: bool,
}

impl VvcFramePacking {
    /// H.274 §8.6.2. Reserved identifiers, arrangements and content
    /// interpretations cannot replace an existing display declaration.
    /// Other reserved fields are ignored individually.
    pub fn ignored(&self) -> bool {
        matches!(self.fp_arrangement_id, VvcPackingId::Reserved(_))
            || self.arrangement.is_some_and(|parameters| {
                matches!(parameters.fp_arrangement_type, VvcPackingType::Reserved(_))
                    || matches!(
                        parameters.fp_content_interpretation_type,
                        VvcStereoViews::Reserved(_)
                    )
            })
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let fp_arrangement_id = b.try_map_ue(f.fp_arrangement_id, VvcPackingId::try_from)?;
        let arrangement = if b.bit(f.fp_arrangement_cancel_flag)? {
            None
        } else {
            Some(b.scope(f.arrangement, VvcPackingParameters::decode)?)
        };
        Ok(Self {
            fp_arrangement_id,
            arrangement,
            fp_upsampled_aspect_ratio_flag: b.bit(f.fp_upsampled_aspect_ratio_flag)?,
        })
    }
}
