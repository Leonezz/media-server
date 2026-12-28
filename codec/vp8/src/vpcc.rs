//! WebM / ISO-BMFF `VPCodecConfigurationRecord` (`vpcC` Version 1) for VP8 / VP9 container
//! signaling (Enhanced RTMP/FLV `SequenceStart`, MP4 `vpcC`, and MoQ `initData`).
//!
//! ```text
//! aligned(8) class VPCodecConfigurationRecord {
//!     unsigned int(8)     profile;
//!     unsigned int(8)     level;
//!     unsigned int(4)     bitDepth;
//!     unsigned int(3)     chromaSubsampling;
//!     unsigned int(1)     videoFullRangeFlag;
//!     unsigned int(8)     colourPrimaries;
//!     unsigned int(8)     transferCharacteristics;
//!     unsigned int(8)     matrixCoefficients;
//!     unsigned int(16)    codecIntializationDataSize; // MUST be 0 for VP8/VP9
//! }
//! ```

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, InspectReport, StructSchema,
    WireDecode, WireDecodeWith, WireEncode, WireEncodeWith, WireInspect, WireInspectWith,
    WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use crate::errors::{Vp8CodecError, Vp8CodecResult};

/// Canonical ISO-BMFF `VPCodecConfigurationBox` (`vpcC`) `FullBox` version (`1`).
pub const VPCC_FULLBOX_VERSION_1: u8 = 1;

/// Closed 2-bit VPx profile (`0..=3`) in `VPCodecConfigurationRecord`.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, InspectLabel)]
#[inspect(table = "vpcc.profile", spec = media_standards::VP_ISOBMFF_1_1)]
pub enum VpProfile {
    /// 8-bit 4:2:0 coding (only profile permitted for VP8).
    #[default]
    #[inspect(label = "Profile 0")]
    Profile0 = 0,
    /// 8-bit 4:2:2 or 4:4:4 coding (VP9).
    #[inspect(label = "Profile 1")]
    Profile1 = 1,
    /// 10-bit or 12-bit 4:2:0 coding (VP9).
    #[inspect(label = "Profile 2")]
    Profile2 = 2,
    /// 10-bit or 12-bit 4:2:2 or 4:4:4 coding (VP9).
    #[inspect(label = "Profile 3")]
    Profile3 = 3,
}

impl VpProfile {
    pub fn try_from_u8(val: u8) -> Vp8CodecResult<Self> {
        match val {
            0 => Ok(Self::Profile0),
            1 => Ok(Self::Profile1),
            2 => Ok(Self::Profile2),
            3 => Ok(Self::Profile3),
            other => Err(Vp8CodecError::InvalidVpccProfile(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for VpProfile {
    type Error = Vp8CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<VpProfile> for u8 {
    #[inline]
    fn from(profile: VpProfile) -> Self {
        profile.as_u8()
    }
}

/// Both binding editions use FullBox version 1. A container reader cannot
/// distinguish the edition from the box header. Only v1.0 defines level 0.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum VpLevelPolicy {
    #[default]
    StrictV1_1,
    AllowV1_0Undefined,
}

impl VpLevelPolicy {
    pub fn parse(self, value: u8) -> Vp8CodecResult<VpLevel> {
        if self == Self::AllowV1_0Undefined && value == VpLevel::Undefined.as_u8() {
            return Ok(VpLevel::Undefined);
        }
        VpLevel::try_from_u8(value)
    }
}

/// VP Codec ISO Media File Format Binding level table. Plain conversions
/// use v1.1. An explicit policy is required for the v1.0 undefined code.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VpLevel {
    Undefined = 0,
    #[default]
    L1_0 = 10,
    L1_1 = 11,
    L2_0 = 20,
    L2_1 = 21,
    L3_0 = 30,
    L3_1 = 31,
    L4_0 = 40,
    L4_1 = 41,
    L5_0 = 50,
    L5_1 = 51,
    L5_2 = 52,
    L6_0 = 60,
    L6_1 = 61,
    L6_2 = 62,
}

impl VpLevel {
    pub fn try_from_u8(val: u8) -> Vp8CodecResult<Self> {
        match val {
            10 => Ok(Self::L1_0),
            11 => Ok(Self::L1_1),
            20 => Ok(Self::L2_0),
            21 => Ok(Self::L2_1),
            30 => Ok(Self::L3_0),
            31 => Ok(Self::L3_1),
            40 => Ok(Self::L4_0),
            41 => Ok(Self::L4_1),
            50 => Ok(Self::L5_0),
            51 => Ok(Self::L5_1),
            52 => Ok(Self::L5_2),
            60 => Ok(Self::L6_0),
            61 => Ok(Self::L6_1),
            62 => Ok(Self::L6_2),
            other => Err(Vp8CodecError::InvalidVpccLevel(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Lower bound based on coded picture size. Rate and bitrate require stream context.
    pub const fn estimate_for_picture(width: u32, height: u32) -> Self {
        let samples = width as u64 * height as u64;
        let side = if width > height { width } else { height };
        match (samples, side) {
            (..=36_864, ..=512) => Self::L1_0,
            (..=73_728, ..=768) => Self::L1_1,
            (..=122_880, ..=960) => Self::L2_0,
            (..=245_760, ..=1344) => Self::L2_1,
            (..=552_960, ..=2048) => Self::L3_0,
            (..=983_040, ..=2752) => Self::L3_1,
            (..=2_228_224, ..=4160) => Self::L4_0,
            (..=8_912_896, ..=8384) => Self::L5_0,
            _ => Self::L6_0,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Undefined => "Undefined (VP-ISOBMFF 1.0)",
            Self::L1_0 => "1.0",
            Self::L1_1 => "1.1",
            Self::L2_0 => "2.0",
            Self::L2_1 => "2.1",
            Self::L3_0 => "3.0",
            Self::L3_1 => "3.1",
            Self::L4_0 => "4.0",
            Self::L4_1 => "4.1",
            Self::L5_0 => "5.0",
            Self::L5_1 => "5.1",
            Self::L5_2 => "5.2",
            Self::L6_0 => "6.0",
            Self::L6_1 => "6.1",
            Self::L6_2 => "6.2",
        }
    }
}

impl InspectLabel for VpLevel {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        Some(std::borrow::Cow::Borrowed(self.label()))
    }
}

impl TryFrom<u8> for VpLevel {
    type Error = Vp8CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<VpLevel> for u8 {
    #[inline]
    fn from(level: VpLevel) -> Self {
        level.as_u8()
    }
}

/// Validated `VPCodecConfigurationRecord` bit depth (`8`, `10`, or `12` bits per component).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, InspectLabel)]
#[inspect(table = "vpcc.bit_depth", spec = media_standards::VP_ISOBMFF_1_1)]
pub enum VpBitDepth {
    /// 8 bits per component (profiles 0 and 1).
    #[default]
    #[inspect(label = "8-bit")]
    Bit8 = 8,
    /// 10 bits per component (profiles 2 and 3).
    #[inspect(label = "10-bit")]
    Bit10 = 10,
    /// 12 bits per component (profiles 2 and 3).
    #[inspect(label = "12-bit")]
    Bit12 = 12,
}

impl VpBitDepth {
    pub fn try_from_u8(val: u8) -> Vp8CodecResult<Self> {
        match val {
            8 => Ok(Self::Bit8),
            10 => Ok(Self::Bit10),
            12 => Ok(Self::Bit12),
            other => Err(Vp8CodecError::InvalidBitDepth(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for VpBitDepth {
    type Error = Vp8CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<VpBitDepth> for u8 {
    #[inline]
    fn from(bit_depth: VpBitDepth) -> Self {
        bit_depth.as_u8()
    }
}

/// Validated `VPCodecConfigurationRecord` 3-bit chroma subsampling code (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "vpcc.chroma_subsampling", spec = media_standards::VP_ISOBMFF_1_1)]
pub enum VpChromaSubsampling {
    /// 4:2:0 chroma vertically aligned (left-sited).
    #[default]
    #[inspect(label = "4:2:0 vertical")]
    Yuv420Vertical = 0,
    /// 4:2:0 chroma colocated with luma (0, 0).
    #[inspect(label = "4:2:0 colocated")]
    Yuv420Colocated = 1,
    /// 4:2:2 horizontal chroma subsampling.
    #[inspect(label = "4:2:2")]
    Yuv422 = 2,
    /// 4:4:4 full-resolution chroma (required for identity/RGB matrix).
    #[inspect(label = "4:4:4")]
    Yuv444 = 3,
}

impl VpChromaSubsampling {
    pub fn try_from_bits(bits: u8) -> Vp8CodecResult<Self> {
        match bits {
            0 => Ok(Self::Yuv420Vertical),
            1 => Ok(Self::Yuv420Colocated),
            2 => Ok(Self::Yuv422),
            3 => Ok(Self::Yuv444),
            other => Err(Vp8CodecError::InvalidChromaSubsampling(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for VpChromaSubsampling {
    type Error = Vp8CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_bits(value)
    }
}

impl From<VpChromaSubsampling> for u8 {
    #[inline]
    fn from(subsampling: VpChromaSubsampling) -> Self {
        subsampling.as_u8()
    }
}

/// 8-byte `VPCodecConfigurationRecord` payload inside a `vpcC` box or Enhanced FLV sequence header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vpcc_record", spec = media_standards::VP_ISOBMFF_1_1)]
#[wire_scope(
    pixel_format,
    doc = "Packed pixel-format byte carrying 4-bit bitDepth, 3-bit chromaSubsampling, and 1-bit videoFullRangeFlag."
)]
#[wire_transient(
    codec_initialization_data_size,
    unit = "bytes",
    doc = "16-bit big-endian byte length of trailing codec initialization data.",
    note = "Must be 0 for VP8 and VP9."
)]
pub struct VpCodecConfigurationRecord {
    /// VP codec coding profile identifier (0..=3).
    #[wire(
        values = VpProfile,
        note = "Must be 0 for VP8; 0..=3 for VP9 matching bitDepth and chromaSubsampling."
    )]
    pub profile: VpProfile,
    /// Level in tenths, or the explicit undefined code from VP-ISOBMFF 1.0.
    #[wire(
        reference(spec = media_standards::VP_ISOBMFF_1_0, role = value_table),
        note = "Level 0 is Undefined in v1.0 and absent from v1.1."
    )]
    pub level: VpLevel,
    /// Bit depth per luma and chroma sample.
    #[wire(
        rename = "bitDepth",
        unit = "bits",
        values = VpBitDepth,
        note = "4-bit field; permitted values are 8 (profiles 0–1) or 10/12 (profiles 2–3)."
    )]
    pub bit_depth: VpBitDepth,
    /// 3-bit chroma subsampling layout and 4:2:0 sample siting.
    #[wire(
        rename = "chromaSubsampling",
        values = VpChromaSubsampling,
        note = "4:2:0 codes (0–1) require even profiles; 4:2:2/4:4:4 codes (2–3) require odd profiles."
    )]
    pub chroma_subsampling: VpChromaSubsampling,
    /// 1-bit range flag selecting studio/limited swing (0) or full range (1).
    #[wire(
        rename = "videoFullRangeFlag",
        note = "0 for studio swing; 1 for full range."
    )]
    pub video_full_range_flag: bool,
    /// CICP colour primaries code point specifying source chromaticity coordinates.
    #[wire(
        rename = "colourPrimaries",
        reference(spec = media_standards::H273_V4, clause = "8.1", role = value_table)
    )]
    pub colour_primaries: CicpColorPrimaries,
    /// CICP opto-electronic transfer characteristics code point.
    #[wire(
        rename = "transferCharacteristics",
        reference(spec = media_standards::H273_V4, clause = "8.2", role = value_table)
    )]
    pub transfer_characteristics: CicpTransferCharacteristics,
    /// CICP matrix coefficients code point for luma and chroma derivation.
    #[wire(
        rename = "matrixCoefficients",
        reference(spec = media_standards::H273_V4, clause = "8.3", role = value_table),
        note = "Identity matrix (0) requires 4:4:4 chroma subsampling."
    )]
    pub matrix_coefficients: CicpMatrixCoefficients,
}

impl Default for VpCodecConfigurationRecord {
    fn default() -> Self {
        Self::vp8_default()
    }
}

/// The container selects the codec. A raw vpcC alone cannot distinguish them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VpCodec {
    Vp8,
    Vp9,
}

impl VpCodecConfigurationRecord {
    pub const LEN: usize = 8;

    /// Canonical 8-bit 4:2:0 BT.601/unspecified `VPCodecConfigurationRecord` for VP8.
    pub const fn vp8_default() -> Self {
        Self {
            profile: VpProfile::Profile0,
            level: VpLevel::L1_0,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            video_full_range_flag: false,
            colour_primaries: CicpColorPrimaries::Unspecified,
            transfer_characteristics: CicpTransferCharacteristics::Unspecified,
            matrix_coefficients: CicpMatrixCoefficients::Unspecified,
        }
    }

    /// VP-ISOBMFF v1.1, Optional Fields. These defaults apply only when the
    /// entire color group is omitted from a codecs parameter string.
    pub const fn from_codec_fields(
        profile: VpProfile,
        level: VpLevel,
        bit_depth: VpBitDepth,
    ) -> Self {
        Self {
            profile,
            level,
            bit_depth,
            chroma_subsampling: VpChromaSubsampling::Yuv420Colocated,
            video_full_range_flag: false,
            colour_primaries: CicpColorPrimaries::Bt709,
            transfer_characteristics: CicpTransferCharacteristics::Bt709,
            matrix_coefficients: CicpMatrixCoefficients::Bt709,
        }
    }

    /// Convert into a 12-byte `FullBox` (`version = 1, flags = 0` + 8-byte record) as emitted by
    /// FFmpeg / OBS Enhanced RTMP `SequenceStart` and ISO-BMFF `vpcC` boxes.
    #[inline]
    pub const fn into_full_box(self) -> VpcCFullBox {
        VpcCFullBox {
            flags: VpcCFlags::ZERO,
            record: self,
        }
    }

    /// Decode either a 12-byte `FullBox`-prefixed `vpcC` (`[0x01, flags..]` + 8-byte record,
    /// used by FFmpeg/OBS Enhanced FLV) or an 8-byte bare `VPCodecConfigurationRecord`.
    /// Container interchange accepts the v1.0 undefined level without guessing a level.
    pub fn decode_vpcc_flexible(raw: &[u8], codec: VpCodec) -> Vp8CodecResult<Self> {
        let policy = VpLevelPolicy::AllowV1_0Undefined;
        let record = if raw.len() == Self::LEN {
            Self::decode_with_exact(raw, policy)?
        } else {
            VpcCFullBox::decode_with_exact(raw, policy)?.checked_record()?
        };
        record.validate_for(codec)?;
        Ok(record)
    }

    pub fn inspect_vpcc_flexible(
        bytes: Bytes,
        codec: VpCodec,
    ) -> InspectReport<Self, Vp8CodecError> {
        let policy = VpLevelPolicy::AllowV1_0Undefined;
        let mut report = if bytes.len() == Self::LEN {
            Self::inspect_bytes_with(bytes, policy)
        } else {
            let InspectReport { parsed, tree } = VpcCFullBox::inspect_bytes_with(bytes, policy);
            InspectReport {
                parsed: parsed.and_then(VpcCFullBox::checked_record),
                tree,
            }
        };
        report.parsed = report.parsed.and_then(|record| {
            record.validate_for(codec)?;
            Ok(record)
        });
        report
    }

    /// Container counterpart to `decode_vpcc_flexible`. Preserve the actual
    /// declaration, including v1.0 level 0, in a canonical version-1 FullBox.
    pub fn encode_vpcc(self, codec: VpCodec) -> Vp8CodecResult<Bytes> {
        self.validate_for(codec)?;
        self.into_full_box()
            .encode_with_to_bytes(VpLevelPolicy::AllowV1_0Undefined)
    }

    /// VP Codec ISO Media File Format Binding, Configuration Box semantics.
    /// Keep the raw grammar inspectable even for inconsistent declarations.
    pub fn validate_for(&self, codec: VpCodec) -> Vp8CodecResult<()> {
        let profile = self.profile.as_u8();
        let depth = self.bit_depth.as_u8();
        let chroma = self.chroma_subsampling.as_u8();
        let matrix = self.matrix_coefficients.as_u8();
        if (codec == VpCodec::Vp8 && profile != 0)
            || (profile < 2) != (depth == 8)
            || (profile & 1 == 0) != (chroma < 2)
            || (matrix == 0 && chroma != 3)
        {
            return Err(Vp8CodecError::IncompatibleVpcc {
                codec: match codec {
                    VpCodec::Vp8 => "VP8",
                    VpCodec::Vp9 => "VP9",
                },
                profile,
                depth,
                chroma,
                matrix,
            });
        }
        Ok(())
    }
}

/// Full codecs parameter suffix shared by the VP8 and VP9 sample entries.
impl std::fmt::Display for VpCodecConfigurationRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:02}.{:02}.{:02}.{:02}.{:02}.{:02}.{:02}.{:02}",
            self.profile.as_u8(),
            self.level.as_u8(),
            self.bit_depth.as_u8(),
            self.chroma_subsampling.as_u8(),
            self.colour_primaries.as_u8(),
            self.transfer_characteristics.as_u8(),
            self.matrix_coefficients.as_u8(),
            u8::from(self.video_full_range_flag),
        )
    }
}

impl WireInspect for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, VpLevelPolicy::StrictV1_1)
    }
}

impl WireInspectWith<VpLevelPolicy> for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        policy: VpLevelPolicy,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let profile = c.try_map_u8(f.profile, VpProfile::try_from_u8)?;
        let level = c.try_map_u8(f.level, |v| policy.parse(v))?;
        let (bit_depth, chroma_subsampling, video_full_range_flag) = c
            .msb_fields::<1, _, _, Vp8CodecError, _>(f.pixel_format, |b| {
                let bit_depth =
                    b.try_map_bits(f.bit_depth, 4, |v| VpBitDepth::try_from_u8(v as u8))?;
                let chroma_subsampling = b.try_map_bits(f.chroma_subsampling, 3, |v| {
                    VpChromaSubsampling::try_from_bits(v as u8)
                })?;
                let video_full_range_flag = b.bit(f.video_full_range_flag)?;
                Ok((bit_depth, chroma_subsampling, video_full_range_flag))
            })?;
        let colour_primaries = c.try_map_u8(f.colour_primaries, |cp_raw| {
            if cp_raw == 0 {
                Ok(CicpColorPrimaries::Unspecified)
            } else {
                CicpColorPrimaries::try_from_u8(cp_raw)
            }
        })?;
        let transfer_characteristics = c.try_map_u8(f.transfer_characteristics, |tc_raw| {
            if tc_raw == 0 {
                Ok(CicpTransferCharacteristics::Unspecified)
            } else {
                CicpTransferCharacteristics::try_from_u8(tc_raw)
            }
        })?;
        let matrix_coefficients = c.try_map_u8(f.matrix_coefficients, |v| {
            CicpMatrixCoefficients::try_from_u8(v)
        })?;
        let _init_data_size = c.try_map_u16_be(f.codec_initialization_data_size, |sz| {
            if sz != 0 {
                return Err(Vp8CodecError::NonEmptyVpccCodecInitData(sz));
            }
            Ok(sz)
        })?;
        Ok(Self {
            profile,
            level,
            bit_depth,
            chroma_subsampling,
            video_full_range_flag,
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
        })
    }
}

impl WireDecode for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireDecodeWith<VpLevelPolicy> for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        policy: VpLevelPolicy,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, policy)
    }
}

impl WireEncode for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.encode_with(writer, VpLevelPolicy::StrictV1_1)
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

impl WireEncodeWith<VpLevelPolicy> for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        policy: VpLevelPolicy,
    ) -> Result<(), Self::Error> {
        policy.parse(self.level.as_u8())?;
        writer.write_u8(self.profile.as_u8());
        writer.write_u8(self.level.as_u8());
        let b2 = (self.bit_depth.as_u8() << 4)
            | (self.chroma_subsampling.as_u8() << 1)
            | u8::from(self.video_full_range_flag);
        writer.write_u8(b2);
        writer.write_u8(self.colour_primaries.as_u8());
        writer.write_u8(self.transfer_characteristics.as_u8());
        writer.write_u8(self.matrix_coefficients.as_u8());
        writer.write_u16_be(0);
        Ok(())
    }

    fn encoded_size_hint_with(&self, _: &VpLevelPolicy) -> usize {
        Self::LEN
    }
}

/// Validated 24-bit ISO-BMFF `FullBox` flags (`0..=0x00FF_FFFF`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VpcCFlags(u32);

impl VpcCFlags {
    pub const ZERO: Self = Self(0);

    pub fn try_new(raw: u32) -> Vp8CodecResult<Self> {
        if raw > 0x00FF_FFFF {
            return Err(Vp8CodecError::InvalidVpccFlags(raw));
        }
        Ok(Self(raw))
    }

    #[inline]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for VpcCFlags {
    type Error = Vp8CodecError;

    #[inline]
    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<VpcCFlags> for u32 {
    #[inline]
    fn from(flags: VpcCFlags) -> Self {
        flags.0
    }
}

impl InspectLabel for VpcCFlags {}

/// 12-byte ISO-BMFF `vpcC` `FullBox` body (`version = 1` + 24-bit `flags` + [`VpCodecConfigurationRecord`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(
    name = "vpcc_full_box",
    spec = media_standards::VP_ISOBMFF_1_1,
    reference(spec = media_standards::ISO_14496_12_2026, clause = "4.2.2", role = syntax)
)]
#[wire_transient(
    version,
    reference(spec = media_standards::ISO_14496_12_2026, clause = "4.2.2", role = syntax),
    doc = "ISO-BMFF FullBox version byte.",
    note = "Must be 1 for VPCodecConfigurationBox version 1."
)]
pub struct VpcCFullBox {
    /// 24-bit ISO-BMFF FullBox flags field.
    #[wire(
        hex,
        reference(spec = media_standards::ISO_14496_12_2026, clause = "4.2.2", role = syntax),
        note = "Must be 0 for vpcC version 1."
    )]
    pub flags: VpcCFlags,
    /// 8-byte VPCodecConfigurationRecord payload.
    pub record: VpCodecConfigurationRecord,
}

impl VpcCFullBox {
    pub const LEN: usize = 4 + VpCodecConfigurationRecord::LEN;

    fn checked_record(self) -> Vp8CodecResult<VpCodecConfigurationRecord> {
        if self.flags != VpcCFlags::ZERO {
            return Err(Vp8CodecError::InvalidVpccFlags(self.flags.get()));
        }
        Ok(self.record)
    }
}

impl From<VpCodecConfigurationRecord> for VpcCFullBox {
    #[inline]
    fn from(record: VpCodecConfigurationRecord) -> Self {
        record.into_full_box()
    }
}

impl From<VpcCFullBox> for VpCodecConfigurationRecord {
    #[inline]
    fn from(full_box: VpcCFullBox) -> Self {
        full_box.record
    }
}

impl WireInspect for VpcCFullBox {
    type Error = Vp8CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, VpLevelPolicy::StrictV1_1)
    }
}

impl WireInspectWith<VpLevelPolicy> for VpcCFullBox {
    type Error = Vp8CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        policy: VpLevelPolicy,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let _version = c.try_map_u8(f.version, |version| {
            if version != VPCC_FULLBOX_VERSION_1 {
                return Err(Vp8CodecError::UnsupportedVpccBoxVersion(version));
            }
            Ok(version)
        })?;
        let flags = VpcCFlags(c.u24_be(f.flags)?);
        let record = c.scope(f.record, |c| {
            VpCodecConfigurationRecord::decode_wire_with(c, policy)
        })?;
        Ok(Self { flags, record })
    }
}

impl WireDecode for VpcCFullBox {
    type Error = Vp8CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireDecodeWith<VpLevelPolicy> for VpcCFullBox {
    type Error = Vp8CodecError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        policy: VpLevelPolicy,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, policy)
    }
}

impl WireEncode for VpcCFullBox {
    type Error = Vp8CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.encode_with(writer, VpLevelPolicy::StrictV1_1)
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

impl WireEncodeWith<VpLevelPolicy> for VpcCFullBox {
    type Error = Vp8CodecError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        policy: VpLevelPolicy,
    ) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            writer.write_u8(VPCC_FULLBOX_VERSION_1);
            writer.write_u24_be(self.flags.get())?;
            self.record.encode_with(writer, policy)
        })
    }

    fn encoded_size_hint_with(&self, _: &VpLevelPolicy) -> usize {
        Self::LEN
    }
}
