//! `VPCodecConfigurationRecord` (`vpcC` v1) construction and RFC 6381 / W3C WebCodecs
//! `vp09.PP.LL.DD[.CC.cp.tc.mc.FF]` parameter string formatting & parsing.

use std::{fmt, str::FromStr};

use tokio_util::bytes::Bytes;

pub use codec_vp8::vpcc::{
    VPCC_FULLBOX_VERSION_1, VpBitDepth, VpChromaSubsampling, VpCodec, VpCodecConfigurationRecord,
    VpLevel, VpProfile, VpcCFlags, VpcCFullBox,
};
use wire_codec::cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics};
use wire_codec::{
    DelimitedFields, StructSchema, TextCursor, TextFieldError, TextInspect, WireDecode, WireSchema,
};

use crate::{
    errors::{Vp9CodecError, Vp9CodecResult},
    header::{Vp9Frame, Vp9FrameHeader, Vp9IntraFrameInfo, Vp9Profile},
    superframe::split_superframe,
};

/// Default VP9 level (`L1_0` = `10`) when level is not explicitly signaled out-of-band.
pub const DEFAULT_VP9_LEVEL: VpLevel = VpLevel::L1_0;

/// Build a [`VpCodecConfigurationRecord`] from a VP9 [`Vp9Profile`] and [`Vp9IntraFrameInfo`].
pub fn vpcc_from_vp9_intra_info(
    profile: Vp9Profile,
    info: &Vp9IntraFrameInfo,
    level_override: Option<VpLevel>,
) -> Vp9CodecResult<VpCodecConfigurationRecord> {
    info.color_config.validate_for(profile)?;
    let (cp, tc, mc) = info.color_config.color_space.to_cicp_triplet();
    let level =
        level_override.unwrap_or_else(|| estimate_vp9_level(info.width.get(), info.height.get()));
    let record = VpCodecConfigurationRecord {
        profile: profile.into(),
        level,
        bit_depth: info.color_config.bit_depth,
        chroma_subsampling: info.color_config.vpcc_chroma_subsampling()?,
        video_full_range_flag: info.color_config.color_range.is_full_range(),
        colour_primaries: cp,
        transfer_characteristics: tc,
        matrix_coefficients: mc,
    };
    record.validate_for(VpCodec::Vp9)?;
    Ok(record)
}

/// Validate every uncompressed header in a VP9 sample, returning the first
/// for frame classification. A bad indexed frame retains its position.
pub fn inspect_vp9_sample(raw: &Bytes) -> Vp9CodecResult<Vp9FrameHeader> {
    visit_vp9_sample(raw, |_, _| {})
}

/// Visit every proven subframe extent, including those after a damaged
/// header. The remaining suffix, if present, is the superframe index.
pub fn visit_vp9_sample(
    raw: &Bytes,
    mut visit: impl FnMut(usize, std::ops::Range<usize>),
) -> Vp9CodecResult<Vp9FrameHeader> {
    let subframes = split_superframe(raw.clone())?;
    let mut offset = 0;
    for (index, frame) in subframes.iter().enumerate() {
        visit(index, offset..offset + frame.len());
        offset += frame.len();
    }
    let mut headers = subframes.iter().enumerate().map(|(index, frame)| {
        Vp9Frame::decode_exact(frame.clone())
            .map(|frame| frame.header)
            .map_err(|source| {
                if frame.len() == raw.len() {
                    source
                } else {
                    Vp9CodecError::FrameHeader {
                        index,
                        source: Box::new(source),
                    }
                }
            })
    });
    let first = headers.next().ok_or(Vp9CodecError::EmptyFrame)??;
    for header in headers {
        header?;
    }
    Ok(first)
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

/// VP9 codec parameter string (`vp09.PP.LL.DD[.CC[.cp[.tc[.mc[.FF]]]]]`) defined by VP-ISOBMFF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(
    name = "vp09_codec_string",
    spec = media_standards::VP_ISOBMFF,
    reference(spec = media_standards::RFC6381, role = informative)
)]
#[wire_transient(
    prefix,
    doc = "Optional leading 'vp09' ISO-BMFF sample-entry four-character code."
)]
#[wire_transient(
    separator,
    doc = "Literal '.' delimiter separating decimal codec parameter components."
)]
#[wire_transient(
    extra,
    local,
    doc = "Unexpected trailing tokens beyond the optional videoFullRangeFlag parameter."
)]
pub struct Vp09CodecStringParams {
    /// Two-digit decimal VP9 coding profile (00..=03).
    #[wire(
        values = Vp9Profile,
        note = "Must be consistent with bit_depth and chroma_subsampling."
    )]
    pub profile: Vp9Profile,
    /// Two-digit decimal VP9 level code (10..=62, 00 normalized to default level 1.0, or 255).
    pub level: VpLevel,
    /// Two-digit decimal sample bit depth (08, 10, or 12).
    #[wire(unit = "bits", values = VpBitDepth)]
    pub bit_depth: VpBitDepth,
    /// Two-digit decimal chroma subsampling code (00..=03; defaults to 00 = 4:2:0 vertical when omitted).
    #[wire(values = VpChromaSubsampling)]
    pub chroma_subsampling: VpChromaSubsampling,
    /// Two-digit decimal CICP colour primaries code point (defaults to 01 = BT.709 when omitted).
    #[wire(reference(spec = media_standards::H273_V4, clause = "8.1", role = value_table))]
    pub colour_primaries: CicpColorPrimaries,
    /// Two-digit decimal CICP transfer characteristics code point (defaults to 01 = BT.709 when omitted).
    #[wire(reference(spec = media_standards::H273_V4, clause = "8.2", role = value_table))]
    pub transfer_characteristics: CicpTransferCharacteristics,
    /// Two-digit decimal CICP matrix coefficients code point (defaults to 01 = BT.709 when omitted).
    #[wire(
        reference(spec = media_standards::H273_V4, clause = "8.3", role = value_table),
        note = "Identity matrix (00) requires 4:4:4 chroma subsampling (03)."
    )]
    pub matrix_coefficients: CicpMatrixCoefficients,
    /// Two-digit decimal range flag (00 = studio swing, 01 = full range; defaults to 00 when omitted).
    #[wire(note = "Must be 00 (studio swing) or 01 (full range).")]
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

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl TextInspect for Vp09CodecStringParams {
    type Error = Vp9CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let root = c.root_str();
        let input = c.remaining_str();
        let mut parts = DelimitedFields::new(input, '.', f.separator);
        if input.starts_with("vp09.") {
            let prefix = parts.required(c);
            c.record_str(f.prefix, prefix);
        }
        let profile = parts.required(c);
        let profile = c.map_decimal_byte(f.profile, profile, Vp9Profile::try_from_u8)?;
        let level = parts.required(c);
        let level = c.map_decimal_byte(f.level, level, |v| {
            if v == 0 {
                Ok(DEFAULT_VP9_LEVEL)
            } else {
                VpLevel::try_from_u8(v).map_err(Vp9CodecError::from)
            }
        })?;
        let depth = parts.required(c);
        let bit_depth = c.decimal_byte::<_, Self::Error>(f.bit_depth, depth)?;
        let mut out = Self {
            profile,
            level,
            bit_depth,
            ..Self::default()
        };
        if let Some(token) = parts.next(c) {
            out.chroma_subsampling =
                c.decimal_byte::<_, Self::Error>(f.chroma_subsampling, token)?;
        }
        if let Some(token) = parts.next(c) {
            out.colour_primaries = c.decimal_byte::<_, Self::Error>(f.colour_primaries, token)?;
        }
        if let Some(token) = parts.next(c) {
            out.transfer_characteristics =
                c.decimal_byte::<_, Self::Error>(f.transfer_characteristics, token)?;
        }
        if let Some(token) = parts.next(c) {
            out.matrix_coefficients =
                c.decimal_byte::<_, Self::Error>(f.matrix_coefficients, token)?;
        }
        if let Some(token) = parts.next(c) {
            let field = f.video_full_range_flag;
            out.video_full_range_flag = c.map_decimal_byte(field, token, |v| match v {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(TextFieldError::invalid(field, root, token)),
            })?;
        }
        parts.finish(c, f.extra)?;
        VpCodecConfigurationRecord::from(out).validate_for(VpCodec::Vp9)?;
        Ok(out)
    }
}
