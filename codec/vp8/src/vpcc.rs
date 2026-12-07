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
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::errors::{Vp8CodecError, Vp8CodecResult};

/// Canonical ISO-BMFF `VPCodecConfigurationBox` (`vpcC`) `FullBox` version (`1`).
pub const VPCC_FULLBOX_VERSION_1: u8 = 1;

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

/// 8-byte `VPCodecConfigurationRecord` (`vpcC` v1 payload body without the 4-byte `FullBox` header).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VpCodecConfigurationRecord {
    /// VPx profile (`0..=3`; always `0` for standard 8-bit 4:2:0 VP8).
    pub profile: u8,
    /// VPx level (`0` = undefined for VP8; e.g. `10`, `20`, `31`, `41` for VP9).
    pub level: u8,
    pub bit_depth: VpBitDepth,
    pub chroma_subsampling: VpChromaSubsampling,
    pub video_full_range_flag: bool,
    /// ISO/IEC 23091-2 CICP colour primaries (`2` = unspecified, `1` = BT.709).
    pub colour_primaries: u8,
    /// ISO/IEC 23091-2 CICP transfer characteristics (`2` = unspecified).
    pub transfer_characteristics: u8,
    /// ISO/IEC 23091-2 CICP matrix coefficients (`2` = unspecified).
    pub matrix_coefficients: u8,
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
            profile: 0,
            level: 0,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            video_full_range_flag: false,
            colour_primaries: 2,
            transfer_characteristics: 2,
            matrix_coefficients: 2,
        }
    }

    pub fn validate(&self) -> Vp8CodecResult<()> {
        if self.profile > 3 {
            return Err(Vp8CodecError::InvalidVpccProfile(self.profile));
        }
        Ok(())
    }

    /// Convert into a 12-byte `FullBox` (`version = 1, flags = 0` + 8-byte record) as emitted by
    /// FFmpeg / OBS Enhanced RTMP `SequenceStart` and ISO-BMFF `vpcC` boxes.
    #[inline]
    pub const fn into_full_box(self) -> VpcCFullBox {
        VpcCFullBox {
            flags: 0,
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
        let profile = reader.read_u8()?;
        if profile > 3 {
            return Err(Vp8CodecError::InvalidVpccProfile(profile));
        }
        let level = reader.read_u8()?;
        let b2 = reader.read_u8()?;
        let bit_depth = VpBitDepth::try_from_u8(b2 >> 4)?;
        let chroma_subsampling = VpChromaSubsampling::try_from_bits((b2 >> 1) & 0x07)?;
        let video_full_range_flag = (b2 & 0x01) != 0;
        let colour_primaries = reader.read_u8()?;
        let transfer_characteristics = reader.read_u8()?;
        let matrix_coefficients = reader.read_u8()?;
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
        self.validate()?;
        writer.write_u8(self.profile);
        writer.write_u8(self.level);
        let b2 = (self.bit_depth.as_u8() << 4)
            | (self.chroma_subsampling.as_u8() << 1)
            | u8::from(self.video_full_range_flag);
        writer.write_u8(b2);
        writer.write_u8(self.colour_primaries);
        writer.write_u8(self.transfer_characteristics);
        writer.write_u8(self.matrix_coefficients);
        writer.write_u16_be(0);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

/// 12-byte ISO-BMFF / Enhanced-FLV `vpcC` `FullBox` body (`version = 1` + 24-bit `flags` + [`VpCodecConfigurationRecord`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VpcCFullBox {
    pub flags: u32,
    pub record: VpCodecConfigurationRecord,
}

impl VpcCFullBox {
    pub const LEN: usize = 4 + VpCodecConfigurationRecord::LEN;
}

impl WireDecode for VpcCFullBox {
    type Error = Vp8CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let version = reader.read_u8()?;
        if version != VPCC_FULLBOX_VERSION_1 {
            return Err(Vp8CodecError::UnsupportedVpccBoxVersion(version));
        }
        let flags = reader.read_u24_be()?;
        let record = VpCodecConfigurationRecord::decode(reader)?;
        Ok(Self { flags, record })
    }
}

impl WireEncode for VpcCFullBox {
    type Error = Vp8CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(VPCC_FULLBOX_VERSION_1);
        writer.write_u24_be(self.flags & 0x00FF_FFFF)?;
        self.record.encode(writer)
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}
