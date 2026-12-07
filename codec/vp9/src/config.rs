//! `VPCodecConfigurationRecord` (`vpcC` v1) construction and RFC 6381 / W3C WebCodecs
//! `vp09.PP.LL.DD[.CC.cp.tc.mc.FF]` parameter string formatting & parsing.

use std::{fmt, str::FromStr};

pub use codec_vp8::vpcc::{
    VPCC_FULLBOX_VERSION_1, VpBitDepth, VpChromaSubsampling, VpCodecConfigurationRecord,
    VpcCFullBox,
};

use crate::{
    errors::{Vp9CodecError, Vp9CodecResult},
    header::{Vp9FrameHeader, Vp9IntraFrameInfo, Vp9Profile},
    superframe::split_superframe,
};

/// Default VP9 level (`10` = Level 1.0) when level is not explicitly signaled out-of-band.
pub const DEFAULT_VP9_LEVEL: u8 = 10;

/// Build a [`VpCodecConfigurationRecord`] from a VP9 [`Vp9Profile`] and [`Vp9IntraFrameInfo`].
pub fn vpcc_from_vp9_intra_info(
    profile: Vp9Profile,
    info: &Vp9IntraFrameInfo,
    level_override: Option<u8>,
) -> VpCodecConfigurationRecord {
    let (cp, tc, mc) = info.color_config.color_space.to_cicp_triplet();
    let level =
        level_override.unwrap_or_else(|| estimate_vp9_level(info.width.get(), info.height.get()));
    VpCodecConfigurationRecord {
        profile: profile.as_u8(),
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

/// Estimate minimal WebM VP9 level (`10`, `11`, `20`, `21`, `30`, `31`, `40`, `41`, `50`, `51`, `60`) from coded dimensions.
pub const fn estimate_vp9_level(width: u32, height: u32) -> u8 {
    let luma = (width as u64) * (height as u64);
    if luma <= 36_864 {
        10
    } else if luma <= 73_728 {
        11
    } else if luma <= 122_880 {
        20
    } else if luma <= 245_760 {
        21
    } else if luma <= 552_960 {
        30
    } else if luma <= 983_040 {
        31
    } else if luma <= 2_228_224 {
        40
    } else if luma <= 8_912_896 {
        50
    } else {
        60
    }
}

/// Strongly-typed RFC 6381 / W3C WebCodecs `vp09.<params>` codec string parameters
/// (`PP.LL.DD[.CC[.cp[.tc[.mc[.FF]]]]]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Vp09CodecStringParams {
    pub profile: Vp9Profile,
    pub level: u8,
    pub bit_depth: VpBitDepth,
    pub chroma_subsampling: VpChromaSubsampling,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub video_full_range_flag: bool,
}

impl Default for Vp09CodecStringParams {
    fn default() -> Self {
        Self::from(VpCodecConfigurationRecord {
            profile: 0,
            level: DEFAULT_VP9_LEVEL,
            bit_depth: VpBitDepth::Bit8,
            chroma_subsampling: VpChromaSubsampling::Yuv420Vertical,
            video_full_range_flag: false,
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coefficients: 1,
        })
    }
}

impl From<VpCodecConfigurationRecord> for Vp09CodecStringParams {
    fn from(rec: VpCodecConfigurationRecord) -> Self {
        Self {
            profile: Vp9Profile::try_from_u8(rec.profile).unwrap_or(Vp9Profile::Profile0),
            level: if rec.level == 0 {
                DEFAULT_VP9_LEVEL
            } else {
                rec.level
            },
            bit_depth: rec.bit_depth,
            chroma_subsampling: rec.chroma_subsampling,
            colour_primaries: if rec.colour_primaries == 0 {
                2
            } else {
                rec.colour_primaries
            },
            transfer_characteristics: if rec.transfer_characteristics == 0 {
                2
            } else {
                rec.transfer_characteristics
            },
            matrix_coefficients: rec.matrix_coefficients,
            video_full_range_flag: rec.video_full_range_flag,
        }
    }
}

impl From<Vp09CodecStringParams> for VpCodecConfigurationRecord {
    fn from(p: Vp09CodecStringParams) -> Self {
        Self {
            profile: p.profile.as_u8(),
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

impl fmt::Display for Vp09CodecStringParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02}.{:02}.{:02}.{:02}.{:02}.{:02}.{:02}.{:02}",
            self.profile.as_u8(),
            self.level,
            self.bit_depth.as_u8(),
            self.chroma_subsampling.as_u8(),
            self.colour_primaries,
            self.transfer_characteristics,
            self.matrix_coefficients,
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
        let level = parse_u8(1)?;
        let bit_depth = VpBitDepth::try_from_u8(parse_u8(2)?)?;
        let chroma_subsampling = if parts.len() >= 4 {
            VpChromaSubsampling::try_from_bits(parse_u8(3)?)?
        } else {
            VpChromaSubsampling::Yuv420Vertical
        };
        let colour_primaries = if parts.len() >= 5 { parse_u8(4)? } else { 1 };
        let transfer_characteristics = if parts.len() >= 6 { parse_u8(5)? } else { 1 };
        let matrix_coefficients = if parts.len() >= 7 { parse_u8(6)? } else { 1 };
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
