//! ITU-T H.265 §7.3.3 `profile_tier_level()` and ISO/IEC 14496-15 Annex E.3 RFC 6381 codec suffix
//! formatting & parsing.

use std::{borrow::Cow, fmt, str::FromStr};

use wire_codec::{
    BitCursor, BitWrite, DelimitedFields, InspectLabel, MsbBitReader, MsbBitWriter, StructSchema,
    TextCursor, TextFieldError, TextInspect, WireSchema,
};

use crate::errors::{HevcCodecError, HevcCodecResult};

/// Closed 2-bit ITU-T H.265 `general_profile_space` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum HevcProfileSpace {
    #[default]
    General = 0,
    #[inspect(label = "ProfileSpace A")]
    A = 1,
    #[inspect(label = "ProfileSpace B")]
    B = 2,
    #[inspect(label = "ProfileSpace C")]
    C = 3,
}

impl HevcProfileSpace {
    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        match val & 0x03 {
            0 => Self::General,
            1 => Self::A,
            2 => Self::B,
            _ => Self::C,
        }
    }

    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        if val > 3 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "general_profile_space",
                reason: format!("{val} out of 2-bit range 0..=3"),
            });
        }
        Ok(Self::from_2bits(val))
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn rfc6381_prefix(self) -> &'static str {
        match self {
            Self::General => "",
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
        }
    }
}

impl TryFrom<u8> for HevcProfileSpace {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<HevcProfileSpace> for u8 {
    #[inline]
    fn from(space: HevcProfileSpace) -> Self {
        space.as_u8()
    }
}

/// ITU-T H.265 `general_tier_flag` (`0` = Main tier, `1` = High tier).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum HevcTier {
    #[default]
    #[inspect(label = "Main Tier")]
    Main = 0,
    #[inspect(label = "High Tier")]
    High = 1,
}

impl HevcTier {
    #[inline]
    pub const fn from_bool(high: bool) -> Self {
        if high { Self::High } else { Self::Main }
    }

    #[inline]
    pub const fn is_high(self) -> bool {
        matches!(self, Self::High)
    }
}

/// Validated non-named 5-bit ITU-T H.265 `general_profile_idc` (`0` or `12..=31`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcOtherProfileIdc(u8);

impl HevcOtherProfileIdc {
    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl From<HevcOtherProfileIdc> for u8 {
    #[inline]
    fn from(other: HevcOtherProfileIdc) -> Self {
        other.0
    }
}

/// Closed 5-bit ITU-T H.265 Annex A `general_profile_idc` (`0..=31`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum HevcProfileIdc {
    #[default]
    Main,
    #[inspect(label = "Main 10")]
    Main10,
    #[inspect(label = "Main Still Picture")]
    MainStillPicture,
    #[inspect(label = "Format Range Extensions")]
    FormatRangeExtensions,
    #[inspect(label = "High Throughput")]
    HighThroughput,
    #[inspect(label = "Multiview Main")]
    MultiviewMain,
    #[inspect(label = "Scalable Main")]
    ScalableMain,
    #[inspect(label = "3D Main")]
    Main3d,
    #[inspect(label = "Screen Content Coding")]
    ScreenContentCoding,
    #[inspect(label = "Scalable Format Range Extensions")]
    ScalableFormatRangeExtensions,
    #[inspect(label = "High Throughput Screen Content Coding")]
    HighThroughputScreenContentCoding,
    #[inspect(label = "Other")]
    Other(HevcOtherProfileIdc),
}

impl HevcProfileIdc {
    #[inline]
    pub const fn from_5bits(val: u8) -> Self {
        match val & 0x1F {
            1 => Self::Main,
            2 => Self::Main10,
            3 => Self::MainStillPicture,
            4 => Self::FormatRangeExtensions,
            5 => Self::HighThroughput,
            6 => Self::MultiviewMain,
            7 => Self::ScalableMain,
            8 => Self::Main3d,
            9 => Self::ScreenContentCoding,
            10 => Self::ScalableFormatRangeExtensions,
            11 => Self::HighThroughputScreenContentCoding,
            other => Self::Other(HevcOtherProfileIdc(other)),
        }
    }

    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        if val > 31 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "general_profile_idc",
                reason: format!("{val} out of 5-bit range 0..=31"),
            });
        }
        Ok(Self::from_5bits(val))
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Main => 1,
            Self::Main10 => 2,
            Self::MainStillPicture => 3,
            Self::FormatRangeExtensions => 4,
            Self::HighThroughput => 5,
            Self::MultiviewMain => 6,
            Self::ScalableMain => 7,
            Self::Main3d => 8,
            Self::ScreenContentCoding => 9,
            Self::ScalableFormatRangeExtensions => 10,
            Self::HighThroughputScreenContentCoding => 11,
            Self::Other(o) => o.0,
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Main => "Main",
            Self::Main10 => "Main 10",
            Self::MainStillPicture => "Main Still Picture",
            Self::FormatRangeExtensions => "Format Range Extensions",
            Self::HighThroughput => "High Throughput",
            Self::MultiviewMain => "Multiview Main",
            Self::ScalableMain => "Scalable Main",
            Self::Main3d => "3D Main",
            Self::ScreenContentCoding => "Screen Content Coding",
            Self::ScalableFormatRangeExtensions => "Scalable Format Range Extensions",
            Self::HighThroughputScreenContentCoding => "High Throughput Screen Content Coding",
            Self::Other(_) => "Other",
        }
    }
}

impl TryFrom<u8> for HevcProfileIdc {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<HevcProfileIdc> for u8 {
    #[inline]
    fn from(idc: HevcProfileIdc) -> Self {
        idc.as_u8()
    }
}

/// Exact 48-bit ITU-T H.265 `general_constraint_indicator_flags`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HevcConstraintFlags([u8; 6]);

impl HevcConstraintFlags {
    pub const ZERO: Self = Self([0; 6]);
    pub const MAX_U48: u64 = 0xFFFF_FFFF_FFFF;

    #[inline]
    pub const fn from_bytes(bytes: [u8; 6]) -> Self {
        Self(bytes)
    }

    pub fn try_from_u64(val: u64) -> HevcCodecResult<Self> {
        if val > Self::MAX_U48 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "general_constraint_indicator_flags",
                reason: format!("{val:#x} exceeds 48-bit range"),
            });
        }
        Ok(Self::from_u48(val))
    }

    #[inline]
    pub const fn from_u48(val: u64) -> Self {
        Self([
            ((val >> 40) & 0xFF) as u8,
            ((val >> 32) & 0xFF) as u8,
            ((val >> 24) & 0xFF) as u8,
            ((val >> 16) & 0xFF) as u8,
            ((val >> 8) & 0xFF) as u8,
            (val & 0xFF) as u8,
        ])
    }

    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 6] {
        &self.0
    }

    #[inline]
    pub const fn as_u48(self) -> u64 {
        ((self.0[0] as u64) << 40)
            | ((self.0[1] as u64) << 32)
            | ((self.0[2] as u64) << 24)
            | ((self.0[3] as u64) << 16)
            | ((self.0[4] as u64) << 8)
            | (self.0[5] as u64)
    }
}

impl From<[u8; 6]> for HevcConstraintFlags {
    #[inline]
    fn from(bytes: [u8; 6]) -> Self {
        Self::from_bytes(bytes)
    }
}

impl From<HevcConstraintFlags> for [u8; 6] {
    #[inline]
    fn from(flags: HevcConstraintFlags) -> Self {
        flags.0
    }
}

impl TryFrom<u64> for HevcConstraintFlags {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::try_from_u64(value)
    }
}

impl From<HevcConstraintFlags> for u64 {
    #[inline]
    fn from(flags: HevcConstraintFlags) -> Self {
        flags.as_u48()
    }
}

impl InspectLabel for HevcConstraintFlags {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("{:#014x}", self.as_u48())))
    }
}

/// ITU-T H.265 Annex A `general_level_idc` (`30 * level`, e.g. `93` = Level 3.1, `120` = Level 4.0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcLevel(u8);

impl Default for HevcLevel {
    fn default() -> Self {
        Self::L4_0
    }
}

impl HevcLevel {
    pub const L1_0: Self = Self(30);
    pub const L2_0: Self = Self(60);
    pub const L2_1: Self = Self(63);
    pub const L3_0: Self = Self(90);
    pub const L3_1: Self = Self(93);
    pub const L4_0: Self = Self(120);
    pub const L4_1: Self = Self(123);
    pub const L5_0: Self = Self(150);
    pub const L5_1: Self = Self(153);
    pub const L5_2: Self = Self(156);
    pub const L6_0: Self = Self(180);
    pub const L6_1: Self = Self(183);
    pub const L6_2: Self = Self(186);
    pub const L8_5: Self = Self(255);

    #[inline]
    pub const fn new(idc: u8) -> Self {
        Self(idc)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Human-readable level label (e.g. `"4.0"`, `"3.1"`, `"8.5"`).
    pub fn label(self) -> Option<String> {
        if self.0 == 0 {
            None
        } else if self.0 == 255 {
            Some("8.5".to_owned())
        } else {
            Some(format!("{}.{}", self.0 / 30, (self.0 % 30) / 3))
        }
    }
}

impl From<u8> for HevcLevel {
    #[inline]
    fn from(idc: u8) -> Self {
        Self::new(idc)
    }
}

impl From<HevcLevel> for u8 {
    #[inline]
    fn from(level: HevcLevel) -> Self {
        level.0
    }
}

impl InspectLabel for HevcLevel {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.label().map(|l| Cow::Owned(format!("Level {l}")))
    }
}

/// Validated ITU-T H.265 §7.4.3.1 `max_sub_layers_minus1` (`0..=6`; `7` is reserved and forbidden).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcSubLayerCountMinus1(u8);

impl HevcSubLayerCountMinus1 {
    pub const ZERO: Self = Self(0);
    pub const MAX: u8 = 6;

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val > Self::MAX {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "max_sub_layers_minus1",
                reason: format!("{val} exceeds normative maximum 6"),
            });
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcSubLayerCountMinus1 {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcSubLayerCountMinus1> for u8 {
    #[inline]
    fn from(count: HevcSubLayerCountMinus1) -> Self {
        count.0
    }
}

impl InspectLabel for HevcSubLayerCountMinus1 {}

/// Profile signalled by ITU-T H.265 (07/2024) Table A.2. This describes
/// the declared constraints, independently of an SPS's actual pixel layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum HevcRangeProfile {
    Monochrome,
    #[inspect(label = "Monochrome 10")]
    Monochrome10,
    #[inspect(label = "Monochrome 12")]
    Monochrome12,
    #[inspect(label = "Monochrome 16")]
    Monochrome16,
    #[inspect(label = "Main 12")]
    Main12,
    #[inspect(label = "Main 4:2:2 10")]
    Main422Ten,
    #[inspect(label = "Main 4:2:2 12")]
    Main422Twelve,
    #[inspect(label = "Main 4:4:4")]
    Main444,
    #[inspect(label = "Main 4:4:4 10")]
    Main444Ten,
    #[inspect(label = "Main 4:4:4 12")]
    Main444Twelve,
    #[inspect(label = "Main Intra")]
    MainIntra,
    #[inspect(label = "Main 10 Intra")]
    Main10Intra,
    #[inspect(label = "Main 12 Intra")]
    Main12Intra,
    #[inspect(label = "Main 4:2:2 10 Intra")]
    Main422TenIntra,
    #[inspect(label = "Main 4:2:2 12 Intra")]
    Main422TwelveIntra,
    #[inspect(label = "Main 4:4:4 Intra")]
    Main444Intra,
    #[inspect(label = "Main 4:4:4 10 Intra")]
    Main444TenIntra,
    #[inspect(label = "Main 4:4:4 12 Intra")]
    Main444TwelveIntra,
    #[inspect(label = "Main 4:4:4 16 Intra")]
    Main444SixteenIntra,
    #[inspect(label = "Main 4:4:4 Still Picture")]
    Main444StillPicture,
    #[inspect(label = "Main 4:4:4 16 Still Picture")]
    Main444SixteenStillPicture,
}

/// General HEVC profile, tier and level shared by hvcC, RFC 6381 and the RBSP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.3", reference(spec = media_standards::ISO_14496_15_2022, role = informative, clause = "Annex E.3"))]
#[wire(name = "profile_tier_level")]
#[wire_transient(
    prefix,
    doc = "Optional RFC 6381 codec string prefix token (hvc1 or hev1) before the first dot separator."
)]
#[wire_transient(
    separator,
    doc = "Dot delimiter separating components of an RFC 6381 HEVC codec string."
)]
#[wire_transient(
    extra,
    doc = "Unexpected trailing tokens beyond the six constraint bytes in an RFC 6381 HEVC codec string."
)]
#[wire_transient(
    padding,
    doc = "Leading or trailing whitespace trimmed around an RFC 6381 HEVC codec string."
)]
pub struct HevcProfileTierLevel {
    /// 2-bit profile namespace (0 = general, 1 = A, 2 = B, 3 = C), encoded as an optional A/B/C prefix in RFC 6381 strings.
    pub general_profile_space: HevcProfileSpace,
    /// 1-bit tier indicator (0 = Main tier / L, 1 = High tier / H) selecting the applicable level limits.
    pub general_tier_flag: HevcTier,
    /// 5-bit primary HEVC profile identifier (0..=31, e.g., 1 = Main, 2 = Main 10, 4 = Format Range Extensions).
    pub general_profile_idc: HevcProfileIdc,
    /// Profile compatibility mask with bit 31 minus j set for profile j. The HEVC codec string reverses the bit order before hexadecimal encoding.
    #[wire(hex)]
    pub general_profile_compatibility_flags: u32,
    /// 48-bit (6-byte) constraint indicator bitmask for source scan, frame-only, and sub-profile constraints.
    #[wire(hex)]
    pub general_constraint_indicator_flags: HevcConstraintFlags,
    /// 8-bit general level indicator equal to 30 times the level number (e.g., 93 = 3.1, 120 = 4.0, 255 = 8.5).
    pub general_level_idc: HevcLevel,
}

impl Default for HevcProfileTierLevel {
    fn default() -> Self {
        Self {
            general_profile_space: HevcProfileSpace::General,
            general_tier_flag: HevcTier::Main,
            general_profile_idc: HevcProfileIdc::Main,
            general_profile_compatibility_flags: 0x6000_0000,
            general_constraint_indicator_flags: HevcConstraintFlags::from_u48(0xB000_0000_0000),
            general_level_idc: HevcLevel::L4_0,
        }
    }
}

impl HevcProfileTierLevel {
    /// Test the primary IDC and compatibility indications in the general
    /// namespace. Bit zero of the compatibility array is the MSB on the wire.
    pub fn indicates(&self, profile: HevcProfileIdc) -> bool {
        self.general_profile_space == HevcProfileSpace::General
            && (self.general_profile_idc == profile
                || self.general_profile_compatibility_flags & (1_u32 << (31 - profile.as_u8()))
                    != 0)
    }

    /// Resolve the nine constraint flags of Table A.2 only when the PTL
    /// actually signals format range extensions. Preserve reserved patterns
    /// in the original flags without advertising a known profile for them.
    pub fn range_profile(&self) -> Option<HevcRangeProfile> {
        use HevcRangeProfile::*;
        if !self.indicates(HevcProfileIdc::FormatRangeExtensions) {
            return None;
        }
        // §7.3.3 places the nine flags after the four source/packing flags.
        // The groups below are maximum depths, maximum chroma formats,
        // then intra/one-picture-only/lower-bit-rate. The last flag is
        // unconstrained in the intra and still-picture rows.
        const OFFSET: u32 = 48 - 4 - 9;
        const MASK: u64 = (1 << 9) - 1;
        let row = (self.general_constraint_indicator_flags.as_u48() >> OFFSET) & MASK;
        Some(match row {
            0b111_111_001 => Monochrome,
            0b110_111_001 => Monochrome10,
            0b100_111_001 => Monochrome12,
            0b000_111_001 => Monochrome16,
            0b100_110_001 => Main12,
            0b110_100_001 => Main422Ten,
            0b100_100_001 => Main422Twelve,
            0b111_000_001 => Main444,
            0b110_000_001 => Main444Ten,
            0b100_000_001 => Main444Twelve,
            0b111_110_100 | 0b111_110_101 => MainIntra,
            0b110_110_100 | 0b110_110_101 => Main10Intra,
            0b100_110_100 | 0b100_110_101 => Main12Intra,
            0b110_100_100 | 0b110_100_101 => Main422TenIntra,
            0b100_100_100 | 0b100_100_101 => Main422TwelveIntra,
            0b111_000_100 | 0b111_000_101 => Main444Intra,
            0b110_000_100 | 0b110_000_101 => Main444TenIntra,
            0b100_000_100 | 0b100_000_101 => Main444TwelveIntra,
            0b000_000_100 | 0b000_000_101 => Main444SixteenIntra,
            0b111_000_110 | 0b111_000_111 => Main444StillPicture,
            0b000_000_110 | 0b000_000_111 => Main444SixteenStillPicture,
            _ => return None,
        })
    }

    #[inline]
    pub const fn profile_name(&self) -> &'static str {
        self.general_profile_idc.name()
    }

    /// Format the canonical ISO/IEC 14496-15 Annex E.3 RFC 6381 codec parameter suffix
    /// (after `"hvc1."` or `"hev1."`, e.g. `"1.6.L120.B0"`).
    pub fn rfc6381_suffix(&self) -> String {
        self.to_string()
    }
}

/// Conditional profile in profile_tier_level(). The level is independently optional.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.3")]
pub struct HevcSubLayerProfile {
    /// Two-bit sub-layer profile namespace.
    pub sub_layer_profile_space: HevcProfileSpace,
    /// Sub-layer tier selector.
    pub sub_layer_tier_flag: HevcTier,
    /// Five-bit sub-layer profile identifier.
    pub sub_layer_profile_idc: HevcProfileIdc,
    /// Sub-layer profile compatibility mask.
    #[wire(hex)]
    pub sub_layer_profile_compatibility_flags: u32,
    /// Sub-layer constraint indicator flags, in bitstream order.
    #[wire(hex)]
    pub sub_layer_constraint_flags: HevcConstraintFlags,
}

impl HevcSubLayerProfile {
    // General and temporal profiles share one bit layout, with different field names.
    fn decode(b: &mut impl BitCursor, fields: [wire_codec::FieldSpec; 5]) -> HevcCodecResult<Self> {
        let [space, tier, idc, compatibility, constraints] = fields;
        Ok(Self {
            sub_layer_profile_space: b
                .try_map_bits(space, 2, |v| HevcProfileSpace::try_from_u8(v as u8))?,
            sub_layer_tier_flag: b
                .try_map_bit(tier, |v| Ok::<_, HevcCodecError>(HevcTier::from_bool(v)))?,
            sub_layer_profile_idc: b
                .try_map_bits(idc, 5, |v| HevcProfileIdc::try_from_u8(v as u8))?,
            sub_layer_profile_compatibility_flags: b.u32_bits(compatibility, 32)?,
            sub_layer_constraint_flags: b.try_map_bits(
                constraints,
                48,
                HevcConstraintFlags::try_from_u64,
            )?,
        })
    }

    fn encode(self, b: &mut MsbBitWriter) {
        b.write_bits(2, self.sub_layer_profile_space.as_u8().into())
            .expect("2-bit profile_space");
        b.write_bit(self.sub_layer_tier_flag.is_high());
        b.write_bits(5, self.sub_layer_profile_idc.as_u8().into())
            .expect("5-bit profile_idc");
        b.write_bits(32, self.sub_layer_profile_compatibility_flags.into())
            .expect("32-bit compatibility_flags");
        b.write_bits(48, self.sub_layer_constraint_flags.as_u48())
            .expect("48-bit constraint_flags");
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.3")]
pub struct HevcSubLayer {
    /// Optional 88-bit sub-layer profile and constraint syntax.
    pub profile: Option<HevcSubLayerProfile>,
    /// Eight-bit sub-layer level identifier when individually signaled.
    pub sub_layer_level_idc: Option<HevcLevel>,
}

/// RBSP-only layer syntax. Empty slots count toward max_sub_layers_minus1.
/// A decoder configuration record and a codec string carry just the general PTL.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.3")]
#[wire_scope(
    sub_layer_flags,
    doc = "Per-sub-layer presence flags indexed by sub-layer index (0..max_num_sub_layers_minus1), holding profile and level presence bits."
)]
#[wire_scope(
    sub_layer_ptl,
    doc = "Conditional per-sub-layer profile, constraint, and level data indexed by sub-layer index when either presence flag is 1."
)]
#[wire_transient(
    sub_layer_profile_present_flag,
    doc = "1-bit flag indicating whether profile and constraint fields are present for this sub-layer in sub_layer_ptl."
)]
#[wire_transient(
    sub_layer_level_present_flag,
    doc = "1-bit flag indicating whether an 8-bit sub_layer_level_idc is present for this sub-layer in sub_layer_ptl."
)]
#[wire_transient(
    reserved_zero_2bits,
    doc = "Two zero bits per unused sub-layer slot, present only when the stream has more than one temporal sub-layer."
)]
pub struct HevcRbspProfileTierLevel {
    /// General profile, tier, constraint indicators and level.
    pub general: HevcProfileTierLevel,
    /// Temporal layer slots in bitstream order, including omitted profiles.
    sub_layers: Box<[HevcSubLayer]>,
}

impl From<HevcProfileTierLevel> for HevcRbspProfileTierLevel {
    fn from(general: HevcProfileTierLevel) -> Self {
        Self {
            general,
            sub_layers: Box::default(),
        }
    }
}

impl HevcRbspProfileTierLevel {
    pub fn try_new(
        general: HevcProfileTierLevel,
        sub_layers: Vec<HevcSubLayer>,
    ) -> HevcCodecResult<Self> {
        if sub_layers.len() > usize::from(HevcSubLayerCountMinus1::MAX) {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "max_sub_layers_minus1",
                reason: format!(
                    "{} exceeds normative maximum {}",
                    sub_layers.len(),
                    HevcSubLayerCountMinus1::MAX
                ),
            });
        }
        Ok(Self {
            general,
            sub_layers: sub_layers.into_boxed_slice(),
        })
    }

    pub fn sub_layers(&self) -> &[HevcSubLayer] {
        &self.sub_layers
    }

    pub fn max_sub_layers_minus1(&self) -> HevcSubLayerCountMinus1 {
        // Private immutable slot count, bounded by construction.
        HevcSubLayerCountMinus1(self.sub_layers.len() as u8)
    }

    pub fn decode_rbsp(
        b: &mut impl BitCursor,
        count: HevcSubLayerCountMinus1,
    ) -> HevcCodecResult<Self> {
        let g = HevcProfileTierLevel::F;
        let profile = HevcSubLayerProfile::decode(
            b,
            [
                g.general_profile_space,
                g.general_tier_flag,
                g.general_profile_idc,
                g.general_profile_compatibility_flags,
                g.general_constraint_indicator_flags,
            ],
        )?;
        let general = HevcProfileTierLevel {
            general_profile_space: profile.sub_layer_profile_space,
            general_tier_flag: profile.sub_layer_tier_flag,
            general_profile_idc: profile.sub_layer_profile_idc,
            general_profile_compatibility_flags: profile.sub_layer_profile_compatibility_flags,
            general_constraint_indicator_flags: profile.sub_layer_constraint_flags,
            general_level_idc: b.try_map_bits(g.general_level_idc, 8, |v| {
                Ok::<_, HevcCodecError>(HevcLevel::new(v as u8))
            })?,
        };
        let f = Self::F;
        let mut presence = [(false, false); HevcSubLayerCountMinus1::MAX as usize];
        let flags = &mut presence[..usize::from(count.get())];
        for (i, pair) in flags.iter_mut().enumerate() {
            *pair = b.scope_indexed(f.sub_layer_flags, i as u32, |r| {
                Ok::<_, HevcCodecError>((
                    r.bit(f.sub_layer_profile_present_flag)?,
                    r.bit(f.sub_layer_level_present_flag)?,
                ))
            })?;
        }
        if !flags.is_empty() {
            for _ in flags.len()..8 {
                b.try_map_bits(f.reserved_zero_2bits, 2, |v| {
                    if v == 0 {
                        Ok(())
                    } else {
                        Err(HevcCodecError::InvalidParameterSet {
                            context: "reserved_zero_2bits",
                            reason: "expected two zero bits".into(),
                        })
                    }
                })?;
            }
        }
        let mut layers = Vec::with_capacity(flags.len());
        let p = HevcSubLayerProfile::F;
        for (i, &(has_profile, has_level)) in flags.iter().enumerate() {
            if !has_profile && !has_level {
                layers.push(HevcSubLayer::default());
                continue;
            }
            layers.push(b.scope_indexed(f.sub_layer_ptl, i as u32, |r| {
                let profile = has_profile
                    .then(|| {
                        HevcSubLayerProfile::decode(
                            r,
                            [
                                p.sub_layer_profile_space,
                                p.sub_layer_tier_flag,
                                p.sub_layer_profile_idc,
                                p.sub_layer_profile_compatibility_flags,
                                p.sub_layer_constraint_flags,
                            ],
                        )
                    })
                    .transpose()?;
                let sub_layer_level_idc = has_level
                    .then(|| {
                        r.try_map_bits(HevcSubLayer::F.sub_layer_level_idc, 8, |v| {
                            Ok::<_, HevcCodecError>(HevcLevel::new(v as u8))
                        })
                    })
                    .transpose()?;
                Ok::<_, HevcCodecError>(HevcSubLayer {
                    profile,
                    sub_layer_level_idc,
                })
            })?);
        }
        Self::try_new(general, layers)
    }

    pub fn parse_rbsp(
        b: &mut MsbBitReader<'_>,
        count: HevcSubLayerCountMinus1,
    ) -> HevcCodecResult<Self> {
        Self::decode_rbsp(b, count)
    }

    pub fn write_rbsp(&self, b: &mut MsbBitWriter) {
        let g = self.general;
        HevcSubLayerProfile {
            sub_layer_profile_space: g.general_profile_space,
            sub_layer_tier_flag: g.general_tier_flag,
            sub_layer_profile_idc: g.general_profile_idc,
            sub_layer_profile_compatibility_flags: g.general_profile_compatibility_flags,
            sub_layer_constraint_flags: g.general_constraint_indicator_flags,
        }
        .encode(b);
        b.write_bits(8, g.general_level_idc.get().into())
            .expect("8-bit level_idc");
        for layer in &self.sub_layers {
            b.write_bit(layer.profile.is_some());
            b.write_bit(layer.sub_layer_level_idc.is_some());
        }
        if !self.sub_layers.is_empty() {
            for _ in self.sub_layers.len()..8 {
                b.write_bits(2, 0).expect("2-bit reserved_zero");
            }
        }
        for layer in &self.sub_layers {
            if let Some(profile) = layer.profile {
                profile.encode(b)
            }
            if let Some(level) = layer.sub_layer_level_idc {
                b.write_bits(8, level.get().into())
                    .expect("8-bit sub_layer_level_idc");
            }
        }
    }
}

impl fmt::Display for HevcProfileTierLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let space_prefix = self.general_profile_space.rfc6381_prefix();
        let reversed_compat = self.general_profile_compatibility_flags.reverse_bits();
        let tier_char = if self.general_tier_flag.is_high() {
            'H'
        } else {
            'L'
        };
        write!(
            f,
            "{space_prefix}{}.{reversed_compat:X}.{tier_char}{}",
            self.general_profile_idc.as_u8(),
            self.general_level_idc.get()
        )?;
        let bytes = self.general_constraint_indicator_flags.as_bytes();
        if let Some(last_nz) = bytes.iter().rposition(|&b| b != 0) {
            for &b in &bytes[..=last_nz] {
                write!(f, ".{b:X}")?;
            }
        }
        Ok(())
    }
}

impl FromStr for HevcProfileTierLevel {
    type Err = HevcCodecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl TextInspect for HevcProfileTierLevel {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let root = c.root_str();
        c.with_trimmed_str(f.padding, |c, input| {
            let mut parts = DelimitedFields::new(input, '.', f.separator);
            if input.starts_with("hvc1.") || input.starts_with("hev1.") {
                let prefix = parts.required(c);
                c.record_str(f.prefix, prefix);
            }
            let profile = parts.required(c);
            let (space, idc) = match profile.as_bytes().first() {
                Some(b'A') => (HevcProfileSpace::A, &profile[1..]),
                Some(b'B') => (HevcProfileSpace::B, &profile[1..]),
                Some(b'C') => (HevcProfileSpace::C, &profile[1..]),
                _ => (HevcProfileSpace::General, profile),
            };
            if space != HevcProfileSpace::General {
                c.record_str(f.general_profile_space, &profile[..1]);
            }
            let general_profile_idc =
                c.map_decimal_byte(f.general_profile_idc, idc, HevcProfileIdc::try_from_u8)?;
            let compat = parts.required(c);
            let field = f.general_profile_compatibility_flags;
            let general_profile_compatibility_flags = c.try_map_uint_str(field, compat, |s| {
                let invalid = || TextFieldError::invalid(field, root, s);
                let value = u32::from_str_radix(s, 16).map_err(|e| invalid().with_integer(e))?;
                if s.starts_with('+') || s.len() > 8 {
                    return Err(invalid());
                }
                Ok((u64::from(value), value.reverse_bits()))
            })?;
            let tl = parts.required(c);
            let end = tl.chars().next().map_or(0, char::len_utf8);
            let (tier, level) = tl.split_at(end);
            let general_tier_flag = c.try_map_str(f.general_tier_flag, tier, |s| match s {
                "L" => Ok(HevcTier::Main),
                "H" => Ok(HevcTier::High),
                _ => Err(TextFieldError::invalid(f.general_tier_flag, root, s)),
            })?;
            let general_level_idc = c.map_decimal_byte(f.general_level_idc, level, |v| {
                Ok::<_, TextFieldError>(HevcLevel::new(v))
            })?;
            let mut constraints = [0u8; 6];
            let field = f.general_constraint_indicator_flags;
            for (i, byte) in constraints.iter_mut().enumerate() {
                let Some(token) = parts.next(c) else { break };
                *byte = c.try_map_uint_str_indexed(field, i as u32, token, |s| {
                    let invalid = || TextFieldError::invalid(field, root, s);
                    let value = u8::from_str_radix(s, 16).map_err(|e| invalid().with_integer(e))?;
                    if s.starts_with('+') || s.len() > 2 {
                        return Err(invalid());
                    }
                    Ok((u64::from(value), value))
                })?;
            }
            parts.finish(c, f.extra)?;
            Ok(Self {
                general_profile_space: space,
                general_tier_flag,
                general_profile_idc,
                general_profile_compatibility_flags,
                general_constraint_indicator_flags: HevcConstraintFlags::from_bytes(constraints),
                general_level_idc,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::{HevcSps, HevcVps};
    use wire_codec::{BitHit, BitPos, NodeStatus, WireEncode, WireInspect, inspect_rbsp};

    #[test]
    fn range_profiles_use_the_indicated_namespace_and_full_table_row() {
        use HevcRangeProfile::*;
        // Independently specified first constraint bytes, including the
        // source and packing bits emitted by x265 for a progressive sequence.
        let mut ptl = HevcProfileTierLevel {
            general_profile_idc: HevcProfileIdc::FormatRangeExtensions,
            general_profile_compatibility_flags: 0,
            ..Default::default()
        };
        for (word, profile) in [
            (0x9fc8, Monochrome),
            (0x9dc8, Monochrome10),
            (0x99c8, Monochrome12),
            (0x91c8, Monochrome16),
            (0x9988, Main12),
            (0x9d08, Main422Ten),
            (0x9908, Main422Twelve),
            (0x9e08, Main444),
            (0x9c08, Main444Ten),
            (0x9808, Main444Twelve),
            (0x9fa0, MainIntra),
            (0x9da8, Main10Intra),
            (0x99a0, Main12Intra),
            (0x9d28, Main422TenIntra),
            (0x9920, Main422TwelveIntra),
            (0x9e28, Main444Intra),
            (0x9c20, Main444TenIntra),
            (0x9828, Main444TwelveIntra),
            (0x9020, Main444SixteenIntra),
            (0x9e30, Main444StillPicture),
            (0x9038, Main444SixteenStillPicture),
        ] {
            ptl.general_constraint_indicator_flags =
                HevcConstraintFlags::from_u48((word as u64) << 32);
            assert_eq!(ptl.range_profile(), Some(profile));
        }
        let mut recognized = 0;
        for row in 0..512 {
            ptl.general_constraint_indicator_flags = HevcConstraintFlags::from_u48(row << 35);
            recognized += usize::from(ptl.range_profile().is_some());
        }
        assert_eq!(recognized, 10 + 11 * 2);
        ptl.general_constraint_indicator_flags = HevcConstraintFlags::from_u48(0x9980_0000_0000);
        assert_eq!(ptl.range_profile(), None);
        ptl.general_constraint_indicator_flags = HevcConstraintFlags::from_u48(0x9988_0000_0000);
        ptl.general_profile_idc = HevcProfileIdc::Main;
        assert_eq!(ptl.range_profile(), None);
        ptl.general_profile_compatibility_flags = 0x0800_0000;
        assert_eq!(ptl.range_profile(), Some(Main12));
        ptl.general_profile_space = HevcProfileSpace::A;
        assert_eq!(ptl.range_profile(), None);
    }

    // Hand-written RBSP, no emulation-prevention bytes. Slots 0..3 signal
    // profile only, level only, both and neither, in that order.
    const PTL: &[u8] = &[
        0x01, 0x60, 0x11, 0x22, 0x33, 0xb0, 0x44, 0x55, 0x66, 0x77, 0x88, 120, 0x9c, 0x00, 0xa2,
        0x40, 0x41, 0x42, 0x43, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 93, 0x41, 0x81, 0x82, 0x83,
        0x84, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 90,
    ];

    fn inspect(
        bytes: &[u8],
    ) -> wire_codec::InspectReport<HevcRbspProfileTierLevel, HevcCodecError> {
        inspect_rbsp(HevcVps::F.vps_rbsp, bytes, |b| {
            HevcRbspProfileTierLevel::decode_rbsp(b, HevcSubLayerCountMinus1::try_new(4)?)
        })
    }

    #[test]
    fn independent_profile_and_level_slots_round_trip() {
        let report = inspect(PTL);
        let ptl = report.parsed.unwrap();
        let slots = ptl.sub_layers();
        assert_eq!(ptl.max_sub_layers_minus1().get(), 4);
        let profile = slots[0].profile.unwrap();
        assert_eq!(profile.sub_layer_profile_space, HevcProfileSpace::B);
        assert!(profile.sub_layer_tier_flag.is_high());
        assert_eq!(profile.sub_layer_profile_idc.as_u8(), 2);
        assert_eq!(profile.sub_layer_profile_compatibility_flags, 0x40414243);
        assert_eq!(profile.sub_layer_constraint_flags.as_u48(), 0x102030405060);
        assert_eq!(slots[0].sub_layer_level_idc, None);
        assert_eq!(slots[1].profile, None);
        assert_eq!(slots[1].sub_layer_level_idc.unwrap().get(), 93);
        assert_eq!(
            slots[2]
                .profile
                .unwrap()
                .sub_layer_constraint_flags
                .as_u48(),
            0x123456789abc
        );
        assert_eq!(slots[2].sub_layer_level_idc.unwrap().get(), 90);
        assert_eq!(slots[3], HevcSubLayer::default());
        assert!(report.tree.diagnostics.is_empty());
        assert_eq!(
            report.tree.root().unwrap().span.effective_bits as usize,
            PTL.len() * 8
        );
        for (path, start, bits) in [
            (
                "sub_layer_flags[2].sub_layer_profile_present_flag",
                BitPos::new(12, 4),
                1,
            ),
            (
                "sub_layer_ptl[0].sub_layer_profile_idc",
                BitPos::new(14, 3),
                5,
            ),
            (
                "sub_layer_ptl[1].sub_layer_level_idc",
                BitPos::new(25, 0),
                8,
            ),
            (
                "sub_layer_ptl[2].sub_layer_constraint_flags",
                BitPos::new(31, 0),
                48,
            ),
            (
                "sub_layer_ptl[2].sub_layer_level_idc",
                BitPos::new(37, 0),
                8,
            ),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.start, start);
            assert_eq!(node.span.effective_bits, bits);
            assert_eq!(report.tree.node_at_bit(start), BitHit::Node(node.id));
        }
        assert!(report.tree.find_by_path("sub_layer_ptl[3]").is_none());
        let mut b = MsbBitWriter::new();
        ptl.write_rbsp(&mut b);
        assert_eq!(b.into_vec(), PTL);
        let vps = HevcVps {
            profile_tier_level: ptl.clone(),
            ..Default::default()
        };
        let wire = vps.to_nalu().encode_to_bytes().unwrap();
        assert_eq!(HevcVps::inspect_bytes(wire).parsed.unwrap(), vps);
        let dimension = std::num::NonZeroU32::new(64).unwrap();
        let mut sps = HevcSps::minimal_main(dimension, dimension, ptl.general);
        sps.profile_tier_level = ptl;
        let nalu = sps.to_nalu();
        assert_eq!(HevcSps::from_nalu(&nalu).unwrap(), sps);
        assert_eq!(
            HevcSps::inspect_bytes(nalu.encode_to_bytes().unwrap())
                .parsed
                .unwrap(),
            sps
        );
    }

    #[test]
    fn profile_slots_reject_truncation_reserved_bits_and_excess_count() {
        let count = HevcSubLayerCountMinus1::try_new(4).unwrap();
        for end in 0..=PTL.len() {
            let mut reader = MsbBitReader::new(&PTL[..end]);
            let plain = HevcRbspProfileTierLevel::parse_rbsp(&mut reader, count);
            let traced = inspect(&PTL[..end]);
            assert_eq!(plain.is_ok(), end == PTL.len());
            assert_eq!(traced.parsed.is_ok(), plain.is_ok());
            if end == PTL.len() - 1 {
                assert_eq!(
                    traced
                        .tree
                        .find_by_path("sub_layer_ptl[2].sub_layer_level_idc")
                        .unwrap()
                        .status,
                    NodeStatus::Truncated
                );
            }
        }
        let mut bytes = PTL.to_vec();
        bytes[13] = 0x40;
        let bad = inspect(&bytes);
        assert!(bad.parsed.is_err());
        assert!(
            HevcRbspProfileTierLevel::parse_rbsp(&mut MsbBitReader::new(&bytes), count).is_err()
        );
        assert_eq!(
            bad.tree.find_by_path("reserved_zero_2bits").unwrap().status,
            NodeStatus::Invalid
        );
        assert!(
            HevcRbspProfileTierLevel::try_new(Default::default(), vec![HevcSubLayer::default(); 7])
                .is_err()
        );
    }
}
