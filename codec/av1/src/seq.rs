//! AV1 Bitstream Specification v1.0.0 §5.5.1 `sequence_header_obu()`, §5.5.2 `color_config()`,
//! and §5.9.2 Temporal Unit keyframe inspection.

mod context;
pub use context::*;

use std::{
    borrow::Cow,
    num::{NonZeroU8, NonZeroU32},
};

use bytes::Bytes;
use wire_codec::{
    BitCursor, BitWrite, ByteCursor, InspectLabel, InspectValues, MsbBitReader, MsbBitWriter,
    StructSchema, SyntaxValue, ValueInfo, ValueStatus, ValueTable, WireDecode, WireInspect,
    WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1Obu, Av1ObuStream, Av1ObuType},
};

/// AV1 §6.4.1 `seq_profile` (`0..=2`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Av1Profile {
    /// Profile `0` (`Main`: 8/10-bit 4:2:0 or Monochrome).
    #[default]
    Main = 0,
    /// Profile `1` (`High`: 8/10-bit 4:4:4).
    High = 1,
    /// Professional profile adds 4:2:2 and 12-bit coding.
    Professional = 2,
}

// Keep the three-bit reserved range queryable even when the checked
// conversion rejects the code. It is not a constructible profile.
wire_codec::value_table! {
    ProfileCodes, "av1.seq_profile", media_standards::AV1, "6.4.1",
    [
        (Exact(Av1Profile::Main as u64), Assigned, "Main", "8- or 10-bit monochrome or 4:2:0 video."),
        (Exact(Av1Profile::High as u64), Assigned, "High", "8- or 10-bit 4:4:4 video."),
        (Exact(Av1Profile::Professional as u64), Assigned, "Professional", "Monochrome or 4:2:2 video, also 4:2:0 or 4:4:4 at 12 bits."),
        (Range(3, 7), Reserved, "Reserved", "Reserved sequence profile code."),
    ]
}

impl InspectValues for Av1Profile {
    const TABLE: &'static ValueTable = ProfileCodes::TABLE;
}

impl InspectLabel for Av1Profile {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.as_u8()))
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|entry| Cow::Borrowed(entry.label))
    }
}

impl Av1Profile {
    pub fn try_from_u8(val: u8) -> Av1CodecResult<Self> {
        match val {
            0 => Ok(Self::Main),
            1 => Ok(Self::High),
            2 => Ok(Self::Professional),
            other => Err(Av1CodecError::InvalidProfile(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub(crate) fn validate_depth(self, depth: Av1BitDepth) -> Av1CodecResult<Av1BitDepth> {
        if depth == Av1BitDepth::Bit12 && self != Self::Professional {
            return Err(Av1CodecError::InvalidCodecParameter { field: "bit_depth" });
        }
        Ok(depth)
    }

    pub(crate) fn validate_mono(self, mono: bool) -> Av1CodecResult<bool> {
        if mono && self == Self::High {
            return Err(Av1CodecError::InvalidCodecParameter {
                field: "mono_chrome",
            });
        }
        Ok(mono)
    }

    // §5.5.2 color_config() infers both exponents except for 12-bit Professional
    // colour. The same inferred values are explicit in av1C and the av01 suffix.
    fn fixed_subsampling(self, depth: Av1BitDepth, mono: bool) -> Option<(bool, bool)> {
        match self {
            _ if mono => Some((true, true)),
            Self::Main => Some((true, true)),
            Self::High => Some((false, false)),
            Self::Professional if depth == Av1BitDepth::Bit12 => None,
            Self::Professional => Some((true, false)),
        }
    }

    pub(crate) fn validate_x(
        self,
        depth: Av1BitDepth,
        mono: bool,
        sx: bool,
    ) -> Av1CodecResult<bool> {
        if self
            .fixed_subsampling(depth, mono)
            .is_some_and(|(x, _)| x != sx)
        {
            return Err(Av1CodecError::InvalidCodecParameter {
                field: "subsampling_x",
            });
        }
        Ok(sx)
    }

    pub(crate) fn validate_y(
        self,
        depth: Av1BitDepth,
        mono: bool,
        sx: bool,
        sy: bool,
    ) -> Av1CodecResult<bool> {
        if self
            .fixed_subsampling(depth, mono)
            .map_or(!sx && sy, |(_, y)| y != sy)
        {
            return Err(Av1CodecError::InvalidCodecParameter {
                field: "subsampling_y",
            });
        }
        Ok(sy)
    }

    pub(crate) fn validate_sampling(
        self,
        depth: Av1BitDepth,
        mono: bool,
        sx: bool,
        sy: bool,
        position: Av1ChromaSamplePosition,
    ) -> Av1CodecResult<()> {
        self.validate_depth(depth)?;
        self.validate_mono(mono)?;
        self.validate_x(depth, mono, sx)?;
        self.validate_y(depth, mono, sx, sy)?;
        position.validate(mono, sx, sy)?;
        Ok(())
    }
}

impl TryFrom<u8> for Av1Profile {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Av1Profile> for u8 {
    #[inline]
    fn from(profile: Av1Profile) -> Self {
        profile.as_u8()
    }
}

/// Validated 5-bit AV1 `seq_level_idx` (`0..=31`, Annex A.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Av1Level(u8);

// Annex A.3 names more levels than it defines operating limits for.
// Keep those indices distinct from the explicitly reserved range.
wire_codec::value_table! {
    LevelCodes, "av1.seq_level_idx", media_standards::AV1, "Annex A.3",
    [
        (Exact(0), Assigned, "2.0", "Level 2.0 operating limits."),
        (Exact(1), Assigned, "2.1", "Level 2.1 operating limits."),
        (Exact(2), Unassigned, "2.2", "Level 2.2 has no defined limits in this edition."),
        (Exact(3), Unassigned, "2.3", "Level 2.3 has no defined limits in this edition."),
        (Exact(4), Assigned, "3.0", "Level 3.0 operating limits."),
        (Exact(5), Assigned, "3.1", "Level 3.1 operating limits."),
        (Exact(6), Unassigned, "3.2", "Level 3.2 has no defined limits in this edition."),
        (Exact(7), Unassigned, "3.3", "Level 3.3 has no defined limits in this edition."),
        (Exact(8), Assigned, "4.0", "Level 4.0 operating limits."),
        (Exact(9), Assigned, "4.1", "Level 4.1 operating limits."),
        (Exact(10), Unassigned, "4.2", "Level 4.2 has no defined limits in this edition."),
        (Exact(11), Unassigned, "4.3", "Level 4.3 has no defined limits in this edition."),
        (Exact(12), Assigned, "5.0", "Level 5.0 operating limits."),
        (Exact(13), Assigned, "5.1", "Level 5.1 operating limits."),
        (Exact(14), Assigned, "5.2", "Level 5.2 operating limits."),
        (Exact(15), Assigned, "5.3", "Level 5.3 operating limits."),
        (Exact(16), Assigned, "6.0", "Level 6.0 operating limits."),
        (Exact(17), Assigned, "6.1", "Level 6.1 operating limits."),
        (Exact(18), Assigned, "6.2", "Level 6.2 operating limits."),
        (Exact(19), Assigned, "6.3", "Level 6.3 operating limits."),
        (Exact(20), Unassigned, "7.0", "Level 7.0 has no defined limits in this edition."),
        (Exact(21), Unassigned, "7.1", "Level 7.1 has no defined limits in this edition."),
        (Exact(22), Unassigned, "7.2", "Level 7.2 has no defined limits in this edition."),
        (Exact(23), Unassigned, "7.3", "Level 7.3 has no defined limits in this edition."),
        (Range(24, 30), Reserved, "Reserved", "Reserved sequence level index."),
        (Exact(31), Assigned, "Max", "Maximum parameters level."),
    ]
}

impl InspectValues for Av1Level {
    const TABLE: &'static ValueTable = LevelCodes::TABLE;
}

impl Default for Av1Level {
    fn default() -> Self {
        Self::LEVEL_4_0
    }
}

impl Av1Level {
    /// Level 4.0 (`seq_level_idx == 8`).
    pub const LEVEL_4_0: Self = Self(8);
    /// Maximum parameters level (`seq_level_idx == 31`).
    pub const MAX_PARAMS: Self = Self(31);

    pub fn try_new(idx: u8) -> Av1CodecResult<Self> {
        if idx > 31 {
            return Err(Av1CodecError::InvalidLevel(idx));
        }
        Ok(Self(idx))
    }

    #[inline]
    pub const fn from_5bits(val: u8) -> Self {
        Self(val & 0x1F)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Per AV1 Annex A.3, `High` tier is only defined for `seq_level_idx >= 8` (Level 4.0+).
    #[inline]
    pub const fn allows_high_tier(self) -> bool {
        self.0 >= 8
    }

    pub fn validate_tier(self, tier: Av1Tier) -> Av1CodecResult<()> {
        if tier.is_high() && !self.allows_high_tier() {
            return Err(Av1CodecError::InvalidHighTierForLowLevel(self.0));
        }
        Ok(())
    }

    /// Human-readable level label (e.g. `"4.0"`, `"5.1"`, `"Max"`).
    pub fn label(self) -> Option<String> {
        self.inspect_label().map(Cow::into_owned)
    }
}

impl InspectLabel for Av1Level {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.get()))
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info()
            .filter(|entry| entry.status != ValueStatus::Reserved)
            .map(|entry| Cow::Borrowed(entry.label))
    }
}

impl TryFrom<u8> for Av1Level {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Av1Level> for u8 {
    #[inline]
    fn from(level: Av1Level) -> Self {
        level.0
    }
}

/// Validated AV1 4-bit `initial_display_delay_minus_1` (`0..=15`, representing `1..=16` frames).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Av1InitialDisplayDelay(NonZeroU8);

impl Av1InitialDisplayDelay {
    pub fn try_from_minus_1(minus_1: u8) -> Av1CodecResult<Self> {
        if minus_1 > 15 {
            return Err(Av1CodecError::InvalidInitialDisplayDelay(minus_1));
        }
        Ok(Self(NonZeroU8::new(minus_1 + 1).unwrap()))
    }

    #[inline]
    pub const fn from_4bits_minus_1(minus_1: u8) -> Self {
        Self(NonZeroU8::new((minus_1 & 0x0F) + 1).unwrap())
    }

    #[inline]
    pub const fn minus_1(self) -> u8 {
        self.0.get() - 1
    }

    #[inline]
    pub const fn frames(self) -> NonZeroU8 {
        self.0
    }
}

impl InspectLabel for Av1InitialDisplayDelay {}

/// AV1 `seq_tier` (`0` = Main `'M'`, `1` = High `'H'`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "av1.seq_tier", spec = media_standards::AV1, clause = "Annex A.3")]
pub enum Av1Tier {
    /// Main tier bitrate limits for the selected level.
    #[default]
    Main = 0,
    /// High tier bitrate limits for an eligible level.
    High = 1,
}

impl Av1Tier {
    #[inline]
    pub const fn from_bool(high: bool) -> Self {
        if high { Self::High } else { Self::Main }
    }

    #[inline]
    pub const fn is_high(self) -> bool {
        matches!(self, Self::High)
    }

    #[inline]
    pub const fn as_char(self) -> char {
        match self {
            Self::Main => 'M',
            Self::High => 'H',
        }
    }
}

/// AV1 §5.5.2 `BitDepth` (`8`, `10`, or `12` bits).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "av1.bit_depth", spec = media_standards::AV1, clause = "5.5.2")]
pub enum Av1BitDepth {
    /// Eight bits per sample.
    #[default]
    #[inspect(label = "8-bit")]
    Bit8 = 8,
    /// Ten bits per sample.
    #[inspect(label = "10-bit")]
    Bit10 = 10,
    /// Twelve bits per sample in Professional profile.
    #[inspect(label = "12-bit")]
    Bit12 = 12,
}

impl Av1BitDepth {
    pub fn try_from_u8(val: u8) -> Av1CodecResult<Self> {
        match val {
            8 => Ok(Self::Bit8),
            10 => Ok(Self::Bit10),
            12 => Ok(Self::Bit12),
            other => Err(Av1CodecError::InvalidSequenceHeader {
                context: "bit_depth",
                reason: format!("unsupported AV1 bit depth {other}"),
            }),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn high_bitdepth(self) -> bool {
        !matches!(self, Self::Bit8)
    }

    #[inline]
    pub const fn twelve_bit(self) -> bool {
        matches!(self, Self::Bit12)
    }
}

impl TryFrom<u8> for Av1BitDepth {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Av1BitDepth> for u8 {
    #[inline]
    fn from(bit_depth: Av1BitDepth) -> Self {
        bit_depth.as_u8()
    }
}

/// AV1 §6.4.2 2-bit `chroma_sample_position` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "av1.chroma_sample_position", spec = media_standards::AV1, clause = "6.4.2")]
pub enum Av1ChromaSamplePosition {
    /// Chroma sample position is unspecified.
    #[default]
    #[inspect(status = unspecified)]
    Unknown = 0,
    /// Aligned with the first luma column and midway between the two luma rows.
    Vertical = 1,
    /// Co-located with the top-left luma sample.
    Colocated = 2,
    /// Reserved chroma sample position.
    #[inspect(status = reserved)]
    Reserved = 3,
}

impl Av1ChromaSamplePosition {
    pub(crate) fn validate(self, mono: bool, sx: bool, sy: bool) -> Av1CodecResult<Self> {
        if self != Self::Unknown && (mono || !sx || !sy) {
            return Err(Av1CodecError::InvalidCodecParameter {
                field: "chroma_sample_position",
            });
        }
        Ok(self)
    }

    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        match val & 0x03 {
            0 => Self::Unknown,
            1 => Self::Vertical,
            2 => Self::Colocated,
            _ => Self::Reserved,
        }
    }

    pub fn try_from_u8(val: u8) -> Av1CodecResult<Self> {
        if val > 3 {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "chroma_sample_position",
                reason: format!("{val} out of 2-bit range 0..=3"),
            });
        }
        Ok(Self::from_2bits(val))
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for Av1ChromaSamplePosition {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Av1ChromaSamplePosition> for u8 {
    #[inline]
    fn from(pos: Av1ChromaSamplePosition) -> Self {
        pos.as_u8()
    }
}

/// AV1 `color_config()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "color_config", spec = media_standards::AV1, syntax = "5.5.2", semantics = "6.4.2")]
#[wire_transient(
    high_bitdepth,
    domain = Flag,
    doc = "Flag indicating a sample bit depth above 8 bits (10-bit unless twelve_bit selects 12-bit in Professional profile)."
)]
#[wire_transient(
    twelve_bit,
    domain = Flag,
    doc = "Selects 12-bit (1) or 10-bit (0) samples in a Professional profile sequence with high_bitdepth set."
)]
pub struct Av1ColorConfig {
    /// Sample bit depth (8, 10, or 12 bits) derived from seq_profile, high_bitdepth, and twelve_bit.
    #[wire(derived, values = Av1BitDepth)]
    pub bit_depth: Av1BitDepth,
    /// Flag indicating monochrome video with a single luma plane and no chroma planes, omitted and inferred false in High profile.
    #[wire(domain = Flag)]
    pub mono_chrome: bool,
    /// Flag indicating that explicit CICP color primaries, transfer characteristics, and matrix coefficients are signaled.
    #[wire(domain = Flag)]
    pub color_description_present: bool,
    /// Eight-bit CICP color primaries code identifying the chromaticity coordinates of the source primaries.
    #[wire(values = CicpColorPrimaries)]
    pub color_primaries: CicpColorPrimaries,
    /// Eight-bit CICP transfer characteristics code specifying the opto-electronic transfer function.
    #[wire(values = CicpTransferCharacteristics)]
    pub transfer_characteristics: CicpTransferCharacteristics,
    /// Eight-bit CICP matrix coefficients code defining luma and chroma derivation from RGB (Identity requires 4:4:4).
    #[wire(values = CicpMatrixCoefficients)]
    pub matrix_coefficients: CicpMatrixCoefficients,
    /// Flag selecting full sample swing (1) over studio swing (0), omitted and inferred true for non-monochrome sRGB identity.
    #[wire(domain = Flag)]
    pub color_range: bool,
    /// Horizontal chroma subsampling flag (1 halves chroma width relative to luma), explicitly signaled only for 12-bit Professional non-sRGB color.
    #[wire(domain = Flag)]
    pub subsampling_x: bool,
    /// Vertical chroma subsampling flag (1 halves chroma height relative to luma), explicitly signaled only for 12-bit Professional color when subsampling_x is set.
    #[wire(domain = Flag)]
    pub subsampling_y: bool,
    /// Two-bit chroma sample position (0 unknown, 1 vertical, 2 colocated, 3 reserved), signaled only for non-monochrome 4:2:0 video.
    #[wire(values = Av1ChromaSamplePosition)]
    pub chroma_sample_position: Av1ChromaSamplePosition,
    /// Flag allowing separate quantizer index deltas for the U and V chroma planes, omitted and inferred false for monochrome.
    #[wire(domain = Flag)]
    pub separate_uv_delta_q: bool,
}

impl Av1ColorConfig {
    /// §6.4.1 and §6.4.2. These constraints also apply to configurations
    /// constructed directly, where the syntax-implied values can disagree.
    pub(crate) fn valid_for_profile(self, profile: Av1Profile) -> bool {
        let (sx, sy) = (self.subsampling_x, self.subsampling_y);
        if self.matrix_coefficients == CicpMatrixCoefficients::Identity
            && (sx
                || sy
                || !self.color_description_present
                || (self.is_srgb_identity() && !self.color_range))
        {
            return false;
        }
        !(self.mono_chrome && self.separate_uv_delta_q)
            && profile
                .validate_sampling(
                    self.bit_depth,
                    self.mono_chrome,
                    sx,
                    sy,
                    self.chroma_sample_position,
                )
                .is_ok()
    }

    fn is_srgb_identity(self) -> bool {
        self.color_primaries == CicpColorPrimaries::Bt709
            && self.transfer_characteristics == CicpTransferCharacteristics::Srgb
            && self.matrix_coefficients == CicpMatrixCoefficients::Identity
    }

    /// Number of independently coded planes (§5.5.2).
    pub const fn plane_count(self) -> usize {
        if self.mono_chrome { 1 } else { 3 }
    }

    /// Subsampling exponents relative to the luma grid for a present plane.
    #[cfg(feature = "decode")]
    pub(crate) const fn subsampling(self, plane: usize) -> (usize, usize) {
        if plane == 0 {
            (0, 0)
        } else {
            (self.subsampling_x as usize, self.subsampling_y as usize)
        }
    }
}

impl Default for Av1ColorConfig {
    fn default() -> Self {
        Self {
            bit_depth: Av1BitDepth::Bit8,
            mono_chrome: false,
            color_description_present: false,
            color_primaries: CicpColorPrimaries::Unspecified,
            transfer_characteristics: CicpTransferCharacteristics::Unspecified,
            matrix_coefficients: CicpMatrixCoefficients::Unspecified,
            color_range: false,
            subsampling_x: true,
            subsampling_y: true,
            chroma_sample_position: Av1ChromaSamplePosition::Unknown,
            separate_uv_delta_q: false,
        }
    }
}

/// AV1 `sequence_header_obu()`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.5.1", semantics = "6.4.1")]
#[wire(name = "sequence_header_obu")]
#[wire_scope(
    seq_bits,
    doc = "Bit-level payload of sequence_header_obu() spanning all sequence syntax fields through trailing_bits()."
)]
#[wire_scope(
    operating_point,
    doc = "Indexed operating-point declaration specifying layer mask, level, optional tier, buffer delays, and initial display delay."
)]
#[wire_transient(
    timing_info_present_flag,
    domain = Flag,
    doc = "Flag indicating that display timing parameters (timing_info) follow in the sequence header."
)]
#[wire_transient(
    num_units_in_display_tick,
    domain = Numeric,
    doc = "Number of time_scale units corresponding to one tick of the display clock."
)]
#[wire_transient(
    time_scale,
    domain = Numeric,
    doc = "Number of clock units per second used to interpret display and decoding tick intervals."
)]
#[wire_transient(
    equal_picture_interval,
    domain = Flag,
    doc = "Flag indicating that consecutive output pictures are spaced by a constant number of display ticks."
)]
#[wire_transient(
    num_ticks_per_picture_minus_1,
    domain = Numeric,
    doc = "UVLC-coded number of display ticks per picture minus one, present when equal_picture_interval is set."
)]
#[wire_transient(
    decoder_model_info_present_flag,
    domain = Flag,
    doc = "Flag indicating that decoder buffer model field widths and decoding tick parameters follow."
)]
#[wire_transient(
    buffer_delay_length_minus_1,
    domain = Numeric,
    doc = "Five-bit value plus one giving the bit width (1 to 32) of decoder_buffer_delay and encoder_buffer_delay."
)]
#[wire_transient(
    num_units_in_decoding_tick,
    domain = Numeric,
    doc = "Number of time_scale units corresponding to one tick of the decoding clock."
)]
#[wire_transient(
    buffer_removal_time_length_minus_1,
    domain = Numeric,
    doc = "Five-bit value plus one giving the bit width (1 to 32) of buffer_removal_time in frame headers."
)]
#[wire_transient(
    frame_presentation_time_length_minus_1,
    domain = Numeric,
    doc = "Five-bit value plus one giving the bit width (1 to 32) of frame_presentation_time in frame headers."
)]
#[wire_transient(
    initial_display_delay_present_flag,
    domain = Flag,
    doc = "Flag indicating that operating points include presence flags for initial display delay values."
)]
#[wire_transient(
    operating_points_cnt_minus_1,
    domain = Numeric,
    doc = "Five-bit value plus one giving the number of operating points (1 to 32) declared by the sequence."
)]
#[wire_transient(
    operating_point_idc,
    domain = Bitmask,
    doc = "Twelve-bit bitmask selecting temporal layers (bits 0 to 7) and spatial layers (bits 8 to 11) for this operating point, or zero for all layers."
)]
#[wire_transient(
    decoder_model_present_for_this_op,
    domain = Flag,
    doc = "Flag indicating that decoder and encoder buffer delay parameters follow for this operating point."
)]
#[wire_transient(
    decoder_buffer_delay,
    domain = Numeric,
    doc = "Delay in 1/90000-second units between frame arrival in the smoothing buffer and removal for decoding for this operating point."
)]
#[wire_transient(
    encoder_buffer_delay,
    domain = Numeric,
    doc = "Delay in 1/90000-second units between encoding a frame and transmitting its first bit for this operating point."
)]
#[wire_transient(
    low_delay_mode_flag,
    domain = Flag,
    doc = "Flag enabling low-delay smoothing buffer operation for this operating point."
)]
#[wire_transient(
    initial_display_delay_present_for_this_op,
    domain = Flag,
    doc = "Flag indicating that an initial display delay value is signaled for this operating point."
)]
#[wire_transient(
    frame_width_bits_minus_1,
    domain = Numeric,
    doc = "Four-bit value plus one giving the bit width (1 to 16) used to code max_frame_width_minus_1 and frame widths."
)]
#[wire_transient(
    frame_height_bits_minus_1,
    domain = Numeric,
    doc = "Four-bit value plus one giving the bit width (1 to 16) used to code max_frame_height_minus_1 and frame heights."
)]
#[wire_transient(
    frame_id_numbers_present_flag,
    domain = Flag,
    doc = "Flag indicating that frame headers carry explicit frame ID numbers and that ID length fields follow."
)]
#[wire_transient(
    delta_frame_id_length_minus_2,
    domain = Numeric,
    doc = "Four-bit value plus two giving the bit width of delta_frame_id_minus_1 elements used to reference prior frames."
)]
#[wire_transient(
    additional_frame_id_length_minus_1,
    domain = Numeric,
    doc = "Three-bit value plus one added to the delta frame ID width to form the total frame ID bit width (at most 16 bits)."
)]
#[wire_transient(
    use_128x128_superblock,
    domain = Flag,
    doc = "Flag selecting 128x128 luma superblocks instead of 64x64 superblocks."
)]
#[wire_transient(
    enable_filter_intra,
    domain = Flag,
    doc = "Flag allowing recursive filter intra prediction modes in frames of this sequence."
)]
#[wire_transient(
    enable_intra_edge_filter,
    domain = Flag,
    doc = "Flag enabling smoothing and upsampling filters on intra prediction reference edge samples."
)]
#[wire_transient(
    enable_interintra_compound,
    domain = Flag,
    doc = "Flag allowing combined inter and intra compound prediction modes within inter frames."
)]
#[wire_transient(
    enable_masked_compound,
    domain = Flag,
    doc = "Flag allowing wedge and difference-modulated masked compound inter prediction."
)]
#[wire_transient(
    enable_warped_motion,
    domain = Flag,
    doc = "Allows eligible inter frame headers to enable local warped motion prediction with allow_warped_motion."
)]
#[wire_transient(
    enable_dual_filter,
    domain = Flag,
    doc = "Flag allowing separate horizontal and vertical interpolation filters for inter prediction."
)]
#[wire_transient(
    enable_order_hint,
    domain = Flag,
    doc = "Flag enabling picture order hints and gating distance-weighted compound prediction, motion field estimation, and order_hint_bits_minus_1."
)]
#[wire_transient(
    enable_jnt_comp,
    domain = Flag,
    doc = "Flag allowing distance-weighted compound inter prediction based on reference order hints."
)]
#[wire_transient(
    enable_ref_frame_mvs,
    domain = Flag,
    doc = "Flag allowing temporal motion field estimation from previous reference frames."
)]
#[wire_transient(
    seq_choose_screen_content_tools,
    domain = Flag,
    doc = "Lets each frame select screen content tools. A clear bit signals the sequence-wide choice."
)]
#[wire_transient(
    seq_force_screen_content_tools,
    domain = Flag,
    doc = "Sequence-wide screen content tools setting (0 disabled, 1 enabled) signaled when seq_choose_screen_content_tools is clear."
)]
#[wire_transient(
    seq_choose_integer_mv,
    domain = Flag,
    doc = "Lets each frame select integer motion vectors. A clear bit signals the sequence-wide choice."
)]
#[wire_transient(
    seq_force_integer_mv,
    domain = Flag,
    doc = "Sequence-wide integer motion-vector setting (0 fractional allowed, 1 integer forced) signaled when seq_choose_integer_mv is clear."
)]
#[wire_transient(
    order_hint_bits_minus_1,
    domain = Numeric,
    doc = "Three-bit value plus one giving the bit width (1 to 8) of order_hint fields in frame headers."
)]
#[wire_transient(
    enable_superres,
    domain = Flag,
    doc = "Flag allowing frame-level horizontal super-resolution upscaling during decoding."
)]
#[wire_transient(
    enable_cdef,
    domain = Flag,
    doc = "Flag allowing the constrained directional enhancement filter (CDEF) after deblocking."
)]
#[wire_transient(
    enable_restoration,
    domain = Flag,
    doc = "Flag allowing loop restoration filters (Wiener and self-guided) at the end of the in-loop filter stage."
)]
#[wire_transient(
    trailing_one_bit,
    domain = Fixed,
    doc = "Mandatory trailing 1 bit marking the end of sequence_header_obu() before zero alignment bits."
)]
#[wire_transient(
    trailing_zero_bit,
    domain = Reserved,
    doc = "Zero padding bits following trailing_one_bit to byte-align and finish the sequence header OBU."
)]
#[wire_computed(
    resolution,
    domain = Text,
    doc = "Maximum coded dimensions formatted as width x height in pixels, adding one to each signaled maximum."
)]
pub struct Av1SequenceHeader {
    /// Three-bit AV1 profile (0 Main, 1 High, 2 Professional) constraining supported bit depths and chroma subsampling.
    #[wire(values = Av1Profile)]
    pub seq_profile: Av1Profile,
    /// Flag indicating that the coded video sequence contains only a single still picture.
    #[wire(domain = Flag)]
    pub still_picture: bool,
    /// Flag requiring still_picture to be set and omitting timing, multi-operating-point, and inter-frame sequence syntax.
    #[wire(domain = Flag)]
    pub reduced_still_picture_header: bool,
    /// Level index of the current operating point, with 31 denoting maximum parameters. The top-level member represents operating point 0.
    #[wire(values = Av1Level)]
    pub seq_level_idx_0: Av1Level,
    /// Tier of the current operating point, inferred as Main below level 4.0. The top-level member represents operating point 0.
    #[wire(values = Av1Tier)]
    pub seq_tier_0: Av1Tier,
    /// Frames to decode before initial display minus one for the current operating point. The top-level member represents operating point 0.
    #[wire(domain = Numeric)]
    pub initial_display_delay_minus_1_0: Option<Av1InitialDisplayDelay>,
    /// Maximum coded frame width in luma pixels, encoded on the wire as max_frame_width_minus_1.
    #[wire(domain = Numeric, rename = "max_frame_width_minus_1", unit = "px")]
    pub max_frame_width: NonZeroU32,
    /// Maximum coded frame height in luma pixels, encoded on the wire as max_frame_height_minus_1.
    #[wire(domain = Numeric, rename = "max_frame_height_minus_1", unit = "px")]
    pub max_frame_height: NonZeroU32,
    /// Sequence color configuration specifying bit depth, monochrome mode, CICP color description, sample range, and chroma subsampling.
    #[wire(domain = Structure)]
    pub color_config: Av1ColorConfig,
    /// Flag indicating that frame headers in this sequence may signal film grain synthesis parameters.
    #[wire(domain = Flag)]
    pub film_grain_params_present: bool,
    #[wire(skip)]
    pub tools: Av1SequenceTools,
}

fn dimension_width(maximum: NonZeroU32) -> u8 {
    (u32::BITS - (maximum.get() - 1).leading_zeros()).max(1) as u8
}

impl Av1SequenceHeader {
    pub(crate) fn dimension_bits(&self) -> Av1CodecResult<[u8; 2]> {
        let min = [self.max_frame_width, self.max_frame_height].map(dimension_width);
        let widths = self.tools.dimension_bits.unwrap_or(min);
        if widths
            .iter()
            .zip(min)
            .any(|(width, min)| !(min..=16).contains(width))
        {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "frame_size_bits",
                reason: "widths must represent the declared maxima in 1..=16 bits".to_owned(),
            });
        }
        Ok(widths)
    }

    pub fn from_obu(obu: &Av1Obu) -> Av1CodecResult<Self> {
        if obu.header.obu_type != Av1ObuType::SequenceHeader {
            return Err(Av1CodecError::UnexpectedObuType {
                expected: Av1ObuType::SequenceHeader,
                actual: obu.header.obu_type,
            });
        }
        Self::parse_payload(&obu.payload)
    }

    pub fn parse_payload(payload: &[u8]) -> Av1CodecResult<Self> {
        let mut br = MsbBitReader::new(payload);
        Self::decode_bits(&mut br)
    }

    pub fn decode_bits<C: BitCursor>(b: &mut C) -> Av1CodecResult<Self> {
        let f = &Self::F;
        let seq_profile = b.try_map_bits(f.seq_profile, 3, |v| Av1Profile::try_from_u8(v as u8))?;
        let still_picture = b.bit(f.still_picture)?;
        let reduced_still_picture_header =
            b.try_map_bit(f.reduced_still_picture_header, |reduced| {
                if !still_picture && reduced {
                    return Err(Av1CodecError::InvalidSequenceHeader {
                        context: "reduced_still_picture_header",
                        reason: "reduced_still_picture_header=1 requires still_picture=1"
                            .to_owned(),
                    });
                }
                Ok(reduced)
            })?;

        let mut tools = Av1SequenceTools::default();
        let mut seq_level_idx_0 = Av1Level::LEVEL_4_0;
        let mut seq_tier_0 = Av1Tier::Main;
        let mut initial_display_delay_minus_1_0 = None;

        if reduced_still_picture_header {
            seq_level_idx_0 = b.try_map_bits(f.seq_level_idx_0, 5, |v| {
                Ok::<_, Av1CodecError>(Av1Level::from_5bits(v as u8))
            })?;
        } else {
            if b.bit(f.timing_info_present_flag)? {
                let num_units_in_display_tick = b.u32_bits(f.num_units_in_display_tick, 32)?;
                let time_scale = b.u32_bits(f.time_scale, 32)?;
                let num_ticks_per_picture_minus_1 = if b.bit(f.equal_picture_interval)? {
                    Some(b.uvlc(f.num_ticks_per_picture_minus_1)?)
                } else {
                    None
                };
                let decoder_model = if b.bit(f.decoder_model_info_present_flag)? {
                    Some(Av1DecoderModel {
                        buffer_delay_length: b.u8_bits(f.buffer_delay_length_minus_1, 5)? + 1,
                        num_units_in_decoding_tick: b.u32_bits(f.num_units_in_decoding_tick, 32)?,
                        buffer_removal_time_length: b
                            .u8_bits(f.buffer_removal_time_length_minus_1, 5)?
                            + 1,
                        frame_presentation_time_length: b
                            .u8_bits(f.frame_presentation_time_length_minus_1, 5)?
                            + 1,
                    })
                } else {
                    None
                };
                tools.timing = Some(Av1TimingInfo {
                    num_units_in_display_tick,
                    time_scale,
                    num_ticks_per_picture_minus_1,
                    decoder_model,
                });
            }
            let model = tools.timing.and_then(|t| t.decoder_model);
            let initial_display_delay_present_flag = b.bit(f.initial_display_delay_present_flag)?;
            let operating_points_cnt_minus_1 = b.u8_bits(f.operating_points_cnt_minus_1, 5)?;
            for i in 0..=operating_points_cnt_minus_1 {
                let op =
                    b.scope_indexed(f.operating_point, u32::from(i), |ob| -> Av1CodecResult<_> {
                        let idc = ob.u16_bits(f.operating_point_idc, 12)?;
                        let level_idx = ob.try_map_bits(f.seq_level_idx_0, 5, |v| {
                            Ok::<_, Av1CodecError>(Av1Level::from_5bits(v as u8))
                        })?;
                        let tier = if level_idx.get() > 7 {
                            ob.try_map_bit(f.seq_tier_0, |high| {
                                Ok::<_, Av1CodecError>(Av1Tier::from_bool(high))
                            })?
                        } else {
                            Av1Tier::Main
                        };
                        let buffer_delay = if let Some(m) = model
                            && ob.bit(f.decoder_model_present_for_this_op)?
                        {
                            let bits = u32::from(m.buffer_delay_length);
                            Some(Av1BufferDelay {
                                decoder: ob.u32_bits(f.decoder_buffer_delay, bits)?,
                                encoder: ob.u32_bits(f.encoder_buffer_delay, bits)?,
                                low_delay_mode: ob.bit(f.low_delay_mode_flag)?,
                            })
                        } else {
                            None
                        };
                        let mut op_delay = None;
                        if initial_display_delay_present_flag
                            && ob.bit(f.initial_display_delay_present_for_this_op)?
                        {
                            op_delay = Some(ob.try_map_bits(
                                f.initial_display_delay_minus_1_0,
                                4,
                                |v| {
                                    Ok::<_, Av1CodecError>(
                                        Av1InitialDisplayDelay::from_4bits_minus_1(v as u8),
                                    )
                                },
                            )?);
                        }
                        Ok(Av1OperatingPoint {
                            idc,
                            level: level_idx,
                            tier,
                            buffer_delay,
                            initial_display_delay: op_delay,
                        })
                    })?;
                if i == 0 {
                    tools.operating_point_idc_0 = op.idc;
                    tools.buffer_delay_0 = op.buffer_delay;
                    seq_level_idx_0 = op.level;
                    seq_tier_0 = op.tier;
                    initial_display_delay_minus_1_0 = op.initial_display_delay;
                } else {
                    tools.additional_operating_points.push(op);
                }
            }
        }

        let frame_width_bits = u32::from(b.u8_bits(f.frame_width_bits_minus_1, 4)?) + 1;
        let frame_height_bits = u32::from(b.u8_bits(f.frame_height_bits_minus_1, 4)?) + 1;
        let max_frame_width = b.try_map_bits(f.max_frame_width, frame_width_bits, |v| {
            Ok::<_, Av1CodecError>(NonZeroU32::new((v as u32).saturating_add(1)).unwrap())
        })?;
        let max_frame_height = b.try_map_bits(f.max_frame_height, frame_height_bits, |v| {
            Ok::<_, Av1CodecError>(NonZeroU32::new((v as u32).saturating_add(1)).unwrap())
        })?;
        let widths = [frame_width_bits as u8, frame_height_bits as u8];
        if widths != [max_frame_width, max_frame_height].map(dimension_width) {
            tools.dimension_bits = Some(widths);
        }

        tools.read_tools(b, reduced_still_picture_header)?;

        let color_config = b.scope(f.color_config, |cb| {
            Self::parse_color_config_cursor(cb, seq_profile)
        })?;
        let film_grain_params_present = b.bit(f.film_grain_params_present)?;
        crate::obu::trailing_bits(b, f.trailing_one_bit, f.trailing_zero_bit)?;

        b.computed(f.resolution, || {
            (
                SyntaxValue::Text(Cow::Owned(format!("{max_frame_width}x{max_frame_height}"))),
                None,
            )
        });

        Ok(Self {
            seq_profile,
            still_picture,
            reduced_still_picture_header,
            seq_level_idx_0,
            seq_tier_0,
            initial_display_delay_minus_1_0,
            max_frame_width,
            max_frame_height,
            color_config,
            film_grain_params_present,
            tools,
        })
    }

    fn parse_color_config_cursor<C: BitCursor>(
        b: &mut C,
        seq_profile: Av1Profile,
    ) -> Av1CodecResult<Av1ColorConfig> {
        let cf = &Av1ColorConfig::F;
        let high_bitdepth = b.bit(cf.high_bitdepth)?;
        let bit_depth = if seq_profile == Av1Profile::Professional && high_bitdepth {
            if b.bit(cf.twelve_bit)? {
                Av1BitDepth::Bit12
            } else {
                Av1BitDepth::Bit10
            }
        } else if high_bitdepth {
            Av1BitDepth::Bit10
        } else {
            Av1BitDepth::Bit8
        };
        b.computed(cf.bit_depth, || {
            (SyntaxValue::UInt(bit_depth.as_u8().into()), None)
        });

        let mono_chrome = if seq_profile == Av1Profile::High {
            false
        } else {
            b.bit(cf.mono_chrome)?
        };

        let color_description_present = b.bit(cf.color_description_present)?;
        let (color_primaries, transfer_characteristics, matrix_coefficients) =
            if color_description_present {
                (
                    b.try_map_bits(cf.color_primaries, 8, |v| {
                        Ok::<_, Av1CodecError>(CicpColorPrimaries::try_from_u8(v as u8)?)
                    })?,
                    b.try_map_bits(cf.transfer_characteristics, 8, |v| {
                        Ok::<_, Av1CodecError>(CicpTransferCharacteristics::try_from_u8(v as u8)?)
                    })?,
                    b.try_map_bits(cf.matrix_coefficients, 8, |v| {
                        Ok::<_, Av1CodecError>(CicpMatrixCoefficients::try_from_u8(v as u8)?)
                    })?,
                )
            } else {
                (
                    CicpColorPrimaries::Unspecified,
                    CicpTransferCharacteristics::Unspecified,
                    CicpMatrixCoefficients::Unspecified,
                )
            };

        if mono_chrome {
            let color_range = b.bit(cf.color_range)?;
            return Ok(Av1ColorConfig {
                bit_depth,
                mono_chrome: true,
                color_description_present,
                color_primaries,
                transfer_characteristics,
                matrix_coefficients,
                color_range,
                subsampling_x: true,
                subsampling_y: true,
                chroma_sample_position: Av1ChromaSamplePosition::Unknown,
                separate_uv_delta_q: false,
            });
        }

        let (color_range, subsampling_x, subsampling_y, chroma_sample_position) = if color_primaries
            == CicpColorPrimaries::Bt709
            && transfer_characteristics == CicpTransferCharacteristics::Srgb
            && matrix_coefficients == CicpMatrixCoefficients::Identity
        {
            (true, false, false, Av1ChromaSamplePosition::Unknown)
        } else {
            let cr = b.bit(cf.color_range)?;
            let (sx, sy) =
                if let Some(fixed) = seq_profile.fixed_subsampling(bit_depth, mono_chrome) {
                    fixed
                } else {
                    let sx = b.bit(cf.subsampling_x)?;
                    let sy = if sx { b.bit(cf.subsampling_y)? } else { false };
                    (sx, sy)
                };
            let csp = if sx && sy {
                b.try_map_bits(cf.chroma_sample_position, 2, |v| {
                    Ok::<_, Av1CodecError>(Av1ChromaSamplePosition::from_2bits(v as u8))
                })?
            } else {
                Av1ChromaSamplePosition::Unknown
            };
            (cr, sx, sy, csp)
        };

        let separate_uv_delta_q = b.bit(cf.separate_uv_delta_q)?;

        Ok(Av1ColorConfig {
            bit_depth,
            mono_chrome: false,
            color_description_present,
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            color_range,
            subsampling_x,
            subsampling_y,
            chroma_sample_position,
            separate_uv_delta_q,
        })
    }

    /// Inspect a raw `OBU_SEQUENCE_HEADER` payload (without `obu_header()`/`obu_size`).
    #[inline]
    pub fn inspect_payload(payload: &[u8]) -> wire_codec::InspectReport<Self, Av1CodecError> {
        Self::inspect_slice(payload)
    }
}

impl WireInspect for Av1SequenceHeader {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let rem = c.remaining();
        c.msb_bits(Self::F.seq_bits, rem, Self::decode_bits)
    }
}

impl Av1SequenceHeader {
    /// Encode a minimal conformant `OBU_SEQUENCE_HEADER` matching this configuration.
    pub fn to_obu(&self) -> Av1CodecResult<Av1Obu> {
        if !self.still_picture && self.reduced_still_picture_header {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "reduced_still_picture_header",
                reason: "reduced_still_picture_header=1 requires still_picture=1".to_owned(),
            });
        }
        self.seq_level_idx_0.validate_tier(self.seq_tier_0)?;
        if self.max_frame_width.get() > 65_536 || self.max_frame_height.get() > 65_536 {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "max_frame_dimensions",
                reason: format!(
                    "{}x{} exceeds AV1 16-bit max_frame_width/height_minus_1 limit (65536)",
                    self.max_frame_width, self.max_frame_height
                ),
            });
        }
        let cc = &self.color_config;
        if self.seq_profile.validate_depth(cc.bit_depth).is_err() {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "bit_depth",
                reason: format!(
                    "12-bit requires Professional profile (2), got {:?}",
                    self.seq_profile
                ),
            });
        }
        if self.seq_profile.validate_mono(cc.mono_chrome).is_err() {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "mono_chrome",
                reason: "High profile (1) does not allow mono_chrome=1".to_owned(),
            });
        }
        if !cc.valid_for_profile(self.seq_profile) {
            return Err(Av1CodecError::InvalidSequenceHeader {
                context: "color_config",
                reason: "inconsistent profile, bit depth, matrix or chroma subsampling".to_owned(),
            });
        }
        let mut bw = MsbBitWriter::with_capacity(16);
        bw.write_bits(3, u64::from(self.seq_profile.as_u8()))?;
        bw.write_bit(self.still_picture);
        bw.write_bit(self.reduced_still_picture_header);

        self.write_operating_points(&mut bw)?;

        let w_minus_1 = self.max_frame_width.get() - 1;
        let h_minus_1 = self.max_frame_height.get() - 1;
        let [w_bits, h_bits] = self.dimension_bits()?.map(u32::from);
        bw.write_bits(4, u64::from(w_bits - 1))?;
        bw.write_bits(4, u64::from(h_bits - 1))?;
        bw.write_bits(w_bits, u64::from(w_minus_1))?;
        bw.write_bits(h_bits, u64::from(h_minus_1))?;

        self.tools
            .write_tools(&mut bw, self.reduced_still_picture_header)?;

        let cc = &self.color_config;
        bw.write_bit(cc.bit_depth.high_bitdepth());
        if self.seq_profile == Av1Profile::Professional && cc.bit_depth.high_bitdepth() {
            bw.write_bit(cc.bit_depth.twelve_bit());
        }
        if self.seq_profile != Av1Profile::High {
            bw.write_bit(cc.mono_chrome);
        }
        bw.write_bit(cc.color_description_present);
        if cc.color_description_present {
            bw.write_bits(8, u64::from(cc.color_primaries.as_u8()))?;
            bw.write_bits(8, u64::from(cc.transfer_characteristics.as_u8()))?;
            bw.write_bits(8, u64::from(cc.matrix_coefficients.as_u8()))?;
        }
        if cc.mono_chrome {
            bw.write_bit(cc.color_range);
        } else {
            if !cc.is_srgb_identity() {
                bw.write_bit(cc.color_range);
                if self
                    .seq_profile
                    .fixed_subsampling(cc.bit_depth, cc.mono_chrome)
                    .is_none()
                {
                    bw.write_bit(cc.subsampling_x);
                    if cc.subsampling_x {
                        bw.write_bit(cc.subsampling_y);
                    }
                }
                if cc.subsampling_x && cc.subsampling_y {
                    bw.write_bits(2, u64::from(cc.chroma_sample_position.as_u8()))?;
                }
            }
            bw.write_bit(cc.separate_uv_delta_q);
        }
        bw.write_bit(self.film_grain_params_present);
        // AV1 §5.3.4 trailing_bits(): trailing_one_bit (1) + zero alignment bits
        bw.write_rbsp_trailing_bits();

        Ok(Av1Obu::new(Av1ObuType::SequenceHeader, bw.into_bytes()))
    }
}

impl TryFrom<&Av1Obu> for Av1SequenceHeader {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(obu: &Av1Obu) -> Result<Self, Self::Error> {
        Self::from_obu(obu)
    }
}

impl TryFrom<Av1Obu> for Av1SequenceHeader {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(obu: Av1Obu) -> Result<Self, Self::Error> {
        Self::from_obu(&obu)
    }
}

impl TryFrom<&Av1SequenceHeader> for Av1Obu {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(seq: &Av1SequenceHeader) -> Result<Self, Self::Error> {
        seq.to_obu()
    }
}

impl TryFrom<Av1SequenceHeader> for Av1Obu {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(seq: Av1SequenceHeader) -> Result<Self, Self::Error> {
        seq.to_obu()
    }
}

/// Summary extracted by scanning an AV1 Temporal Unit's OBUs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Av1TemporalUnitInfo {
    pub sequence_header: Option<Av1SequenceHeader>,
    pub sequence_header_obu: Option<Av1Obu>,
    pub is_keyframe: bool,
    pub frame_count: u32,
}

/// Check whether an `OBU_FRAME` or `OBU_FRAME_HEADER` payload starts with `KEY_FRAME`
/// and displays it. Only a shown KEY_FRAME resets all slots (AV1 §5.9.2).
pub fn is_av1_frame_obu_keyframe(payload: &[u8], reduced_still_picture_header: bool) -> bool {
    crate::frame::is_shown_key(payload, reduced_still_picture_header)
}

/// Sequence state for incremental keyframe detection across packet boundaries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Av1SequenceState {
    reduced_still_picture_header: bool,
    needs_sequence: bool,
}

impl Av1SequenceState {
    /// An ambiguous replacement never changes the last committed mode. It
    /// suspends use of that mode until a new, valid sequence is observed.
    pub fn invalidate(&mut self) {
        self.needs_sequence = true;
    }

    pub fn install(&mut self, header: &Av1SequenceHeader) {
        self.reduced_still_picture_header = header.reduced_still_picture_header;
        self.needs_sequence = false;
    }

    pub fn needs_sequence(&self) -> bool {
        self.needs_sequence
    }

    pub fn observe(&mut self, obu: &Av1Obu) -> Av1CodecResult<bool> {
        let mut info = Av1TemporalUnitInfo::default();
        if let Err(err) = info.observe(self, obu, || Av1SequenceHeader::from_obu(obu)) {
            self.invalidate();
            return Err(err);
        }
        Ok(info.is_keyframe)
    }
}

impl Av1TemporalUnitInfo {
    pub(crate) fn observe(
        &mut self,
        state: &mut Av1SequenceState,
        obu: &Av1Obu,
        sequence: impl FnOnce() -> Av1CodecResult<Av1SequenceHeader>,
    ) -> Av1CodecResult<()> {
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                let parsed = sequence()?;
                state.install(&parsed);
                self.sequence_header = Some(parsed);
                self.sequence_header_obu = Some(obu.clone());
            }
            Av1ObuType::Frame | Av1ObuType::FrameHeader => {
                if self.frame_count == 0 {
                    self.is_keyframe = !state.needs_sequence
                        && is_av1_frame_obu_keyframe(
                            &obu.payload,
                            state.reduced_still_picture_header,
                        );
                }
                self.frame_count += 1;
            }
            _ => {}
        }
        Ok(())
    }
}

/// Inspect a complete temporal unit. A malformed in-band header invalidates
/// the unit even when an earlier header was valid.
pub fn inspect_av1_obus(obus: &[Av1Obu]) -> Av1CodecResult<Av1TemporalUnitInfo> {
    Av1ObuStream::check_count(obus.len())?;
    let mut info = Av1TemporalUnitInfo::default();
    let mut state = Av1SequenceState::default();
    for (index, obu) in obus.iter().enumerate() {
        info.observe(&mut state, obu, || Av1SequenceHeader::from_obu(obu))
            .ctx(Av1CodecError::StreamObu, |error| {
                frame!("av1.inspect_obu", index).with_reason(error.diagnostic())
            })?;
    }
    Ok(info)
}

/// Inspect a raw low-overhead AV1 OBU sample (`Bytes`) for `SequenceHeader` and `KEY_FRAME`.
pub fn inspect_av1_sample(sample: Bytes) -> Av1CodecResult<Av1TemporalUnitInfo> {
    Ok(Av1ObuStream::decode_exact(sample)?.info)
}
