//! ITU-T H.265 §7.3.3 `profile_tier_level()` and ISO/IEC 14496-15 Annex E.3 RFC 6381 codec suffix
//! formatting & parsing.

use std::{borrow::Cow, fmt, str::FromStr};

use wire_codec::{
    BitCursor, BitWrite, ContextualField, DelimitedFields, FieldSpec, InspectLabel, InspectValues,
    MsbBitReader, MsbBitWriter, RefRole, StructSchema, TextCursor, TextFieldError, TextInspect,
    ValueInfo, ValueKey, ValueStatus, ValueTable, WireSchema,
};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    params::HevcBitDepth,
};

/// Closed 2-bit ITU-T H.265 `general_profile_space` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "hevc.profile_space", spec = media_standards::H265_V11, clause = "7.4.4")]
pub enum HevcProfileSpace {
    /// The profile space defined by this edition. The codec string omits its prefix.
    #[default]
    General = 0,
    /// Reserved profile space, written as A in the codec string.
    #[inspect(label = "ProfileSpace A", status = reserved)]
    A = 1,
    /// Reserved profile space, written as B in the codec string.
    #[inspect(label = "ProfileSpace B", status = reserved)]
    B = 2,
    /// Reserved profile space, written as C in the codec string.
    #[inspect(label = "ProfileSpace C", status = reserved)]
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

    /// Only profile space zero uses the profile assignments in H.265 V11.
    #[inline]
    pub const fn defines_profile_idc(self) -> bool {
        matches!(self, Self::General)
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
#[inspect(table = "hevc.tier", spec = media_standards::H265_V11, clause = "Annex A.4.1")]
pub enum HevcTier {
    /// Main tier (L) is required below level 4. The zero flag is reserved at level 8.5.
    #[default]
    #[inspect(label = "Main Tier")]
    Main = 0,
    /// High tier (H) is available from level 4. Level 8.5 requires this flag to be one.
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

/// Five-bit ITU-T H.265 `general_profile_idc` not assigned in V11 (`0` or `15..=31`).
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

/// Five-bit ITU-T H.265 V11 `general_profile_idc` in profile space zero. A code alone does not establish
/// profile conformance, which may also depend on the layer and constraint flags.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HevcProfileIdc {
    #[default]
    Main,
    Main10,
    MainStillPicture,
    FormatRangeExtensions,
    HighThroughput,
    /// Multiview Main or, from V11, Multiview Main 10.
    MultiviewMain,
    /// Scalable Main or Scalable Main 10.
    ScalableMain,
    Main3d,
    ScreenContentCoding,
    /// V10 also used code 10 for multiview format range extensions.
    ScalableFormatRangeExtensions,
    HighThroughputScreenContentCoding,
    MultiviewExtended,
    MultiviewExtended10,
    MultiviewFormatRangeExtensions,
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
            12 => Self::MultiviewExtended,
            13 => Self::MultiviewExtended10,
            14 => Self::MultiviewFormatRangeExtensions,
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
            Self::MultiviewExtended => 12,
            Self::MultiviewExtended10 => 13,
            Self::MultiviewFormatRangeExtensions => 14,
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
            Self::MultiviewMain => "Multiview Main / Multiview Main 10",
            Self::ScalableMain => "Scalable Main / Scalable Main 10",
            Self::Main3d => "3D Main",
            Self::ScreenContentCoding => "Screen Content Coding",
            Self::ScalableFormatRangeExtensions => {
                "Scalable Format Range Extensions (also Multiview in V10)"
            }
            Self::HighThroughputScreenContentCoding => "High Throughput Screen Content Coding",
            Self::MultiviewExtended => "Multiview Extended",
            Self::MultiviewExtended10 => "Multiview Extended 10",
            Self::MultiviewFormatRangeExtensions => "Multiview Format Range Extensions",
            Self::Other(_) => "Other",
        }
    }

    // H.265 V11 §7.4.4 requires the selected idc's own compatibility bit.
    // Other bits can signal *additional* profiles and do not select this label.
    const fn name_in(
        self,
        space: HevcProfileSpace,
        compatibility: u32,
        constraints: HevcConstraintFlags,
    ) -> &'static str {
        if !space.defines_profile_idc() {
            return "Reserved profile space";
        }
        if !matches!(self, Self::MultiviewMain | Self::ScalableMain)
            || compatibility & (1 << (31 - self.as_u8())) == 0
        {
            return self.name();
        }
        match (self, constraints.multilayer_main_limit()) {
            (Self::MultiviewMain, Some(HevcBitDepth::BIT8)) => "Multiview Main",
            (Self::MultiviewMain, Some(HevcBitDepth::BIT10)) => "Multiview Main 10",
            (Self::ScalableMain, Some(HevcBitDepth::BIT8)) => "Scalable Main",
            (Self::ScalableMain, Some(HevcBitDepth::BIT10)) => "Scalable Main 10",
            _ => self.name(),
        }
    }
}

// Annex A.2 reserves every profile and level code not assigned by this
// edition, including the gaps between individually assigned levels.
const fn reserved_ptl(key: ValueKey) -> ValueInfo {
    ValueInfo {
        key,
        label: "Reserved",
        summary: Some("Reserved for future use by ITU-T and ISO/IEC."),
        status: ValueStatus::Reserved,
        refs: &[],
    }
}

impl InspectValues for HevcProfileIdc {
    const TABLE: &'static ValueTable = {
        use HevcProfileIdc as P;
        macro_rules! profile {
            ($variant:ident, $summary:literal, $clause:literal $(, v10 = $historical:literal)?) => {
                ValueInfo {
                    key: ValueKey::Exact(P::$variant.as_u8() as u64),
                    label: P::$variant.name(),
                    summary: Some($summary),
                    status: ValueStatus::Assigned,
                    refs: &[
                        media_standards::H265_V11.reference(RefRole::ValueTable, Some($clause)),
                        $(media_standards::H265_V10.reference(RefRole::Informative, Some($historical)),)?
                    ],
                }
            };
        }
        static TABLE: ValueTable = ValueTable::new(
            "hevc.profile_idc",
            &[
                media_standards::H265_V11.reference(RefRole::ValueTable, Some("7.4.4")),
                media_standards::H265_V11.reference(RefRole::ValueTable, Some("Annex A.2")),
            ],
            &[
                reserved_ptl(ValueKey::Exact(0)),
                profile!(
                    Main,
                    "The Main profile for 8-bit 4:2:0 video.",
                    "Annex A.3.2"
                ),
                profile!(
                    Main10,
                    "Main 10 or Main 10 Still Picture, distinguished by the one-picture-only constraint.",
                    "Annex A.3.3"
                ),
                profile!(
                    MainStillPicture,
                    "A single picture conforming to the Main Still Picture profile.",
                    "Annex A.3.4"
                ),
                profile!(
                    FormatRangeExtensions,
                    "Constraint flags select the format range extensions profile.",
                    "Table A.2"
                ),
                profile!(
                    HighThroughput,
                    "Constraint flags select the high throughput profile.",
                    "Table A.3"
                ),
                profile!(
                    MultiviewMain,
                    "In V11 the constraint flags distinguish Multiview Main and Multiview Main 10. V10 assigned this code only to Multiview Main.",
                    "Annex G.11.1.1",
                    v10 = "Annex G.11.1.1"
                ),
                profile!(
                    ScalableMain,
                    "The bit-depth constraints distinguish the two scalable profiles.",
                    "Annex H.11.1.1"
                ),
                profile!(
                    Main3d,
                    "3D Main layer in an output operation point.",
                    "Annex I.11.1.1"
                ),
                profile!(
                    ScreenContentCoding,
                    "Constraint flags select the screen content coding extensions profile.",
                    "Table A.5"
                ),
                profile!(
                    ScalableFormatRangeExtensions,
                    "V11 assigns this code to scalable format range extensions. V10 shared it with multiview format range extensions.",
                    "Annex H.11.1.2",
                    v10 = "Annex G.11.1.2"
                ),
                profile!(
                    HighThroughputScreenContentCoding,
                    "Constraint flags select the high throughput screen content coding profile.",
                    "Table A.7"
                ),
                profile!(
                    MultiviewExtended,
                    "Multiview Extended layer in an output operation point.",
                    "Annex G.11.1.2"
                ),
                profile!(
                    MultiviewExtended10,
                    "Multiview Extended 10 layer in an output operation point.",
                    "Annex G.11.1.2"
                ),
                profile!(
                    MultiviewFormatRangeExtensions,
                    "V11 assigns this code to multiview format range extensions. The applicable constraint flags further qualify the profile.",
                    "Annex G.11.1.3"
                ),
                reserved_ptl(ValueKey::Range(15, 31)),
            ],
        );
        &TABLE
    };
}

impl InspectLabel for HevcProfileIdc {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.as_u8()))
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|entry| Cow::Borrowed(entry.label))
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

    // H.265 V11 §7.3.3, G.11.1.1 and H.11.1.1. For profile codes 6 and 7
    // the four source flags precede nine constraints in this order:
    // max 12/10/8 bits, max 4:2:2/4:2:0/monochrome, intra, one picture, lower rate.
    // Match the complete indication. The limit need not equal the sample depth.
    const fn multilayer_main_limit(self) -> Option<HevcBitDepth> {
        const SHIFT: u32 = 48 - 4 - 9;
        const MASK: u64 = (1 << 9) - 1;
        const MAIN: u64 = 0b111_110_001;
        const MAIN_10: u64 = 0b110_110_001;
        match (self.as_u48() >> SHIFT) & MASK {
            MAIN => Some(HevcBitDepth::BIT8),
            MAIN_10 => Some(HevcBitDepth::BIT10),
            _ => None,
        }
    }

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
    pub const L6_3: Self = Self(189);
    pub const L7_0: Self = Self(210);
    pub const L7_1: Self = Self(213);
    pub const L7_2: Self = Self(216);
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

impl InspectValues for HevcLevel {
    const TABLE: &'static ValueTable = {
        const LEVELS: &[(HevcLevel, &str)] = &[
            (HevcLevel::L1_0, "Level 1.0"),
            (HevcLevel::L2_0, "Level 2.0"),
            (HevcLevel::L2_1, "Level 2.1"),
            (HevcLevel::L3_0, "Level 3.0"),
            (HevcLevel::L3_1, "Level 3.1"),
            (HevcLevel::L4_0, "Level 4.0"),
            (HevcLevel::L4_1, "Level 4.1"),
            (HevcLevel::L5_0, "Level 5.0"),
            (HevcLevel::L5_1, "Level 5.1"),
            (HevcLevel::L5_2, "Level 5.2"),
            (HevcLevel::L6_0, "Level 6.0"),
            (HevcLevel::L6_1, "Level 6.1"),
            (HevcLevel::L6_2, "Level 6.2"),
            (HevcLevel::L6_3, "Level 6.3"),
            (HevcLevel::L7_0, "Level 7.0"),
            (HevcLevel::L7_1, "Level 7.1"),
            (HevcLevel::L7_2, "Level 7.2"),
            (HevcLevel::L8_5, "Level 8.5"),
        ];
        // Each assigned code is preceded by a reserved interval. The last
        // assigned code fills the entire remaining eight-bit code space.
        const ENTRIES: [ValueInfo; LEVELS.len() * 2] = {
            let mut entries = [reserved_ptl(ValueKey::Exact(0)); LEVELS.len() * 2];
            let mut start = 0;
            let mut i = 0;
            while i < LEVELS.len() {
                let (level, label) = LEVELS[i];
                let code = level.get() as u64;
                entries[i * 2] = reserved_ptl(ValueKey::Range(start, code - 1));
                entries[i * 2 + 1] = ValueInfo {
                    key: ValueKey::Exact(code),
                    label,
                    summary: Some(match level {
                        HevcLevel::L8_5 => {
                            "The tier flag must be one. Table A.8 imposes no limits at level 8.5."
                        }
                        _ if level.get() < HevcLevel::L4_0.get() => {
                            "Only Main tier is defined at this level."
                        }
                        _ => "The tier flag selects Main or High tier limits at this level.",
                    }),
                    status: ValueStatus::Assigned,
                    refs: &[],
                };
                start = code + 1;
                i += 1;
            }
            assert!(start == u8::MAX as u64 + 1);
            entries
        };
        static TABLE: ValueTable = ValueTable::new(
            "hevc.level_idc",
            &[
                media_standards::H265_V11.reference(RefRole::ValueTable, Some("Annex A.4.1")),
                media_standards::H265_V11.reference(RefRole::ValueTable, Some("Table A.8")),
                media_standards::H265_V11.reference(RefRole::ValueTable, Some("Annex A.2")),
            ],
            &ENTRIES,
        );
        &TABLE
    };
}

impl InspectLabel for HevcLevel {
    fn value_info(&self) -> Option<&'static ValueInfo> {
        Self::TABLE.lookup(u64::from(self.get()))
    }

    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        self.value_info().map(|entry| Cow::Borrowed(entry.label))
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

wire_codec::value_table! {
    HevcSampleEntry, "hevc.sample_entry", media_standards::ISO_14496_15_2022, "Annex E.3",
    [
        (Text("hev1"), Assigned, "hev1", "Parameter sets may be carried in the sample entry or in the samples."),
        (Text("hvc1"), Assigned, "hvc1", "Parameter sets are carried in the sample entry only."),
    ]
}

/// General HEVC profile, tier and level shared by hvcC, RFC 6381 and the RBSP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V11, syntax = "7.3.3", reference(spec = media_standards::ISO_14496_15_2022, role = informative, clause = "Annex E.3"))]
#[wire(name = "profile_tier_level")]
#[wire_transient(
    prefix,
    values = HevcSampleEntry,
    doc = "Optional RFC 6381 codec string prefix token (hvc1 or hev1) before the first dot separator."
)]
#[wire_transient(
    separator,
    domain = Fixed,
    doc = "Dot delimiter separating components of an RFC 6381 HEVC codec string."
)]
#[wire_transient(
    extra,
    domain = Text,
    doc = "Unexpected trailing tokens beyond the six constraint bytes in an RFC 6381 HEVC codec string."
)]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Leading or trailing whitespace trimmed around an RFC 6381 HEVC codec string."
)]
pub struct HevcProfileTierLevel {
    /// 2-bit profile namespace (0 = general, 1 = A, 2 = B, 3 = C), encoded as an optional A/B/C prefix in RFC 6381 strings.
    #[wire(values = HevcProfileSpace)]
    pub general_profile_space: HevcProfileSpace,
    /// 1-bit tier indicator (0 = Main tier / L, 1 = High tier / H) selecting the applicable level limits.
    #[wire(values = HevcTier)]
    pub general_tier_flag: HevcTier,
    /// Five-bit code in general_profile_space. Only space zero assigns profiles in this edition.
    /// Compatibility and constraint flags further qualify profile conformance.
    #[wire(contextual_values = HevcProfileIdc)]
    pub general_profile_idc: HevcProfileIdc,
    /// Profile compatibility mask with bit 31 minus j set for profile j. The HEVC codec string reverses the bit order before hexadecimal encoding.
    #[wire(domain = Bitmask, hex)]
    pub general_profile_compatibility_flags: u32,
    /// The first four bits indicate progressive source, interlaced source, non-packed and frame-only content.
    /// The profile and compatibility flags select the remaining constraint and reserved bits, including bit depth, chroma format, intra-only and rate restrictions.
    #[wire(domain = Bitmask, hex)]
    pub general_constraint_indicator_flags: HevcConstraintFlags,
    /// 8-bit general level indicator equal to 30 times the level number (e.g., 93 = 3.1, 120 = 4.0, 255 = 8.5).
    #[wire(values = HevcLevel)]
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
    /// The profile indication in this PTL. A name does not certify that the
    /// full output operation point conforms or that a decoder supports it.
    #[inline]
    pub const fn profile_name(&self) -> &'static str {
        self.general_profile_idc.name_in(
            self.general_profile_space,
            self.general_profile_compatibility_flags,
            self.general_constraint_indicator_flags,
        )
    }

    /// Format the canonical ISO/IEC 14496-15 Annex E.3 RFC 6381 codec parameter suffix
    /// (after `"hvc1."` or `"hev1."`, e.g. `"1.6.L120.B0"`).
    pub fn rfc6381_suffix(&self) -> String {
        self.to_string()
    }
}

// The RBSP (including each sub-layer) and hvcC share the same packed byte.
pub(crate) fn decode_profile_header(
    b: &mut impl BitCursor,
    space: FieldSpec,
    tier: FieldSpec,
    idc: ContextualField,
) -> HevcCodecResult<(HevcProfileSpace, HevcTier, HevcProfileIdc)> {
    let space = b.try_map_bits(space, 2, |v| HevcProfileSpace::try_from_u8(v as u8))?;
    let tier = b.try_map_bit(tier, |v| Ok::<_, HevcCodecError>(HevcTier::from_bool(v)))?;
    let idc = b.try_map_bits(idc.when(space.defines_profile_idc()), 5, |v| {
        HevcProfileIdc::try_from_u8(v as u8)
    })?;
    Ok((space, tier, idc))
}

/// Conditional profile in profile_tier_level(). The level is independently optional.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V11, syntax = "7.3.3")]
pub struct HevcSubLayerProfile {
    /// Two-bit sub-layer profile namespace. Only space zero defines profiles in this edition.
    #[wire(values = HevcProfileSpace)]
    pub sub_layer_profile_space: HevcProfileSpace,
    /// Tier flag selecting Main or High limits for the sub-layer level.
    #[wire(values = HevcTier)]
    pub sub_layer_tier_flag: HevcTier,
    /// Five-bit code in sub_layer_profile_space, qualified by this layer's compatibility and constraint flags.
    #[wire(contextual_values = HevcProfileIdc)]
    pub sub_layer_profile_idc: HevcProfileIdc,
    /// Bit 31 minus j indicates that the sub-layer representation conforms to profile j in profile space zero.
    #[wire(domain = Bitmask, hex)]
    pub sub_layer_profile_compatibility_flags: u32,
    /// The first four bits describe progressive source, interlaced source, non-packed and frame-only content.
    /// The sub-layer profile and compatibility flags select the remaining constraint and reserved bits.
    #[wire(domain = Bitmask, hex)]
    pub sub_layer_constraint_flags: HevcConstraintFlags,
}

impl HevcSubLayerProfile {
    /// This temporal layer's own profile indication, independent of the general PTL.
    #[inline]
    pub const fn profile_name(&self) -> &'static str {
        self.sub_layer_profile_idc.name_in(
            self.sub_layer_profile_space,
            self.sub_layer_profile_compatibility_flags,
            self.sub_layer_constraint_flags,
        )
    }

    // General and temporal profiles share one bit layout, with different field names.
    fn decode(
        b: &mut impl BitCursor,
        space: FieldSpec,
        tier: FieldSpec,
        idc: ContextualField,
        compatibility: FieldSpec,
        constraints: FieldSpec,
    ) -> HevcCodecResult<Self> {
        let (sub_layer_profile_space, sub_layer_tier_flag, sub_layer_profile_idc) =
            decode_profile_header(b, space, tier, idc)?;
        Ok(Self {
            sub_layer_profile_space,
            sub_layer_tier_flag,
            sub_layer_profile_idc,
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
#[wire(spec = media_standards::H265_V11, syntax = "7.3.3")]
pub struct HevcSubLayer {
    /// Optional 88-bit sub-layer profile and constraint syntax.
    #[wire(domain = Structure)]
    pub profile: Option<HevcSubLayerProfile>,
    /// Eight-bit sub-layer level identifier when individually signaled.
    #[wire(values = HevcLevel)]
    pub sub_layer_level_idc: Option<HevcLevel>,
}

/// RBSP-only layer syntax. Empty slots count toward max_sub_layers_minus1.
/// A decoder configuration record and a codec string carry just the general PTL.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V11, syntax = "7.3.3")]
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
    domain = Flag,
    doc = "1-bit flag indicating whether profile and constraint fields are present for this sub-layer in sub_layer_ptl."
)]
#[wire_transient(
    sub_layer_level_present_flag,
    domain = Flag,
    doc = "1-bit flag indicating whether an 8-bit sub_layer_level_idc is present for this sub-layer in sub_layer_ptl."
)]
#[wire_transient(
    reserved_zero_2bits,
    domain = Reserved,
    doc = "Two zero bits per unused sub-layer slot, present only when the stream has more than one temporal sub-layer."
)]
pub struct HevcRbspProfileTierLevel {
    /// General profile, tier, constraint indicators and level.
    #[wire(domain = Structure)]
    pub general: HevcProfileTierLevel,
    /// Temporal layer slots in bitstream order, including omitted profiles.
    #[wire(domain = Structure)]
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
            g.general_profile_space,
            g.general_tier_flag,
            g.general_profile_idc,
            g.general_profile_compatibility_flags,
            g.general_constraint_indicator_flags,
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
                            p.sub_layer_profile_space,
                            p.sub_layer_tier_flag,
                            p.sub_layer_profile_idc,
                            p.sub_layer_profile_compatibility_flags,
                            p.sub_layer_constraint_flags,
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
                c.try_map_uint_str(f.general_profile_space, &profile[..1], |_| {
                    Ok::<_, TextFieldError>((u64::from(space.as_u8()), space))
                })?;
            }
            let general_profile_idc = c.map_decimal_byte(
                f.general_profile_idc.when(space.defines_profile_idc()),
                idc,
                HevcProfileIdc::try_from_u8,
            )?;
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
            let general_tier_flag = c.try_map_uint_str(f.general_tier_flag, tier, |s| {
                let tier = match s {
                    "L" => HevcTier::Main,
                    "H" => HevcTier::High,
                    _ => return Err(TextFieldError::invalid(f.general_tier_flag, root, s)),
                };
                Ok((u64::from(tier.is_high()), tier))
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
    fn multilayer_main_names_require_a_complete_indication_for_the_selected_layer() {
        // Independent PTL fragments. The selected profile's bit is 31 - idc
        // on the wire and bit idc in the RFC 6381 hexadecimal component.
        for (idc, compatibility, family, main, main_10) in [
            (
                6,
                0x02,
                "Multiview Main / Multiview Main 10",
                "Multiview Main",
                "Multiview Main 10",
            ),
            (
                7,
                0x01,
                "Scalable Main / Scalable Main 10",
                "Scalable Main",
                "Scalable Main 10",
            ),
        ] {
            let mut bytes = PTL.to_vec();
            bytes[..11].copy_from_slice(&[idc, compatibility, 0, 0, 0, 0xbf, 0x88, 0, 0, 0, 0]);
            bytes[14..25].copy_from_slice(&[idc, compatibility, 0, 0, 0, 0xbd, 0x88, 0, 0, 0, 0]);
            let report = inspect(&bytes);
            let ptl = report.parsed.unwrap();
            assert_eq!(ptl.general.profile_name(), main);
            assert_eq!(ptl.sub_layers()[0].profile.unwrap().profile_name(), main_10);
            for path in [
                "general_profile_idc",
                "sub_layer_ptl[0].sub_layer_profile_idc",
            ] {
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.value_info().unwrap().label, family);
                assert_eq!(node.meaning.as_deref(), Some(family));
            }
            let mut writer = MsbBitWriter::new();
            ptl.write_rbsp(&mut writer);
            assert_eq!(writer.into_vec(), bytes);
            let mut swapped = bytes;
            swapped.swap(5, 19);
            let ptl = inspect(&swapped).parsed.unwrap();
            assert_eq!(ptl.general.profile_name(), main_10);
            assert_eq!(ptl.sub_layers()[0].profile.unwrap().profile_name(), main);
            let mut general = ptl.general;
            let suffix = format!("{idc}.{:X}.L120.BD.88", 1 << idc);
            assert_eq!(general.rfc6381_suffix(), suffix);
            assert_eq!(suffix.parse::<HevcProfileTierLevel>().unwrap(), general);
            // Every other constraint must also match. Neither a lone max-8-bit
            // flag nor an additional profile's compatibility bit selects a name.
            for bit in [43, 42, 40, 39, 38, 37, 36, 35] {
                general.general_constraint_indicator_flags =
                    HevcConstraintFlags::from_u48(0xbd88_0000_0000 ^ (1 << bit));
                assert_eq!(general.profile_name(), family);
            }
            general.general_constraint_indicator_flags = HevcConstraintFlags::ZERO;
            assert_eq!(general.profile_name(), family);
            general = ptl.general;
            general.general_profile_compatibility_flags = 0x4000_0000;
            assert_eq!(general.profile_name(), family);
            general = ptl.general;
            general.general_profile_space = HevcProfileSpace::A;
            assert_eq!(general.profile_name(), "Reserved profile space");
            assert_eq!(
                general
                    .rfc6381_suffix()
                    .parse::<HevcProfileTierLevel>()
                    .unwrap(),
                general
            );
        }
    }

    #[test]
    fn multilayer_codes_survive_ptl_and_codec_strings_across_editions() {
        use crate::hvcc::HevcDecoderConfigurationRecord;
        use HevcProfileIdc::{
            MultiviewExtended, MultiviewExtended10, MultiviewFormatRangeExtensions,
            ScalableFormatRangeExtensions,
        };

        // Hand-coded PTL fragments test the syntax and assigned family only.
        // An output operation point is required for full conformance.
        for (idc, profile, name, suffix) in [
            (
                10,
                ScalableFormatRangeExtensions,
                "Scalable Format Range Extensions (also Multiview in V10)",
                "10.400.L120.BF.CC",
            ),
            (
                12,
                MultiviewExtended,
                "Multiview Extended",
                "12.1000.L120.B0",
            ),
            (
                13,
                MultiviewExtended10,
                "Multiview Extended 10",
                "13.2000.L120.B0",
            ),
            (
                14,
                MultiviewFormatRangeExtensions,
                "Multiview Format Range Extensions",
                "14.4000.L120.B0",
            ),
        ] {
            let mut bytes = PTL.to_vec();
            bytes[0] = idc;
            bytes[1..5].copy_from_slice(&(1_u32 << (31 - idc)).to_be_bytes());
            // §7.3.3 opens the extra constraints for idc 10. Codes 12–14
            // alone do not signal that branch, even in V11.
            let flags = if idc == 10 { [0xbf, 0xcc] } else { [0xb0, 0] };
            bytes[5..7].copy_from_slice(&flags);
            bytes[7..11].fill(0);
            bytes.copy_within(..11, 14);
            let mut reader = MsbBitReader::new(&bytes);
            let ptl = HevcRbspProfileTierLevel::parse_rbsp(
                &mut reader,
                HevcSubLayerCountMinus1::try_new(4).unwrap(),
            )
            .unwrap();
            let report = inspect(&bytes);
            assert_eq!(report.parsed.unwrap(), ptl);
            assert_eq!(reader.position_bits(), bytes.len() * 8);
            assert_eq!(ptl.general.profile_name(), name);
            assert_eq!(ptl.general.general_profile_idc, profile);
            assert_eq!(profile.as_u8(), idc);
            assert_eq!(
                ptl.sub_layers()[0].profile.unwrap().sub_layer_profile_idc,
                profile
            );
            for (path, byte) in [
                ("general_profile_idc", 0),
                ("sub_layer_ptl[0].sub_layer_profile_idc", 14),
            ] {
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.value, wire_codec::SyntaxValue::UInt(idc.into()));
                assert_eq!(node.meaning.as_deref(), Some(name));
                assert_eq!(node.span.start, BitPos::new(byte, 3));
                assert_eq!(node.span.effective_bits, 5);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
            }
            let mut writer = MsbBitWriter::new();
            ptl.write_rbsp(&mut writer);
            assert_eq!(writer.into_vec(), bytes);

            let text = format!("hvc1.{suffix}");
            let parsed = text.parse::<HevcProfileTierLevel>().unwrap();
            assert_eq!(ptl.general, parsed);
            assert_eq!(parsed.general_profile_idc, profile);
            assert_eq!(parsed.to_string(), suffix);
            assert_eq!(
                HevcProfileTierLevel::inspect_text(&text).parsed.unwrap(),
                parsed
            );
            let size = std::num::NonZeroU32::new(64).unwrap();
            let vps = HevcVps {
                profile_tier_level: ptl.clone(),
                ..Default::default()
            };
            let vps_bytes = vps.to_nalu().encode_to_bytes().unwrap();
            assert_eq!(
                HevcVps::inspect_bytes(vps_bytes.clone()).parsed.unwrap(),
                vps
            );
            let mut sps = HevcSps::minimal_main(size, size, parsed);
            sps.profile_tier_level = ptl;
            let sps_bytes = sps.to_nalu().encode_to_bytes().unwrap();
            assert_eq!(
                HevcSps::inspect_bytes(sps_bytes.clone()).parsed.unwrap(),
                sps
            );
            let record = HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vec![vps_bytes],
                vec![sps_bytes],
                vec![],
                &sps,
            )
            .unwrap();
            assert_eq!(record.profile_tier_level, parsed);
            assert_eq!(record.profile_tier_level.profile_name(), name);
            let hvcc = record.encode_to_bytes().unwrap();
            assert_eq!(hvcc[1..13], bytes[..12]);
            let report = HevcDecoderConfigurationRecord::inspect_bytes(hvcc);
            assert_eq!(report.parsed.unwrap(), record);
            assert_eq!(
                report
                    .tree
                    .find_by_path("general_profile_idc")
                    .unwrap()
                    .meaning
                    .as_deref(),
                Some(name)
            );
            // A recognized code cannot override native reconstruction's sample-format checks.
            assert!(sps.supports_reconstruction_format());
            sps.bit_depth_chroma = HevcBitDepth::BIT10;
            assert!(!sps.supports_reconstruction_format());
        }
        for idc in 0..=31 {
            let id = HevcProfileIdc::try_from(idc).unwrap();
            assert_eq!(id.as_u8(), idc);
            assert_eq!(
                matches!(id, HevcProfileIdc::Other(_)),
                matches!(idc, 0 | 15..=31)
            );
        }
        assert!(HevcProfileIdc::try_from(32).is_err());
    }

    #[test]
    fn profile_idc_uses_each_layers_own_profile_space() {
        use wire_codec::{SyntaxTree, SyntaxValue};

        let check = |tree: &SyntaxTree, path: &str, general: bool| {
            let node = tree.find_by_path(path).unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(14));
            assert_eq!(node.span.effective_bits, 5);
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
            let expected = general.then(|| HevcProfileIdc::TABLE.lookup(14).unwrap());
            assert_eq!(node.value_info(), expected);
            assert_eq!(node.meaning.as_deref(), expected.map(|entry| entry.label));
        };
        for (header, sub_header) in [(0x4e, 0x0e), (0x0e, 0x8e), (0xce, 0x4e)] {
            let mut bytes = PTL.to_vec();
            bytes[0] = header;
            bytes[14] = sub_header;
            let report = inspect(&bytes);
            let ptl = report.parsed.unwrap();
            let size = std::num::NonZeroU32::new(64).unwrap();
            let mut sps = HevcSps::minimal_main(size, size, ptl.general);
            sps.profile_tier_level = ptl.clone();
            let vps = HevcVps {
                profile_tier_level: ptl,
                ..Default::default()
            };
            let sps_report = HevcSps::inspect_bytes(sps.to_nalu().encode_to_bytes().unwrap());
            let vps_report = HevcVps::inspect_bytes(vps.to_nalu().encode_to_bytes().unwrap());
            assert_eq!(sps_report.parsed.unwrap(), sps);
            assert_eq!(vps_report.parsed.unwrap(), vps);
            for tree in [&report.tree, &sps_report.tree, &vps_report.tree] {
                check(tree, "general_profile_idc", header == 0x0e);
                check(
                    tree,
                    "sub_layer_ptl[0].sub_layer_profile_idc",
                    sub_header == 0x0e,
                );
            }
        }
    }

    #[test]
    fn profile_and_level_assignments_cover_their_complete_wire_widths() {
        for idc in 0..32 {
            let profile = HevcProfileIdc::from_5bits(idc);
            let entry = profile.value_info().unwrap();
            let status = if (1..=14).contains(&idc) {
                ValueStatus::Assigned
            } else {
                ValueStatus::Reserved
            };
            assert_eq!(entry.status, status, "profile {idc}");
            assert_eq!(profile.as_u8(), idc);
            assert_eq!(profile.inspect_label().as_deref(), Some(entry.label));
        }
        assert!(HevcProfileIdc::TABLE.lookup(32).is_none());
        for (idc, clause, historical) in [
            (6, "Annex G.11.1.1", Some("Annex G.11.1.1")),
            (7, "Annex H.11.1.1", None),
            (10, "Annex H.11.1.2", Some("Annex G.11.1.2")),
            (12, "Annex G.11.1.2", None),
            (13, "Annex G.11.1.2", None),
            (14, "Annex G.11.1.3", None),
        ] {
            let profile = HevcProfileIdc::from_5bits(idc);
            let entry = profile.value_info().unwrap();
            assert_eq!(entry.label, profile.name());
            assert_eq!(
                entry.refs[0],
                media_standards::H265_V11.reference(RefRole::ValueTable, Some(clause))
            );
            assert_eq!(
                entry.refs.get(1).copied(),
                historical.map(|clause| media_standards::H265_V10
                    .reference(RefRole::Informative, Some(clause)))
            );
        }

        for idc in 0..=u8::MAX {
            let level = HevcLevel::new(idc);
            let entry = level.value_info().unwrap();
            let assigned = matches!(
                idc,
                30 | 60
                    | 63
                    | 90
                    | 93
                    | 120
                    | 123
                    | 150
                    | 153
                    | 156
                    | 180
                    | 183
                    | 186
                    | 189
                    | 210
                    | 213
                    | 216
                    | 255
            );
            if assigned {
                assert_eq!(entry.status, ValueStatus::Assigned);
                assert_eq!(entry.label, format!("Level {}.{}", idc / 30, idc % 30 / 3));
            } else {
                assert_eq!(entry.status, ValueStatus::Reserved, "level {idc}");
                assert_eq!(level.inspect_label().as_deref(), Some("Reserved"));
            }
        }
        assert!(HevcLevel::TABLE.lookup(256).is_none());
    }

    #[test]
    fn codec_string_tokens_keep_their_ranges_and_resolve_the_binary_codes() {
        use wire_codec::SyntaxValue;

        for (text, prefix, space, tier) in [
            ("hvc1.A1.6.L120", "hvc1", 1, 0),
            ("hev1.B1.6.H120", "hev1", 2, 1),
            ("hev1.C1.6.H120", "hev1", 3, 1),
        ] {
            let report = HevcProfileTierLevel::inspect_text(text);
            let parsed = report.parsed.unwrap();
            assert_eq!(parsed, text.parse().unwrap());
            assert_eq!(parsed.rfc6381_suffix(), &text[5..]);
            let node = report.tree.find_by_path("prefix").unwrap();
            assert_eq!(node.value_info().unwrap().label, prefix);
            for (path, range, code, table) in [
                (
                    "general_profile_space",
                    5..6,
                    space,
                    HevcProfileSpace::TABLE,
                ),
                ("general_tier_flag", 10..11, tier, HevcTier::TABLE),
            ] {
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.span.byte_range(), range);
                assert_eq!(node.value, SyntaxValue::UInt(code));
                assert!(std::ptr::eq(
                    node.value_info().unwrap(),
                    table.lookup(code).unwrap()
                ));
            }
        }
        for text in [
            "hvc1.A14.4000.L120.B0",
            "hev1.B14.4000.L120.B0",
            "C14.4000.L120.B0",
        ] {
            let report = HevcProfileTierLevel::inspect_text(text);
            let parsed = report.parsed.unwrap();
            assert_eq!(parsed, text.parse().unwrap());
            assert_eq!(parsed.profile_name(), "Reserved profile space");
            let node = report.tree.find_by_path("general_profile_idc").unwrap();
            assert_eq!(&text[node.span.byte_range()], "14");
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert_eq!(node.value, SyntaxValue::UInt(14));
            assert!(node.value_info().is_none());
            assert!(node.meaning.is_none());
        }
        let report = HevcProfileTierLevel::inspect_text("hvc1.12.0.L189");
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed.rfc6381_suffix(), "12.0.L189");
        assert!(report.tree.find_by_path("general_profile_space").is_none());
        for (path, label) in [
            ("general_profile_idc", "Multiview Extended"),
            ("general_level_idc", "Level 6.3"),
        ] {
            assert_eq!(
                report
                    .tree
                    .find_by_path(path)
                    .unwrap()
                    .value_info()
                    .unwrap()
                    .label,
                label
            );
        }
        let report = HevcProfileTierLevel::inspect_text("1.6.X120");
        assert!(report.parsed.is_err());
        let invalid = report.tree.find_by_path("general_tier_flag").unwrap();
        assert_eq!(invalid.span.byte_range(), 4..5);
        assert_eq!(invalid.value, SyntaxValue::Text("X".into()));
        assert_eq!(invalid.status, NodeStatus::Invalid);
        assert!(invalid.value_info().is_none());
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
        for (path, entry) in [
            ("general_profile_idc", HevcProfileIdc::TABLE.lookup(1)),
            ("general_level_idc", HevcLevel::TABLE.lookup(120)),
            (
                "sub_layer_ptl[0].sub_layer_profile_space",
                HevcProfileSpace::TABLE.lookup(2),
            ),
            (
                "sub_layer_ptl[0].sub_layer_tier_flag",
                HevcTier::TABLE.lookup(1),
            ),
            (
                "sub_layer_ptl[1].sub_layer_level_idc",
                HevcLevel::TABLE.lookup(93),
            ),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert!(std::ptr::eq(node.value_info().unwrap(), entry.unwrap()));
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
                let node = traced
                    .tree
                    .find_by_path("sub_layer_ptl[2].sub_layer_level_idc")
                    .unwrap();
                assert_eq!(node.status, NodeStatus::Truncated);
                assert!(node.value_info().is_none());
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
