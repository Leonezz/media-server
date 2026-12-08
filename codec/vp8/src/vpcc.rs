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

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteReader, ByteWriter, WireDecode, WireEncode,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use crate::errors::{Vp8CodecError, Vp8CodecResult};

/// Canonical ISO-BMFF `VPCodecConfigurationBox` (`vpcC`) `FullBox` version (`1`).
pub const VPCC_FULLBOX_VERSION_1: u8 = 1;

/// Closed 2-bit VPx profile (`0..=3`) in `VPCodecConfigurationRecord`.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VpProfile {
    #[default]
    Profile0 = 0,
    Profile1 = 1,
    Profile2 = 2,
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

/// Normative WebM / W3C WebCodecs `VPCodecConfigurationRecord` level table.
///
/// Per the VP Codec ISO Media File Format Binding specification, values outside
/// `{0, 10, 11, 20, 21, 30, 31, 40, 41, 50, 51, 52, 60, 61, 62, 255}` are undefined and forbidden.
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VpLevel {
    /// `0`: Undefined (mandatory for VP8; allowed for VP9 when level is unspecified).
    #[default]
    Undefined = 0,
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
    /// `255`: Maximum parameters level.
    MaxParams = 255,
}

impl VpLevel {
    pub fn try_from_u8(val: u8) -> Vp8CodecResult<Self> {
        match val {
            0 => Ok(Self::Undefined),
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
            255 => Ok(Self::MaxParams),
            other => Err(Vp8CodecError::InvalidVpccLevel(other)),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn label(self) -> Option<&'static str> {
        match self {
            Self::Undefined => None,
            Self::L1_0 => Some("1.0"),
            Self::L1_1 => Some("1.1"),
            Self::L2_0 => Some("2.0"),
            Self::L2_1 => Some("2.1"),
            Self::L3_0 => Some("3.0"),
            Self::L3_1 => Some("3.1"),
            Self::L4_0 => Some("4.0"),
            Self::L4_1 => Some("4.1"),
            Self::L5_0 => Some("5.0"),
            Self::L5_1 => Some("5.1"),
            Self::L5_2 => Some("5.2"),
            Self::L6_0 => Some("6.0"),
            Self::L6_1 => Some("6.1"),
            Self::L6_2 => Some("6.2"),
            Self::MaxParams => Some("Max"),
        }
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
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VpBitDepth {
    #[default]
    Bit8 = 8,
    Bit10 = 10,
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
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VpChromaSubsampling {
    /// `0`: 4:2:0 vertical.
    #[default]
    Yuv420Vertical = 0,
    /// `1`: 4:2:0 colocated with luma `(0, 0)`.
    Yuv420Colocated = 1,
    /// `2`: 4:2:2.
    Yuv422 = 2,
    /// `3`: 4:4:4.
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

/// 8-byte `VPCodecConfigurationRecord` (`vpcC` v1 payload body without the 4-byte `FullBox` header).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VpCodecConfigurationRecord {
    pub profile: VpProfile,
    pub level: VpLevel,
    pub bit_depth: VpBitDepth,
    pub chroma_subsampling: VpChromaSubsampling,
    pub video_full_range_flag: bool,
    pub colour_primaries: CicpColorPrimaries,
    pub transfer_characteristics: CicpTransferCharacteristics,
    pub matrix_coefficients: CicpMatrixCoefficients,
}

impl Default for VpCodecConfigurationRecord {
    fn default() -> Self {
        Self::vp8_default()
    }
}

impl VpCodecConfigurationRecord {
    pub const LEN: usize = 8;

    /// Canonical 8-bit 4:2:0 BT.601/unspecified `VPCodecConfigurationRecord` for VP8.
    pub const fn vp8_default() -> Self {
        Self {
            profile: VpProfile::Profile0,
            level: VpLevel::Undefined,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            video_full_range_flag: false,
            colour_primaries: CicpColorPrimaries::Unspecified,
            transfer_characteristics: CicpTransferCharacteristics::Unspecified,
            matrix_coefficients: CicpMatrixCoefficients::Unspecified,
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
    pub fn decode_vpcc_flexible(raw: &[u8]) -> Vp8CodecResult<Self> {
        if raw.len() >= VpcCFullBox::LEN && raw[0] == VPCC_FULLBOX_VERSION_1 {
            // Disambiguate 12-byte FullBox vs 8-byte bare record: in a bare 8-byte record,
            // byte 2 upper nibble is `bitDepth` (8, 10, or 12), whereas in a v1 FullBox
            // bytes 1..=3 are 24-bit `flags` (`0x000000`) and total length is 12 bytes.
            if raw.len() == VpcCFullBox::LEN && (raw[2] >> 4) == 0 {
                return Ok(VpcCFullBox::decode_from_slice(raw)?.record);
            }
        }
        Self::decode_from_slice(raw)
    }
}

impl WireDecode for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let profile = VpProfile::try_from_u8(reader.read_u8()?)?;
        let level = VpLevel::try_from_u8(reader.read_u8()?)?;
        let b2 = reader.read_u8()?;
        let bit_depth = VpBitDepth::try_from_u8(b2 >> 4)?;
        let chroma_subsampling = VpChromaSubsampling::try_from_bits((b2 >> 1) & 0x07)?;
        let video_full_range_flag = (b2 & 0x01) != 0;
        let cp_raw = reader.read_u8()?;
        let colour_primaries = if cp_raw == 0 {
            CicpColorPrimaries::Unspecified
        } else {
            CicpColorPrimaries::try_from_u8(cp_raw)?
        };
        let tc_raw = reader.read_u8()?;
        let transfer_characteristics = if tc_raw == 0 {
            CicpTransferCharacteristics::Unspecified
        } else {
            CicpTransferCharacteristics::try_from_u8(tc_raw)?
        };
        let matrix_coefficients = CicpMatrixCoefficients::try_from_u8(reader.read_u8()?)?;
        let init_data_size = reader.read_u16_be()?;
        if init_data_size != 0 {
            return Err(Vp8CodecError::NonEmptyVpccCodecInitData(init_data_size));
        }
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

impl WireEncode for VpCodecConfigurationRecord {
    type Error = Vp8CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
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

    fn encoded_size_hint(&self) -> usize {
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

/// 12-byte ISO-BMFF / Enhanced-FLV `vpcC` `FullBox` body (`version = 1` + 24-bit `flags` + [`VpCodecConfigurationRecord`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VpcCFullBox {
    pub flags: VpcCFlags,
    pub record: VpCodecConfigurationRecord,
}

impl VpcCFullBox {
    pub const LEN: usize = 4 + VpCodecConfigurationRecord::LEN;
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

impl WireDecode for VpcCFullBox {
    type Error = Vp8CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let version = reader.read_u8()?;
        if version != VPCC_FULLBOX_VERSION_1 {
            return Err(Vp8CodecError::UnsupportedVpccBoxVersion(version));
        }
        let flags = VpcCFlags(reader.read_u24_be()?);
        let record = VpCodecConfigurationRecord::decode(reader)?;
        Ok(Self { flags, record })
    }
}

impl WireEncode for VpcCFullBox {
    type Error = Vp8CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(VPCC_FULLBOX_VERSION_1);
        writer.write_u24_be(self.flags.get())?;
        self.record.encode(writer)
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}
