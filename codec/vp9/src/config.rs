//! `VPCodecConfigurationRecord` (`vpcC` v1) construction and RFC 6381 / W3C WebCodecs
//! `vp09.PP.LL.DD[.CC.cp.tc.mc.FF]` parameter string formatting & parsing.

use std::{fmt, str::FromStr};

pub use codec_vp8::vpcc::{
    VPCC_FULLBOX_VERSION_1, VpBitDepth, VpChromaSubsampling, VpCodecConfigurationRecord, VpLevel,
    VpProfile, VpcCFlags, VpcCFullBox,
};
use wire_codec::cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics};

use crate::{
    errors::{Vp9CodecError, Vp9CodecResult},
    header::{Vp9FrameHeader, Vp9IntraFrameInfo, Vp9Profile},
    superframe::split_superframe,
};

/// Default VP9 level (`L1_0` = `10`) when level is not explicitly signaled out-of-band.
pub const DEFAULT_VP9_LEVEL: VpLevel = VpLevel::L1_0;

/// Build a [`VpCodecConfigurationRecord`] from a VP9 [`Vp9Profile`] and [`Vp9IntraFrameInfo`].
pub fn vpcc_from_vp9_intra_info(
    profile: Vp9Profile,
    info: &Vp9IntraFrameInfo,
    level_override: Option<VpLevel>,
) -> VpCodecConfigurationRecord {
    let (cp, tc, mc) = info.color_config.color_space.to_cicp_triplet();
    let level =
        level_override.unwrap_or_else(|| estimate_vp9_level(info.width.get(), info.height.get()));
    VpCodecConfigurationRecord {
        profile: profile.into(),
        level,
        bit_depth: info.color_config.bit_depth,
        chroma_subsampling: info.color_config.vpcc_chroma_subsampling(),
        video_full_range_flag: info.color_config.color_range.is_full_range(),
        colour_primaries: cp,
        transfer_characteristics: tc,
        matrix_coefficients: mc,
    }
}

/// Inspect a VP9 sample (including Annex B superframes) and return the first sub-frame's [`Vp9FrameHeader`].
pub fn inspect_vp9_sample(raw: &[u8]) -> Vp9CodecResult<Vp9FrameHeader> {
    let subframes = split_superframe(tokio_util::bytes::Bytes::copy_from_slice(raw))?;
    Vp9FrameHeader::inspect(&subframes[0])
}

/// Estimate minimal WebM VP9 [`VpLevel`] from coded dimensions.
pub const fn estimate_vp9_level(width: u32, height: u32) -> VpLevel {
    let luma = (width as u64) * (height as u64);
    if luma <= 36_864 {
        VpLevel::L1_0
    } else if luma <= 73_728 {
        VpLevel::L1_1
    } else if luma <= 122_880 {
        VpLevel::L2_0
    } else if luma <= 245_760 {
        VpLevel::L2_1
    } else if luma <= 552_960 {
        VpLevel::L3_0
    } else if luma <= 983_040 {
        VpLevel::L3_1
    } else if luma <= 2_228_224 {
        VpLevel::L4_0
    } else if luma <= 8_912_896 {
        VpLevel::L5_0
    } else {
        VpLevel::L6_0
    }
}

/// Strongly-typed RFC 6381 / W3C WebCodecs `vp09.<params>` codec string parameters
/// (`PP.LL.DD[.CC[.cp[.tc[.mc[.FF]]]]]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp09CodecStringParams {
    pub profile: Vp9Profile,
    pub level: VpLevel,
    pub bit_depth: VpBitDepth,
    pub chroma_subsampling: VpChromaSubsampling,
    pub colour_primaries: CicpColorPrimaries,
    pub transfer_characteristics: CicpTransferCharacteristics,
    pub matrix_coefficients: CicpMatrixCoefficients,
    pub video_full_range_flag: bool,
}

impl Default for Vp09CodecStringParams {
    fn default() -> Self {
        Self {
            profile: Vp9Profile::Profile0,
            level: DEFAULT_VP9_LEVEL,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            colour_primaries: CicpColorPrimaries::Bt709,
            transfer_characteristics: CicpTransferCharacteristics::Bt709,
            matrix_coefficients: CicpMatrixCoefficients::Bt709,
            video_full_range_flag: false,
        }
    }
}

impl From<VpCodecConfigurationRecord> for Vp09CodecStringParams {
    fn from(rec: VpCodecConfigurationRecord) -> Self {
        Self {
            profile: Vp9Profile::from(rec.profile),
            level: if rec.level == VpLevel::Undefined {
                DEFAULT_VP9_LEVEL
            } else {
                rec.level
            },
            bit_depth: rec.bit_depth,
            chroma_subsampling: rec.chroma_subsampling,
            colour_primaries: rec.colour_primaries,
            transfer_characteristics: rec.transfer_characteristics,
            matrix_coefficients: rec.matrix_coefficients,
            video_full_range_flag: rec.video_full_range_flag,
        }
    }
}

impl From<&VpCodecConfigurationRecord> for Vp09CodecStringParams {
    #[inline]
    fn from(rec: &VpCodecConfigurationRecord) -> Self {
        Self::from(*rec)
    }
}

impl From<Vp09CodecStringParams> for VpCodecConfigurationRecord {
    fn from(p: Vp09CodecStringParams) -> Self {
        Self {
            profile: p.profile.into(),
            level: p.level,
            bit_depth: p.bit_depth,
            chroma_subsampling: p.chroma_subsampling,
            video_full_range_flag: p.video_full_range_flag,
            colour_primaries: p.colour_primaries,
            transfer_characteristics: p.transfer_characteristics,
            matrix_coefficients: p.matrix_coefficients,
        }
    }
}

impl From<&Vp09CodecStringParams> for VpCodecConfigurationRecord {
    #[inline]
    fn from(p: &Vp09CodecStringParams) -> Self {
        Self::from(*p)
    }
}

impl fmt::Display for Vp09CodecStringParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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

impl FromStr for Vp09CodecStringParams {
    type Err = Vp9CodecError;

    /// Parse the `<params>` suffix after `"vp09."` (`PP.LL.DD` minimum 3 fields, up to 8 fields).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let body = s.strip_prefix("vp09.").unwrap_or(s);
        let parts: Vec<&str> = body.split('.').collect();
        if parts.len() < 3 || parts.len() > 8 {
            return Err(Vp9CodecError::InvalidCodecString(s.to_owned()));
        }
        let parse_u8 = |idx: usize| -> Vp9CodecResult<u8> {
            parts[idx]
                .parse::<u8>()
                .map_err(|_| Vp9CodecError::InvalidCodecString(s.to_owned()))
        };

        let profile = Vp9Profile::try_from_u8(parse_u8(0)?)?;
        let level_raw = parse_u8(1)?;
        let level = if level_raw == 0 {
            DEFAULT_VP9_LEVEL
        } else {
            VpLevel::try_from_u8(level_raw)?
        };
        let bit_depth = VpBitDepth::try_from_u8(parse_u8(2)?)?;
        let chroma_subsampling = if parts.len() >= 4 {
            VpChromaSubsampling::try_from_bits(parse_u8(3)?)?
        } else {
            VpChromaSubsampling::Yuv420Vertical
        };
        let colour_primaries = if parts.len() >= 5 {
            CicpColorPrimaries::try_from_u8(parse_u8(4)?)?
        } else {
            CicpColorPrimaries::Bt709
        };
        let transfer_characteristics = if parts.len() >= 6 {
            CicpTransferCharacteristics::try_from_u8(parse_u8(5)?)?
        } else {
            CicpTransferCharacteristics::Bt709
        };
        let matrix_coefficients = if parts.len() >= 7 {
            CicpMatrixCoefficients::try_from_u8(parse_u8(6)?)?
        } else {
            CicpMatrixCoefficients::Bt709
        };
        let video_full_range_flag = if parts.len() >= 8 {
            match parse_u8(7)? {
                0 => false,
                1 => true,
                _ => return Err(Vp9CodecError::InvalidCodecString(s.to_owned())),
            }
        } else {
            false
        };

        Ok(Self {
            profile,
            level,
            bit_depth,
            chroma_subsampling,
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
            video_full_range_flag,
        })
    }
}
