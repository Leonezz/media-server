//! `VPCodecConfigurationRecord` (`vpcC` v1) construction and RFC 6381 / W3C WebCodecs
//! `vp09.PP.LL.DD[.CC.cp.tc.mc.FF]` parameter string formatting & parsing.

use std::{fmt, str::FromStr};

use bytes::Bytes;

pub use codec_vp8::vpcc::{
    VPCC_FULLBOX_VERSION_1, VpBitDepth, VpChromaSubsampling, VpCodec, VpCodecConfigurationRecord,
    VpLevel, VpLevelPolicy, VpProfile, VpcCFlags, VpcCFullBox,
};
use wire_codec::cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics};
use wire_codec::{
    DelimitedFields, FieldSpec, InspectLabel, StructSchema, TextCursor, TextFieldError,
    TextInspect, TextInspectWith, WireDecode, WireSchema,
};

use crate::{
    errors::{Vp9CodecError, Vp9CodecResult},
    header::{Vp9Frame, Vp9FrameHeader, Vp9IntraFrameInfo, Vp9Profile},
    superframe::split_superframe,
};

/// Build a [`VpCodecConfigurationRecord`] from a VP9 [`Vp9Profile`] and [`Vp9IntraFrameInfo`].
pub fn vpcc_from_vp9_intra_info(
    profile: Vp9Profile,
    info: &Vp9IntraFrameInfo,
    level_override: Option<VpLevel>,
) -> Vp9CodecResult<VpCodecConfigurationRecord> {
    info.color_config.validate_for(profile)?;
    let (cp, tc, mc) = info.color_config.color_space.to_cicp_triplet();
    let level = level_override
        .unwrap_or_else(|| VpLevel::estimate_for_picture(info.width.get(), info.height.get()));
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

impl Vp9FrameHeader {
    /// Compare only properties signalled by this header. A redisplay still
    /// carries a profile, but does not repeat depth or sampling information.
    pub fn validate_vpcc(&self, record: &VpCodecConfigurationRecord) -> Vp9CodecResult<()> {
        if self.profile.as_u8() != record.profile.as_u8() {
            return Err(Vp9CodecError::ConfigurationMismatch {
                field: "profile",
                actual: self.profile.as_u8(),
                expected: record.profile.as_u8(),
            });
        }
        if let Some(info) = self.intra_info() {
            let color = info.color_config;
            if color.bit_depth != record.bit_depth {
                return Err(Vp9CodecError::ConfigurationMismatch {
                    field: "bitDepth",
                    actual: color.bit_depth.as_u8(),
                    expected: record.bit_depth.as_u8(),
                });
            }
            if !color.matches_vpcc_sampling(record.chroma_subsampling) {
                return Err(Vp9CodecError::ConfigurationMismatch {
                    field: "chromaSubsampling",
                    actual: color.vpcc_chroma_subsampling()?.as_u8(),
                    expected: record.chroma_subsampling.as_u8(),
                });
            }
        }
        Ok(())
    }
}

/// Validate every uncompressed header in a VP9 sample, returning the first
/// for frame classification. A bad indexed frame retains its position.
pub fn inspect_vp9_sample(raw: &Bytes) -> Vp9CodecResult<Vp9FrameHeader> {
    visit_vp9_sample(raw, |_, _| {}, |_, _| Ok(()))
}

/// Visit every proven subframe extent, including those after a damaged
/// header. The remaining suffix, if present, is the superframe index.
/// Then run the caller's contextual checks in decoding order. Neither
/// syntax nor check failures retract already published ranges.
pub fn visit_vp9_sample(
    raw: &Bytes,
    mut visit: impl FnMut(usize, std::ops::Range<usize>),
    mut check: impl FnMut(usize, &Vp9FrameHeader) -> Vp9CodecResult<()>,
) -> Vp9CodecResult<Vp9FrameHeader> {
    let subframes = split_superframe(raw.clone())?;
    let mut offset = 0;
    for (index, frame) in subframes.iter().enumerate() {
        visit(index, offset..offset + frame.len());
        offset += frame.len();
    }
    let mut headers = subframes.iter().enumerate().map(|(index, frame)| {
        Vp9Frame::decode_exact(frame.clone())
            .and_then(|frame| {
                check(index, &frame.header)?;
                Ok(frame.header)
            })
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

/// VP9 codec parameter string (`vp09.PP.LL.DD[.CC.cp.tc.mc.FF]`) defined by VP-ISOBMFF.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(
    name = "vp09_codec_string",
    spec = media_standards::VP_ISOBMFF_1_1,
    reference(spec = media_standards::RFC6381, role = informative)
)]
#[wire_transient(
    prefix,
    doc = "Leading VP9 sample-entry code in a complete codec string."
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
    /// Two-digit decimal VP9 level code from the VP codec level table.
    #[wire(
        reference(spec = media_standards::VP_ISOBMFF_1_0, role = value_table),
        note = "00 denotes Undefined only in the v1.0 binding."
    )]
    pub level: VpLevel,
    /// Two-digit decimal sample bit depth (08, 10, or 12).
    #[wire(unit = "bits", values = VpBitDepth)]
    pub bit_depth: VpBitDepth,
    /// Two-digit decimal chroma subsampling code (00..=03; defaults to 01 = 4:2:0 colocated when omitted).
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

impl From<VpCodecConfigurationRecord> for Vp09CodecStringParams {
    fn from(rec: VpCodecConfigurationRecord) -> Self {
        Self {
            profile: Vp9Profile::from(rec.profile),
            level: rec.level,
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
        VpCodecConfigurationRecord::from(self).fmt(f)
    }
}

impl FromStr for Vp09CodecStringParams {
    type Err = Vp9CodecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

fn decimal_pair<'a, T>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    token: &'a str,
) -> Vp9CodecResult<T>
where
    T: TryFrom<u8> + InspectLabel,
    Vp9CodecError: From<T::Error>,
{
    let root = c.root_str();
    c.map_decimal_byte(field, token, |v| {
        if token.len() != 2 {
            return Err(TextFieldError::invalid(field, root, token).into());
        }
        Ok(T::try_from(v)?)
    })
}

impl TextInspect for Vp09CodecStringParams {
    type Error = Vp9CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_text_with(c, VpLevelPolicy::StrictV1_1)
    }
}

impl TextInspectWith<VpLevelPolicy> for Vp09CodecStringParams {
    type Error = Vp9CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text_with<'a, C: TextCursor<'a>>(
        c: &mut C,
        policy: VpLevelPolicy,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let root = c.root_str();
        let input = c.remaining_str();
        let mut parts = DelimitedFields::new(input, '.', f.separator);
        if input.starts_with("vp09.") {
            let prefix = parts.required(c);
            c.record_str(f.prefix, prefix);
        }
        let profile = parts.required(c);
        let profile: Vp9Profile = decimal_pair(c, f.profile, profile)?;
        let level = parts.required(c);
        let level = c.map_decimal_byte(f.level, level, |v| {
            if level.len() != 2 {
                return Err(Vp9CodecError::from(TextFieldError::invalid(
                    f.level, root, level,
                )));
            }
            policy.parse(v).map_err(Vp9CodecError::from)
        })?;
        let depth = parts.required(c);
        let bit_depth = decimal_pair(c, f.bit_depth, depth)?;
        let mut out = Self::from(VpCodecConfigurationRecord::from_codec_fields(
            profile.into(),
            level,
            bit_depth,
        ));
        if let Some(token) = parts.next(c) {
            out.chroma_subsampling = decimal_pair(c, f.chroma_subsampling, token)?;
            let token = parts.required(c);
            out.colour_primaries = decimal_pair(c, f.colour_primaries, token)?;
            let token = parts.required(c);
            out.transfer_characteristics = decimal_pair(c, f.transfer_characteristics, token)?;
            let token = parts.required(c);
            out.matrix_coefficients = decimal_pair(c, f.matrix_coefficients, token)?;
            let token = parts.required(c);
            let field = f.video_full_range_flag;
            out.video_full_range_flag =
                c.map_decimal_byte(field, token, |v| match (token.len(), v) {
                    (2, 0) => Ok(false),
                    (2, 1) => Ok(true),
                    _ => Err(TextFieldError::invalid(field, root, token)),
                })?;
        }
        parts.finish(c, f.extra)?;
        VpCodecConfigurationRecord::from(out).validate_for(VpCodec::Vp9)?;
        Ok(out)
    }
}
