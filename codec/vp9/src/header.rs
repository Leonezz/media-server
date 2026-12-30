//! VP9 Bitstream Specification §6.2 Uncompressed Header parser & header writer.

use std::num::NonZeroU32;

use codec_vp8::vpcc::{
    VpBitDepth, VpChromaSubsampling, VpMatrixCoefficients, VpProfile, VpTransferCharacteristics,
};
use wire_codec::{
    BitCursor, BitWrite, ByteCursor, ByteReader, InspectLabel, MsbBitReader, MsbBitWriter,
    StructSchema, SyntaxValue, WireDecode, WireInspect, WireSchema, cicp::CicpColorPrimaries,
};

use crate::errors::{Vp9CodecError, Vp9CodecResult};

/// Normative 2-bit `frame_marker` at the start of every VP9 frame (`0b10` = `2`, §6.2).
pub const VP9_FRAME_MARKER: u8 = 0b10;

/// Normative 3-byte `frame_sync_code` in VP9 keyframe and intra-only headers (`0x49 0x83 0x42`, §6.2.1).
pub const VP9_FRAME_SYNC_CODE: [u8; 3] = [0x49, 0x83, 0x42];

/// Normative VP9 coding profile (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, InspectLabel)]
#[inspect(table = "vp9.profile", spec = media_standards::VP9, clause = "7.2")]
pub enum Vp9Profile {
    /// Profile 0: 8-bit sample depth, 4:2:0 chroma subsampling only.
    #[default]
    Profile0 = 0,
    /// Profile 1: 8-bit sample depth, 4:2:2 / 4:4:4 / 4:4:0 chroma subsampling.
    Profile1 = 1,
    /// Profile 2: 10-bit or 12-bit sample depth, 4:2:0 chroma subsampling only.
    Profile2 = 2,
    /// Profile 3: 10-bit or 12-bit sample depth, 4:2:2 / 4:4:4 / 4:4:0 chroma subsampling.
    Profile3 = 3,
}

impl Vp9Profile {
    pub fn try_from_u8(val: u8) -> Vp9CodecResult<Self> {
        match val {
            0 => Ok(Self::Profile0),
            1 => Ok(Self::Profile1),
            2 => Ok(Self::Profile2),
            3 => Ok(Self::Profile3),
            other => Err(Vp9CodecError::InvalidProfile(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn is_high_bit_depth(self) -> bool {
        matches!(self, Self::Profile2 | Self::Profile3)
    }

    #[inline]
    pub const fn allows_non_420(self) -> bool {
        matches!(self, Self::Profile1 | Self::Profile3)
    }

    fn check_space(self, space: Vp9ColorSpace) -> Vp9CodecResult<Vp9ColorSpace> {
        match space {
            Vp9ColorSpace::Reserved => Err(Vp9CodecError::InvalidColorSpace(space.as_u8())),
            Vp9ColorSpace::Srgb if !self.allows_non_420() => {
                Err(Vp9CodecError::InvalidSrgbProfile(self.as_u8()))
            }
            _ => Ok(space),
        }
    }

    fn check_sampling(self, x: bool, y: bool) -> Vp9CodecResult<()> {
        // §7.2.2: profiles 0 and 2 imply 4:2:0. Profiles 1 and 3 require
        // at least one full-resolution chroma axis.
        if self.allows_non_420() == (x && y) {
            return Err(Vp9CodecError::InvalidSampling {
                profile: self.as_u8(),
                x,
                y,
            });
        }
        Ok(())
    }
}

impl TryFrom<u8> for Vp9Profile {
    type Error = Vp9CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Vp9Profile> for u8 {
    #[inline]
    fn from(profile: Vp9Profile) -> Self {
        profile.as_u8()
    }
}

impl From<VpProfile> for Vp9Profile {
    #[inline]
    fn from(p: VpProfile) -> Self {
        match p {
            VpProfile::Profile0 => Self::Profile0,
            VpProfile::Profile1 => Self::Profile1,
            VpProfile::Profile2 => Self::Profile2,
            VpProfile::Profile3 => Self::Profile3,
        }
    }
}

impl From<Vp9Profile> for VpProfile {
    #[inline]
    fn from(p: Vp9Profile) -> Self {
        match p {
            Vp9Profile::Profile0 => Self::Profile0,
            Vp9Profile::Profile1 => Self::Profile1,
            Vp9Profile::Profile2 => Self::Profile2,
            Vp9Profile::Profile3 => Self::Profile3,
        }
    }
}

/// VP9 coded frame prediction type (`0` = `KeyFrame`, `1` = `NonKeyFrame`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vp9.frame_type", spec = media_standards::VP9, clause = "7.2")]
pub enum Vp9FrameType {
    /// Independent keyframe resetting all reference slots and probability contexts.
    KeyFrame = 0,
    /// Non-keyframe (predicted interframe or hidden intra-only frame).
    NonKeyFrame = 1,
}

impl Vp9FrameType {
    #[inline]
    pub const fn is_keyframe(self) -> bool {
        matches!(self, Self::KeyFrame)
    }
}

/// VP9 `color_space` 3-bit enumeration.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vp9.color_space", spec = media_standards::VP9, clause = "7.2.2")]
pub enum Vp9ColorSpace {
    /// Unknown or unspecified color space.
    #[default]
    Unknown = 0,
    /// Rec. ITU-R BT.601-7 YCbCr.
    Bt601 = 1,
    /// Rec. ITU-R BT.709 YCbCr.
    Bt709 = 2,
    /// SMPTE 170M YCbCr.
    Smpte170 = 3,
    /// SMPTE 240M YCbCr.
    Smpte240 = 4,
    /// Rec. ITU-R BT.2020 non-constant luminance YCbCr.
    Bt2020 = 5,
    /// Reserved color space code point.
    #[inspect(status = reserved)]
    Reserved = 6,
    /// sRGB / RGB identity matrix (requires full range and 4:4:4 in profile 1 or 3).
    Srgb = 7,
}

impl Vp9ColorSpace {
    #[inline]
    pub const fn from_3bits(bits: u8) -> Self {
        match bits & 0x07 {
            0 => Self::Unknown,
            1 => Self::Bt601,
            2 => Self::Bt709,
            3 => Self::Smpte170,
            4 => Self::Smpte240,
            5 => Self::Bt2020,
            6 => Self::Reserved,
            _ => Self::Srgb,
        }
    }

    pub const fn try_from_u8(val: u8) -> Vp9CodecResult<Self> {
        match val {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Bt601),
            2 => Ok(Self::Bt709),
            3 => Ok(Self::Smpte170),
            4 => Ok(Self::Smpte240),
            5 => Ok(Self::Bt2020),
            6 => Ok(Self::Reserved),
            7 => Ok(Self::Srgb),
            other => Err(Vp9CodecError::InvalidColorSpace(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Map VP9 `color_space` to the ISO/IEC 23001-8:2016 code points used by `vpcC`.
    pub const fn to_cicp_triplet(
        self,
    ) -> (
        CicpColorPrimaries,
        VpTransferCharacteristics,
        VpMatrixCoefficients,
    ) {
        match self {
            Self::Bt601 | Self::Smpte170 => (
                CicpColorPrimaries::Bt601,
                VpTransferCharacteristics::Bt601,
                VpMatrixCoefficients::Bt601,
            ),
            Self::Bt709 => (
                CicpColorPrimaries::Bt709,
                VpTransferCharacteristics::Bt709,
                VpMatrixCoefficients::Bt709,
            ),
            Self::Smpte240 => (
                CicpColorPrimaries::Smpte240,
                VpTransferCharacteristics::Smpte240,
                VpMatrixCoefficients::Smpte240,
            ),
            Self::Bt2020 => (
                CicpColorPrimaries::Bt2020,
                VpTransferCharacteristics::Bt2020_10Bit,
                VpMatrixCoefficients::Bt2020Ncl,
            ),
            Self::Srgb => (
                CicpColorPrimaries::Bt709,
                VpTransferCharacteristics::Srgb,
                VpMatrixCoefficients::Identity,
            ),
            Self::Unknown | Self::Reserved => (
                CicpColorPrimaries::Unspecified,
                VpTransferCharacteristics::Unspecified,
                VpMatrixCoefficients::Unspecified,
            ),
        }
    }
}

impl TryFrom<u8> for Vp9ColorSpace {
    type Error = Vp9CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Vp9ColorSpace> for u8 {
    #[inline]
    fn from(cs: Vp9ColorSpace) -> Self {
        cs.as_u8()
    }
}

/// VP9 `color_range` flag (`0` = Studio swing, `1` = Full swing).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vp9.color_range", spec = media_standards::VP9, clause = "7.2.2")]
pub enum Vp9ColorRange {
    /// Studio (limited) luma and chroma swing.
    #[default]
    StudioSwing = 0,
    /// Full sample value range.
    FullSwing = 1,
}

impl Vp9ColorRange {
    #[inline]
    pub const fn from_bool(full: bool) -> Self {
        if full {
            Self::FullSwing
        } else {
            Self::StudioSwing
        }
    }

    #[inline]
    pub const fn is_full_range(self) -> bool {
        matches!(self, Self::FullSwing)
    }
}

/// Parsed VP9 §6.2.2 `color_config()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9ColorConfig {
    pub bit_depth: VpBitDepth,
    pub color_space: Vp9ColorSpace,
    pub color_range: Vp9ColorRange,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
}

impl Default for Vp9ColorConfig {
    fn default() -> Self {
        Self {
            bit_depth: VpBitDepth::Bit8,
            color_space: Vp9ColorSpace::Unknown,
            color_range: Vp9ColorRange::StudioSwing,
            subsampling_x: true,
            subsampling_y: true,
        }
    }
}

impl Vp9ColorConfig {
    /// Log2 horizontal and vertical sample spacing on the native plane.
    #[cfg(feature = "decode")]
    pub(crate) fn subsampling(self, plane: usize) -> (usize, usize) {
        if plane == 0 {
            (0, 0)
        } else {
            (
                usize::from(self.subsampling_x),
                usize::from(self.subsampling_y),
            )
        }
    }

    pub(crate) fn validate_for(self, profile: Vp9Profile) -> Vp9CodecResult<()> {
        profile.check_space(self.color_space)?;
        let depth = self.bit_depth.as_u8();
        if profile.is_high_bit_depth() != (depth > 8) {
            return Err(Vp9CodecError::InvalidDepth {
                profile: profile.as_u8(),
                depth,
            });
        }
        if self.color_space == Vp9ColorSpace::Srgb
            && (!self.color_range.is_full_range() || self.subsampling_x || self.subsampling_y)
        {
            return Err(Vp9CodecError::InvalidSrgbFormat);
        }
        profile.check_sampling(self.subsampling_x, self.subsampling_y)
    }

    /// Raw VP9 signals sample spacing only. Both vpcC siting values
    /// describe 4:2:0, while neither can stand in for raw 4:4:0.
    pub fn matches_vpcc_sampling(&self, declared: VpChromaSubsampling) -> bool {
        use VpChromaSubsampling::*;
        self.vpcc_chroma_subsampling().is_ok_and(|raw| {
            raw == declared || (raw == Yuv420Vertical && declared == Yuv420Colocated)
        })
    }

    /// Map `(subsampling_x, subsampling_y)` to `VPCodecConfigurationRecord` [`VpChromaSubsampling`].
    #[inline]
    pub const fn vpcc_chroma_subsampling(&self) -> Vp9CodecResult<VpChromaSubsampling> {
        Ok(match (self.subsampling_x, self.subsampling_y) {
            (true, true) => VpChromaSubsampling::Yuv420Vertical,
            (true, false) => VpChromaSubsampling::Yuv422,
            (false, false) => VpChromaSubsampling::Yuv444,
            (false, true) => return Err(Vp9CodecError::UnrepresentableChroma440),
        })
    }
}

/// Resolution and color metadata carried by a VP9 keyframe or intra-only frame (§6.2.1–§6.2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp9IntraFrameInfo {
    pub color_config: Vp9ColorConfig,
    /// Coded width in pixels (`1..=65536`).
    pub width: NonZeroU32,
    /// Coded height in pixels (`1..=65536`).
    pub height: NonZeroU32,
    /// Display render width in pixels (`1..=65536`).
    pub render_width: NonZeroU32,
    /// Display render height in pixels (`1..=65536`).
    pub render_height: NonZeroU32,
}

/// Concrete VP9 uncompressed header variants (§6.2), making invalid field combinations unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vp9FrameHeaderKind {
    /// `show_existing_frame == 1`: outputs reference buffer `frame_to_show_map_idx` (`0..=7`) directly.
    ShowExistingFrame { frame_to_show_map_idx: u8 },
    /// `frame_type == KEY_FRAME` (`0`): independent sync point carrying `color_config` and dimensions.
    KeyFrame {
        show_frame: bool,
        error_resilient_mode: bool,
        info: Vp9IntraFrameInfo,
    },
    /// `frame_type == NON_KEY_FRAME` (`1`) with `intra_only == 1` (`show_frame == 0`).
    IntraOnly {
        error_resilient_mode: bool,
        refresh_frame_flags: u8,
        info: Vp9IntraFrameInfo,
    },
    /// `frame_type == NON_KEY_FRAME` (`1`) with `intra_only == 0` (predicted interframe).
    InterFrame {
        show_frame: bool,
        error_resilient_mode: bool,
        refresh_frame_flags: u8,
    },
}

wire_codec::value_table! {
    ResetFrameContext, "vp9.reset_frame_context", media_standards::VP9, "7.2",
    [
        (Range(0, 1), Assigned, "No reset", "Keep the saved entropy contexts."),
        (Exact(2), Assigned, "Reset selected", "Reset the context selected by frame_context_idx to its defaults."),
        (Exact(3), Assigned, "Reset all", "Reset all four saved entropy contexts to their defaults."),
    ]
}

// The bit in color_config is a selector, not a literal depth such as the vpcC field.
wire_codec::value_table! {
    HighBitDepth, "vp9.ten_or_twelve_bit", media_standards::VP9, "7.2.2",
    [
        (Exact(0), Assigned, "10-bit", "Use ten bits per sample in profile 2 or 3."),
        (Exact(1), Assigned, "12-bit", "Use twelve bits per sample in profile 2 or 3."),
    ]
}

/// Uncompressed VP9 frame header prefix covering profile, sync code, color config, dimensions, and context control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vp9_uncompressed_header", spec = media_standards::VP9, syntax = "6.2", semantics = "7.2")]
#[wire_scope(
    header_bits,
    local,
    doc = "Byte-aligned prefix containing the frame marker and leading header flags."
)]
#[wire_transient(
    unparsed_header_bits,
    local,
    doc = "Bits of subsequent syntax sharing the last byte of the header prefix."
)]
#[wire_transient(
    zero_bit,
    domain = Reserved,
    syntax = "6.1.1",
    constraint = "6.1.1",
    doc = "Trailing alignment bit padding the uncompressed header to a byte boundary.",
    note = "Must be 0."
)]
#[wire_scope(
    color_config,
    syntax = "6.2.2",
    semantics = "7.2.2",
    doc = "Bit depth, color space, sample range, and chroma subsampling parameters."
)]
#[wire_transient(
    frame_marker,
    domain = Fixed,
    syntax = "6.2",
    semantics = "7.2",
    constraint = "7.2",
    doc = "2-bit VP9 frame marker starting every frame.",
    note = "Must equal 2 (0b10)."
)]
#[wire_transient(
    profile_low_bit,
    domain = Contextual,
    syntax = "6.2",
    semantics = "7.2",
    doc = "Low bit of the profile number, computed as profile_low_bit + 2 * profile_high_bit."
)]
#[wire_transient(
    profile_high_bit,
    domain = Contextual,
    syntax = "6.2",
    semantics = "7.2",
    doc = "High bit of the profile number, computed as profile_low_bit + 2 * profile_high_bit."
)]
#[wire_transient(
    reserved_zero,
    domain = Reserved,
    syntax = "6.2",
    syntax = "6.2.2",
    constraint = "7.2",
    doc = "Reserved zero bit following Profile 3 profile bits or inside color_config.",
    note = "Must be 0."
)]
#[wire_transient(
    show_existing_frame,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "1-bit flag instructing the decoder to redisplay an already decoded reference slot without coded frame data."
)]
#[wire_transient(
    frame_to_show_map_idx,
    domain = Numeric,
    syntax = "6.2",
    semantics = "7.2",
    doc = "3-bit reference buffer slot index (0..=7) output when show_existing_frame is 1."
)]
#[wire_transient(
    frame_type,
    syntax = "6.2",
    semantics = "7.2",
    values = Vp9FrameType,
    doc = "1-bit coded frame prediction type (0 = KEY_FRAME, 1 = NON_KEY_FRAME)."
)]
#[wire_transient(
    show_frame,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "1-bit flag controlling whether this decoded frame is output immediately (1) or kept hidden as a reference (0)."
)]
#[wire_transient(
    error_resilient_mode,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "1-bit flag disabling cross-frame probability adaptation and temporal MV prediction for independent decoding."
)]
#[wire_transient(
    intra_only,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "1-bit flag on hidden non-keyframes indicating an intra-only frame carrying a sync code and dimensions."
)]
#[wire_transient(
    reset_frame_context,
    values = ResetFrameContext,
    syntax = "6.2",
    semantics = "7.2",
    doc = "2-bit context reset control on non-resilient intra-only/inter frames (0–1 = none, 2 = reset selected context, 3 = reset all 4 contexts)."
)]
#[wire_transient(
    refresh_frame_context,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "1-bit flag saving backward-adapted probability updates back into the selected entropy context after decoding."
)]
#[wire_transient(
    frame_parallel_decoding_mode,
    domain = Flag,
    syntax = "6.2",
    semantics = "7.2",
    doc = "1-bit flag disabling backward probability adaptation so subsequent frames can parse entropy data in parallel."
)]
#[wire_transient(
    frame_context_idx,
    domain = Numeric,
    syntax = "6.2",
    semantics = "7.2",
    doc = "2-bit index (0..=3) selecting which of the 4 persistent entropy probability contexts is loaded and updated."
)]
#[wire_transient(
    frame_sync_code,
    domain = Fixed,
    hex,
    syntax = "6.2.1",
    semantics = "7.2.1",
    constraint = "7.2.1",
    doc = "3-byte synchronization code present in keyframe and intra-only headers.",
    note = "Must equal 0x49 0x83 0x42."
)]
#[wire_transient(
    ten_or_twelve_bit,
    values = HighBitDepth,
    syntax = "6.2.2",
    semantics = "7.2.2",
    doc = "1-bit high bit-depth selector for profiles 2 and 3 (0 = 10-bit, 1 = 12-bit)."
)]
#[wire_transient(
    color_space,
    syntax = "6.2.2",
    semantics = "7.2.2",
    values = Vp9ColorSpace,
    constraint = "7.2.2",
    doc = "3-bit coded color space identifier (0..=7).",
    note = "Value 6 is reserved; sRGB (7) requires profile 1 or 3 with 4:4:4 full range."
)]
#[wire_transient(
    color_range,
    syntax = "6.2.2",
    semantics = "7.2.2",
    values = Vp9ColorRange,
    doc = "1-bit sample range flag (0 = studio swing, 1 = full swing; implicit 1 for sRGB)."
)]
#[wire_transient(
    subsampling_x,
    domain = Flag,
    syntax = "6.2.2",
    semantics = "7.2.2",
    doc = "1-bit horizontal chroma subsampling flag (1 = half width, 0 = full width; implicit 1 for profiles 0 and 2)."
)]
#[wire_transient(
    subsampling_y,
    domain = Flag,
    syntax = "6.2.2",
    semantics = "7.2.2",
    constraint = "7.2.2",
    doc = "1-bit vertical chroma subsampling flag (1 = half height, 0 = full height; profiles 1 and 3 forbid 4:2:0).",
    note = "subsampling_x and subsampling_y cannot both be 1 in profile 1 or 3."
)]
#[wire_transient(
    refresh_frame_flags,
    domain = Bitmask,
    hex,
    syntax = "6.2",
    semantics = "7.2",
    doc = "Bit i set replaces reference buffer slot i with this decoded frame (bit 0 is the least significant bit)."
)]
#[wire_transient(
    frame_width_minus_1,
    domain = Numeric,
    unit = "px",
    syntax = "6.2.3",
    semantics = "7.2.3",
    doc = "16-bit coded frame width minus one (yields 1..=65536 px)."
)]
#[wire_transient(
    frame_height_minus_1,
    domain = Numeric,
    unit = "px",
    syntax = "6.2.3",
    semantics = "7.2.3",
    doc = "16-bit coded frame height minus one (yields 1..=65536 px)."
)]
#[wire_transient(
    render_and_frame_size_different,
    domain = Flag,
    syntax = "6.2.4",
    semantics = "7.2.4",
    doc = "1-bit flag indicating explicit display render dimensions follow rather than matching coded dimensions."
)]
#[wire_transient(
    render_width_minus_1,
    domain = Numeric,
    unit = "px",
    syntax = "6.2.4",
    semantics = "7.2.4",
    doc = "16-bit display render width minus one (yields 1..=65536 px)."
)]
#[wire_transient(
    render_height_minus_1,
    domain = Numeric,
    unit = "px",
    syntax = "6.2.4",
    semantics = "7.2.4",
    doc = "16-bit display render height minus one (yields 1..=65536 px)."
)]
pub struct Vp9FrameHeader {
    /// Decoded VP9 coding profile (0..=3) assembled from profile_low_bit and profile_high_bit.
    #[wire(derived, values = Vp9Profile)]
    pub profile: Vp9Profile,
    /// Decoded uncompressed header variant (show-existing, keyframe, intra-only, or interframe).
    #[wire(domain = Structure)]
    pub kind: Vp9FrameHeaderKind,
}

impl Vp9FrameHeader {
    /// Inspect the leading uncompressed header of a single VP9 raw frame in O(1) without allocating.
    pub fn inspect(raw: &[u8]) -> Vp9CodecResult<Self> {
        if raw.is_empty() {
            return Err(Vp9CodecError::EmptyFrame);
        }
        let mut br = MsbBitReader::new(raw);
        Self::decode_bits(&mut br)
    }

    pub fn decode_bits<C: BitCursor>(b: &mut C) -> Vp9CodecResult<Self> {
        match FrameStart::read(b)? {
            FrameStart::Existing(h) => Ok(h),
            FrameStart::Coded(start) => start.read_summary(b).map(|(h, _)| h),
        }
    }

    #[inline]
    pub const fn is_keyframe(&self) -> bool {
        matches!(self.kind, Vp9FrameHeaderKind::KeyFrame { .. })
    }

    pub(crate) const fn resilient(&self) -> bool {
        match self.kind {
            Vp9FrameHeaderKind::KeyFrame {
                error_resilient_mode,
                ..
            }
            | Vp9FrameHeaderKind::IntraOnly {
                error_resilient_mode,
                ..
            }
            | Vp9FrameHeaderKind::InterFrame {
                error_resilient_mode,
                ..
            } => error_resilient_mode,
            Vp9FrameHeaderKind::ShowExistingFrame { .. } => false,
        }
    }

    pub const fn shown(&self) -> bool {
        match self.kind {
            Vp9FrameHeaderKind::ShowExistingFrame { .. } => true,
            Vp9FrameHeaderKind::KeyFrame { show_frame, .. }
            | Vp9FrameHeaderKind::InterFrame { show_frame, .. } => show_frame,
            Vp9FrameHeaderKind::IntraOnly { .. } => false,
        }
    }

    pub const fn refresh_frame_flags(&self) -> u8 {
        match self.kind {
            Vp9FrameHeaderKind::ShowExistingFrame { .. } => 0,
            Vp9FrameHeaderKind::KeyFrame { .. } => 255,
            Vp9FrameHeaderKind::IntraOnly {
                refresh_frame_flags,
                ..
            }
            | Vp9FrameHeaderKind::InterFrame {
                refresh_frame_flags,
                ..
            } => refresh_frame_flags,
        }
    }

    #[inline]
    pub const fn intra_info(&self) -> Option<&Vp9IntraFrameInfo> {
        match &self.kind {
            Vp9FrameHeaderKind::KeyFrame { info, .. }
            | Vp9FrameHeaderKind::IntraOnly { info, .. } => Some(info),
            _ => None,
        }
    }

    /// Encode this header prefix into bytes (padded to byte alignment with `payload_tail`),
    /// useful for constructing normative VP9 bitstream test vectors.
    pub fn encode_prefix_with_tail(&self, payload_tail: &[u8]) -> Vp9CodecResult<Vec<u8>> {
        if matches!(self.kind, Vp9FrameHeaderKind::ShowExistingFrame { .. }) {
            validate_redisplay_padding(payload_tail)?;
        }
        let mut bw = MsbBitWriter::with_capacity(16 + payload_tail.len());
        bw.write_bits(2, u64::from(VP9_FRAME_MARKER))?;
        let p = self.profile.as_u8();
        bw.write_bit((p & 0x01) != 0);
        bw.write_bit(((p >> 1) & 0x01) != 0);
        if self.profile == Vp9Profile::Profile3 {
            bw.write_bit(false);
        }
        match &self.kind {
            Vp9FrameHeaderKind::ShowExistingFrame {
                frame_to_show_map_idx,
            } => {
                bw.write_bit(true);
                bw.write_bits(3, u64::from(*frame_to_show_map_idx & 0x07))?;
            }
            Vp9FrameHeaderKind::KeyFrame {
                show_frame,
                error_resilient_mode,
                info,
            } => {
                bw.write_bit(false);
                bw.write_bit(false); // KEY_FRAME = 0
                bw.write_bit(*show_frame);
                bw.write_bit(*error_resilient_mode);
                write_sync_code(&mut bw)?;
                write_color_config(&mut bw, self.profile, &info.color_config)?;
                write_frame_and_render_size(&mut bw, info)?;
            }
            Vp9FrameHeaderKind::IntraOnly {
                error_resilient_mode,
                refresh_frame_flags,
                info,
            } => {
                bw.write_bit(false);
                bw.write_bit(true); // NON_KEY_FRAME = 1
                bw.write_bit(false); // show_frame = 0 (required for intra_only)
                bw.write_bit(*error_resilient_mode);
                bw.write_bit(true); // intra_only = 1
                if !*error_resilient_mode {
                    bw.write_bits(2, 0)?;
                }
                write_sync_code(&mut bw)?;
                if self.profile != Vp9Profile::Profile0 {
                    write_color_config(&mut bw, self.profile, &info.color_config)?;
                }
                bw.write_bits(8, u64::from(*refresh_frame_flags))?;
                write_frame_and_render_size(&mut bw, info)?;
            }
            Vp9FrameHeaderKind::InterFrame {
                show_frame,
                error_resilient_mode,
                refresh_frame_flags,
            } => {
                bw.write_bit(false);
                bw.write_bit(true); // NON_KEY_FRAME = 1
                bw.write_bit(*show_frame);
                bw.write_bit(*error_resilient_mode);
                if !*show_frame {
                    bw.write_bit(false); // intra_only = 0
                }
                if !*error_resilient_mode {
                    bw.write_bits(2, 0)?;
                }
                bw.write_bits(8, u64::from(*refresh_frame_flags))?;
            }
        }
        let mut out = bw.into_vec();
        out.extend_from_slice(payload_tail);
        Ok(out)
    }
}

/// The byte-aligned split is shared by the lightweight probe and the stateful
/// decoder. Frame dimensions may be selected from a previous reference.
pub(crate) enum FrameStart {
    Existing(Vp9FrameHeader),
    Coded(CodedFrame),
}

pub(crate) struct CodedFrame {
    pub profile: Vp9Profile,
    is_non_key: bool,
    show_frame: bool,
    error_resilient_mode: Option<bool>,
}

pub(crate) fn read_trailing_bits(b: &mut impl BitCursor) -> Vp9CodecResult<()> {
    while !b.is_byte_aligned() {
        b.try_map_bit(Vp9FrameHeader::F.zero_bit, |bit| {
            if bit {
                return Err(Vp9CodecError::NonZeroReservedBit {
                    context: "zero_bit",
                });
            }
            Ok(bit)
        })?;
    }
    Ok(())
}

fn validate_redisplay_padding(bytes: &[u8]) -> Vp9CodecResult<()> {
    if bytes.iter().any(|&byte| byte != 0) {
        return Err(Vp9CodecError::NonZeroReservedBit {
            context: "padding_bit",
        });
    }
    Ok(())
}

impl FrameStart {
    pub(crate) fn read_wire(c: &mut impl ByteCursor) -> Vp9CodecResult<Self> {
        if !c.has_remaining() {
            return Err(Vp9CodecError::EmptyFrame);
        }
        let start =
            c.msb_prefix::<2, _, _, _, _>(Vp9FrameHeader::F.header_bits, |b| Self::read(b))?;
        if matches!(start, Self::Existing(_)) && c.has_remaining() {
            c.try_map_bytes(Vp9Frame::F.padding, c.remaining(), |bytes| {
                validate_redisplay_padding(&bytes)
            })?;
        }
        Ok(start)
    }

    fn read(b: &mut impl BitCursor) -> Vp9CodecResult<Self> {
        let f = &Vp9FrameHeader::F;
        let _marker = b.try_map_bits(f.frame_marker, 2, |m| {
            let m = m as u8;
            if m != VP9_FRAME_MARKER {
                return Err(Vp9CodecError::InvalidFrameMarker(m));
            }
            Ok(m)
        })?;
        let profile_low = u8::from(b.bit(f.profile_low_bit)?);
        let profile_high = u8::from(b.bit(f.profile_high_bit)?);
        let profile = Vp9Profile::try_from_u8((profile_high << 1) | profile_low)?;
        b.computed(f.profile, || {
            (SyntaxValue::UInt(profile.as_u8().into()), None)
        });
        if profile == Vp9Profile::Profile3 {
            let _res = b.try_map_bit(f.reserved_zero, |bit| {
                if bit {
                    return Err(Vp9CodecError::NonZeroReservedBit {
                        context: "profile 3 reserved_zero",
                    });
                }
                Ok(bit)
            })?;
        }

        if b.bit(f.show_existing_frame)? {
            let idx = b.u8_bits(f.frame_to_show_map_idx, 3)?;
            read_trailing_bits(b)?;
            return Ok(Self::Existing(Vp9FrameHeader {
                profile,
                kind: Vp9FrameHeaderKind::ShowExistingFrame {
                    frame_to_show_map_idx: idx,
                },
            }));
        }

        let is_non_key = b.bit(f.frame_type)?;
        let show_frame = b.bit(f.show_frame)?;
        // Profile 3 has an extra reserved bit. Leave error_resilient_mode
        // in the following byte in that profile only.
        let error_resilient_mode = (profile != Vp9Profile::Profile3)
            .then(|| b.bit(f.error_resilient_mode))
            .transpose()?;
        Ok(Self::Coded(CodedFrame {
            profile,
            is_non_key,
            show_frame,
            error_resilient_mode,
        }))
    }
}

impl CodedFrame {
    pub(crate) fn read_summary(
        self,
        b: &mut impl BitCursor,
    ) -> Vp9CodecResult<(Vp9FrameHeader, u8)> {
        let f = &Vp9FrameHeader::F;
        let Self {
            profile,
            is_non_key,
            show_frame,
            error_resilient_mode,
        } = self;
        let error_resilient_mode = match error_resilient_mode {
            Some(mode) => mode,
            None => b.bit(f.error_resilient_mode)?,
        };
        if !is_non_key {
            verify_sync_code_cursor(b)?;
            let color_config =
                b.scope(f.color_config, |cb| read_color_config_cursor(cb, profile))?;
            let (width, height, render_width, render_height) =
                read_frame_and_render_size_cursor(b)?;
            return Ok((
                Vp9FrameHeader {
                    profile,
                    kind: Vp9FrameHeaderKind::KeyFrame {
                        show_frame,
                        error_resilient_mode,
                        info: Vp9IntraFrameInfo {
                            color_config,
                            width,
                            height,
                            render_width,
                            render_height,
                        },
                    },
                },
                0,
            ));
        }

        let intra_only = if !show_frame {
            b.bit(f.intra_only)?
        } else {
            false
        };
        let reset = if error_resilient_mode {
            0
        } else {
            b.u8_bits(f.reset_frame_context, 2)?
        };

        if intra_only {
            verify_sync_code_cursor(b)?;
            let color_config = if profile != Vp9Profile::Profile0 {
                b.scope(f.color_config, |cb| read_color_config_cursor(cb, profile))?
            } else {
                Vp9ColorConfig {
                    bit_depth: VpBitDepth::Bit8,
                    color_space: Vp9ColorSpace::Bt601,
                    color_range: Vp9ColorRange::StudioSwing,
                    subsampling_x: true,
                    subsampling_y: true,
                }
            };
            let refresh_frame_flags = b.u8_bits(f.refresh_frame_flags, 8)?;
            let (width, height, render_width, render_height) =
                read_frame_and_render_size_cursor(b)?;
            return Ok((
                Vp9FrameHeader {
                    profile,
                    kind: Vp9FrameHeaderKind::IntraOnly {
                        error_resilient_mode,
                        refresh_frame_flags,
                        info: Vp9IntraFrameInfo {
                            color_config,
                            width,
                            height,
                            render_width,
                            render_height,
                        },
                    },
                },
                reset,
            ));
        }

        Ok((
            Vp9FrameHeader {
                profile,
                kind: Vp9FrameHeaderKind::InterFrame {
                    show_frame,
                    error_resilient_mode,
                    refresh_frame_flags: b.u8_bits(f.refresh_frame_flags, 8)?,
                },
            },
            reset,
        ))
    }
}

/// What the first frame in a sample establishes for a cold decoder (§8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vp9Restart {
    /// All contexts and reference slots are initialized by this frame.
    Independent,
    /// This frame initializes its own context. Later frames may still
    /// require earlier state, so only start here at a sequence boundary.
    SequenceStart,
    /// Needs at least one previously initialized context or reference.
    Dependent,
}

pub(crate) struct ContextControl {
    #[cfg(feature = "decode")]
    pub refresh: bool,
    #[cfg(feature = "decode")]
    pub parallel: bool,
    pub index: usize,
    pub reset_mask: u8,
}

impl ContextControl {
    // §6.2 saves defaults at the signaled index *before* redirecting an
    // intra frame to context zero. A stateless probe has no prior mask.
    pub(crate) fn read(
        b: &mut impl BitCursor,
        h: &Vp9FrameHeader,
        reset: u8,
        initialized: Option<u8>,
    ) -> Vp9CodecResult<Self> {
        let f = Vp9FrameHeader::F;
        let resilient = h.resilient();
        let independent = h.intra_info().is_some() || resilient;
        let _refresh = !resilient && b.bit(f.refresh_frame_context)?;
        let _parallel = resilient || b.bit(f.frame_parallel_decoding_mode)?;
        let mut control = Self {
            #[cfg(feature = "decode")]
            refresh: _refresh,
            #[cfg(feature = "decode")]
            parallel: _parallel,
            index: 0,
            reset_mask: 0,
        };
        b.try_map_bits(f.frame_context_idx, 2, |v| {
            let signaled = v as u8;
            if independent {
                if h.is_keyframe() || resilient || reset == 3 {
                    control.reset_mask = 0x0f;
                } else if reset == 2 {
                    control.reset_mask = 1 << signaled;
                }
            } else {
                control.index = usize::from(signaled);
            }
            if let Some(ready) = initialized
                && (ready | control.reset_mask) & (1 << control.index) == 0
            {
                return Err(Vp9CodecError::MissingContext(control.index as u8));
            }
            Ok(signaled)
        })?;
        Ok(control)
    }
}

/// One delimited VP9 frame carrying an uncompressed header, coded payload, or show-existing padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "vp9_frame", spec = media_standards::VP9, syntax = "6.1")]
#[wire_scope(
    coded_frame,
    local,
    doc = "Groups the uncompressed header continuation and coded payload after a frame-start probe."
)]
#[wire_scope(
    uncompressed_header,
    syntax = "6.2",
    semantics = "7.2",
    doc = "Uncompressed frame header fields following the initial frame-start prefix."
)]
#[wire_transient(
    frame_data,
    domain = Opaque,
    syntax = "6.1",
    syntax = "6.3",
    syntax = "6.4",
    doc = "Coded bytes after the header prefix. The remaining header and tile syntax require the frame decoding context."
)]
#[wire_transient(
    padding,
    domain = Reserved,
    syntax = "6.1",
    constraint = "6.1",
    doc = "Trailing zero padding bytes allowed after a show_existing_frame header.",
    note = "All trailing padding bytes must be 0."
)]
pub struct Vp9Frame {
    #[wire(skip)]
    pub header: Vp9FrameHeader,
    #[wire(skip)]
    pub restart: Vp9Restart,
}

impl WireInspect for Vp9Frame {
    type Error = Vp9CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Vp9CodecResult<Self> {
        match FrameStart::read_wire(c)? {
            FrameStart::Existing(header) => Ok(Self {
                header,
                restart: Vp9Restart::Dependent,
            }),
            FrameStart::Coded(start) => c.scope(Self::F.coded_frame, |c| {
                let frame = c.msb_prefix::<16, _, _, _, _>(Self::F.uncompressed_header, |b| {
                    let (header, reset) = start.read_summary(b)?;
                    let restart = match header.kind {
                        Vp9FrameHeaderKind::KeyFrame { .. } => Vp9Restart::Independent,
                        Vp9FrameHeaderKind::IntraOnly {
                            refresh_frame_flags,
                            ..
                        } => {
                            let ctx = ContextControl::read(b, &header, reset, None)?;
                            if ctx.reset_mask == 0x0f && refresh_frame_flags == 0xff {
                                Vp9Restart::Independent
                            } else if ctx.reset_mask & (1 << ctx.index) != 0 {
                                Vp9Restart::SequenceStart
                            } else {
                                Vp9Restart::Dependent
                            }
                        }
                        _ => Vp9Restart::Dependent,
                    };
                    b.align_byte(Vp9FrameHeader::F.unparsed_header_bits);
                    Ok::<_, Vp9CodecError>(Self { header, restart })
                })?;
                if c.has_remaining() {
                    c.remaining_bytes(Self::F.frame_data);
                }
                Ok::<_, Vp9CodecError>(frame)
            }),
        }
    }
}

impl WireDecode for Vp9Frame {
    type Error = Vp9CodecError;

    fn decode<B: bytes::Buf + Clone>(c: &mut ByteReader<B>) -> Vp9CodecResult<Self> {
        Self::decode_wire(c)
    }
}

impl WireInspect for Vp9FrameHeader {
    type Error = Vp9CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        if !c.has_remaining() {
            return Err(Vp9CodecError::EmptyFrame);
        }
        c.msb_prefix::<16, _, _, _, _>(Self::F.header_bits, |bits| {
            let header = Self::decode_bits(bits)?;
            // This probe stops inside the uncompressed header. Remaining
            // bits of the last byte are not necessarily zero padding.
            bits.align_byte(Self::F.unparsed_header_bits);
            Ok(header)
        })
    }
}

fn verify_sync_code_cursor<C: BitCursor>(b: &mut C) -> Vp9CodecResult<()> {
    let f = &Vp9FrameHeader::F;
    b.try_map_bits(f.frame_sync_code, 24, |v| {
        let s0 = ((v >> 16) & 0xFF) as u8;
        let s1 = ((v >> 8) & 0xFF) as u8;
        let s2 = (v & 0xFF) as u8;
        if [s0, s1, s2] != VP9_FRAME_SYNC_CODE {
            return Err(Vp9CodecError::InvalidSyncCode(s0, s1, s2));
        }
        Ok(())
    })?;
    Ok(())
}

fn write_sync_code(bw: &mut MsbBitWriter) -> Vp9CodecResult<()> {
    bw.write_bytes(&VP9_FRAME_SYNC_CODE)?;
    Ok(())
}

fn read_color_config_cursor<C: BitCursor>(
    b: &mut C,
    profile: Vp9Profile,
) -> Vp9CodecResult<Vp9ColorConfig> {
    let f = &Vp9FrameHeader::F;
    let bit_depth = if profile.is_high_bit_depth() {
        if b.bit(f.ten_or_twelve_bit)? {
            VpBitDepth::Bit12
        } else {
            VpBitDepth::Bit10
        }
    } else {
        VpBitDepth::Bit8
    };
    let color_space = b.try_map_bits(f.color_space, 3, |v| {
        profile.check_space(Vp9ColorSpace::from_3bits(v as u8))
    })?;
    if color_space != Vp9ColorSpace::Srgb {
        let color_range = Vp9ColorRange::from_bool(b.bit(f.color_range)?);
        let (subsampling_x, subsampling_y) = if profile.allows_non_420() {
            let sx = b.bit(f.subsampling_x)?;
            let sy = b.try_map_bit(f.subsampling_y, |sy| {
                profile.check_sampling(sx, sy)?;
                Ok::<_, Vp9CodecError>(sy)
            })?;
            let _res = b.try_map_bit(f.reserved_zero, |bit| {
                if bit {
                    return Err(Vp9CodecError::NonZeroReservedBit {
                        context: "color_config non-sRGB reserved_zero",
                    });
                }
                Ok(bit)
            })?;
            (sx, sy)
        } else {
            (true, true)
        };
        Ok(Vp9ColorConfig {
            bit_depth,
            color_space,
            color_range,
            subsampling_x,
            subsampling_y,
        })
    } else {
        let _res = b.try_map_bit(f.reserved_zero, |bit| {
            if bit {
                return Err(Vp9CodecError::NonZeroReservedBit {
                    context: "color_config sRGB reserved_zero",
                });
            }
            Ok(bit)
        })?;
        Ok(Vp9ColorConfig {
            bit_depth,
            color_space,
            color_range: Vp9ColorRange::FullSwing,
            subsampling_x: false,
            subsampling_y: false,
        })
    }
}

fn write_color_config(
    bw: &mut MsbBitWriter,
    profile: Vp9Profile,
    cc: &Vp9ColorConfig,
) -> Vp9CodecResult<()> {
    cc.validate_for(profile)?;
    if profile.is_high_bit_depth() {
        bw.write_bit(cc.bit_depth == VpBitDepth::Bit12);
    }
    bw.write_bits(3, u64::from(cc.color_space.as_u8()))?;
    if cc.color_space != Vp9ColorSpace::Srgb {
        bw.write_bit(cc.color_range.is_full_range());
        if profile.allows_non_420() {
            bw.write_bit(cc.subsampling_x);
            bw.write_bit(cc.subsampling_y);
            bw.write_bit(false);
        }
    } else {
        bw.write_bit(false);
    }
    Ok(())
}

pub(crate) fn read_frame_and_render_size_cursor<C: BitCursor>(
    b: &mut C,
) -> Vp9CodecResult<(NonZeroU32, NonZeroU32, NonZeroU32, NonZeroU32)> {
    let f = &Vp9FrameHeader::F;
    let w = NonZeroU32::new(u32::from(b.u16_bits(f.frame_width_minus_1, 16)?) + 1).unwrap();
    let h = NonZeroU32::new(u32::from(b.u16_bits(f.frame_height_minus_1, 16)?) + 1).unwrap();
    let (rw, rh) = read_render_size(b, w, h)?;
    Ok((w, h, rw, rh))
}

pub(crate) fn read_render_size<C: BitCursor>(
    b: &mut C,
    w: NonZeroU32,
    h: NonZeroU32,
) -> Vp9CodecResult<(NonZeroU32, NonZeroU32)> {
    let f = &Vp9FrameHeader::F;
    let (rw, rh) = if b.bit(f.render_and_frame_size_different)? {
        let rw = NonZeroU32::new(u32::from(b.u16_bits(f.render_width_minus_1, 16)?) + 1).unwrap();
        let rh = NonZeroU32::new(u32::from(b.u16_bits(f.render_height_minus_1, 16)?) + 1).unwrap();
        (rw, rh)
    } else {
        (w, h)
    };
    Ok((rw, rh))
}

fn write_frame_and_render_size(
    bw: &mut MsbBitWriter,
    info: &Vp9IntraFrameInfo,
) -> Vp9CodecResult<()> {
    bw.write_bits(16, u64::from((info.width.get() - 1) as u16))?;
    bw.write_bits(16, u64::from((info.height.get() - 1) as u16))?;
    let diff = info.render_width != info.width || info.render_height != info.height;
    bw.write_bit(diff);
    if diff {
        bw.write_bits(16, u64::from((info.render_width.get() - 1) as u16))?;
        bw.write_bits(16, u64::from((info.render_height.get() - 1) as u16))?;
    }
    Ok(())
}
