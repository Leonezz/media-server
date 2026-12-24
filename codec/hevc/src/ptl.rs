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

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val > 6 {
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

/// HEVC profile, tier and level for the bitstream and sub-layers.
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
#[wire_transient(
    sub_layer_profile_info,
    hex,
    doc = "40-bit sub-layer profile block combining 2-bit profile space, 1-bit tier flag, 5-bit profile IDC, and 32-bit compatibility flags."
)]
#[wire_transient(
    sub_layer_constraint_flags,
    hex,
    doc = "48-bit sub-layer constraint indicator flags bitmask present when sub_layer_profile_present_flag is 1."
)]
#[wire_transient(
    sub_layer_level_idc,
    doc = "8-bit sub-layer level indicator (30 times the level number) present when sub_layer_level_present_flag is 1."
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
    #[inline]
    pub const fn profile_name(&self) -> &'static str {
        self.general_profile_idc.name()
    }

    /// Format the canonical ISO/IEC 14496-15 Annex E.3 RFC 6381 codec parameter suffix
    /// (after `"hvc1."` or `"hev1."`, e.g. `"1.6.L120.B0"`).
    pub fn rfc6381_suffix(&self) -> String {
        self.to_string()
    }

    pub fn decode_rbsp<C: BitCursor>(
        br: &mut C,
        max_num_sub_layers_minus1: HevcSubLayerCountMinus1,
    ) -> HevcCodecResult<Self> {
        let f = &Self::F;
        let general_profile_space = br.try_map_bits(f.general_profile_space, 2, |v| {
            HevcProfileSpace::try_from_u8(v as u8)
        })?;
        let general_tier_flag = br.try_map_bit(f.general_tier_flag, |b| {
            Ok::<_, HevcCodecError>(HevcTier::from_bool(b))
        })?;
        let general_profile_idc = br.try_map_bits(f.general_profile_idc, 5, |v| {
            HevcProfileIdc::try_from_u8(v as u8)
        })?;
        let general_profile_compatibility_flags =
            br.u32_bits(f.general_profile_compatibility_flags, 32)?;
        let general_constraint_indicator_flags =
            br.try_map_bits(f.general_constraint_indicator_flags, 48, |v| {
                HevcConstraintFlags::try_from_u64(v)
            })?;
        let general_level_idc = br.try_map_bits(f.general_level_idc, 8, |v| {
            Ok::<_, HevcCodecError>(HevcLevel::new(v as u8))
        })?;

        let mut sub_profile_present = [false; 7];
        let mut sub_level_present = [false; 7];
        let sub_cnt = max_num_sub_layers_minus1.get() as usize;
        for i in 0..sub_cnt {
            br.scope_indexed(f.sub_layer_flags, i as u32, |r| {
                sub_profile_present[i] = r.bit(f.sub_layer_profile_present_flag)?;
                sub_level_present[i] = r.bit(f.sub_layer_level_present_flag)?;
                Ok::<_, HevcCodecError>(())
            })?;
        }
        if sub_cnt > 0 {
            for _ in sub_cnt..8 {
                let _reserved_zero_2bits = br.u8_bits(f.reserved_zero_2bits, 2)?;
            }
        }
        for i in 0..sub_cnt {
            if sub_profile_present[i] || sub_level_present[i] {
                br.scope_indexed(f.sub_layer_ptl, i as u32, |r| {
                    if sub_profile_present[i] {
                        let _ = r.bits(f.sub_layer_profile_info, 40)?;
                        let _ = r.bits(f.sub_layer_constraint_flags, 48)?;
                    }
                    if sub_level_present[i] {
                        let _ = r.u8_bits(f.sub_layer_level_idc, 8)?;
                    }
                    Ok::<_, HevcCodecError>(())
                })?;
            }
        }

        Ok(Self {
            general_profile_space,
            general_tier_flag,
            general_profile_idc,
            general_profile_compatibility_flags,
            general_constraint_indicator_flags,
            general_level_idc,
        })
    }

    #[inline]
    pub fn parse_rbsp(
        br: &mut MsbBitReader<'_>,
        max_num_sub_layers_minus1: HevcSubLayerCountMinus1,
    ) -> HevcCodecResult<Self> {
        Self::decode_rbsp(br, max_num_sub_layers_minus1)
    }

    pub(crate) fn encode_rbsp(
        &self,
        bw: &mut MsbBitWriter,
        max_num_sub_layers_minus1: HevcSubLayerCountMinus1,
    ) {
        bw.write_bits(2, u64::from(self.general_profile_space.as_u8()))
            .expect("2-bit profile_space");
        bw.write_bit(self.general_tier_flag.is_high());
        bw.write_bits(5, u64::from(self.general_profile_idc.as_u8()))
            .expect("5-bit profile_idc");
        bw.write_bits(32, u64::from(self.general_profile_compatibility_flags))
            .expect("32-bit compatibility_flags");
        bw.write_bits(48, self.general_constraint_indicator_flags.as_u48())
            .expect("48-bit constraint_flags");
        bw.write_bits(8, u64::from(self.general_level_idc.get()))
            .expect("8-bit level_idc");

        let sub_cnt = max_num_sub_layers_minus1.get() as usize;
        for _ in 0..sub_cnt {
            bw.write_bit(false);
            bw.write_bit(false);
        }
        if sub_cnt > 0 {
            for _ in sub_cnt..8 {
                bw.write_bits(2, 0).expect("2-bit reserved_zero");
            }
        }
    }

    pub fn write_rbsp(
        &self,
        bw: &mut MsbBitWriter,
        max_num_sub_layers_minus1: HevcSubLayerCountMinus1,
    ) -> HevcCodecResult<()> {
        self.encode_rbsp(bw, max_num_sub_layers_minus1);
        Ok(())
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
