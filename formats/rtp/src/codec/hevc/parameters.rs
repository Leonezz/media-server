//! RFC 7798 §7.1 HEVC SDP `a=fmtp` Media Type Parameters (`profile-space`, `profile-id`,
//! `tier-flag`, `level-id`, `sprop-vps`, `sprop-sps`, `sprop-pps`).

use std::{fmt, str::FromStr};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use codec_common::video::HevcVideoConfig;
use codec_hevc::{
    nalu::HevcNaluType,
    params::{HevcPps, HevcSps, HevcVps},
    ptl::{HevcLevel, HevcProfileIdc, HevcProfileSpace, HevcTier},
};
use sdp_formats::attributes::extension::SdpExtensionInspector;
use tokio_util::bytes::Bytes;
use wire_codec::{
    DelimitedFields, InspectTextReader, StructSchema, TextCursor, TextFieldError, TextInspect,
    WireInspect, WireSchema,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame, reason};

use crate::{codec::fmtp, errors::RtpError};

/// Normative RFC 7798 §7.1 HEVC SDP `a=fmtp` parameter set.
#[derive(Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hevc_fmtp")]
#[wire_transient(vps_separator)]
#[wire_transient(sps_separator)]
#[wire_transient(pps_separator)]
#[wire_transient(list_padding)]
pub struct RtpHevcFmtp {
    #[wire(rename = "profile-space")]
    pub profile_space: Option<HevcProfileSpace>,
    #[wire(rename = "profile-id")]
    pub profile_id: Option<HevcProfileIdc>,
    #[wire(rename = "tier-flag")]
    pub tier_flag: Option<HevcTier>,
    #[wire(rename = "level-id")]
    pub level_id: Option<HevcLevel>,
    #[wire(rename = "sprop-vps")]
    pub sprop_vps: Vec<Bytes>,
    #[wire(rename = "sprop-sps")]
    pub sprop_sps: Vec<Bytes>,
    #[wire(rename = "sprop-pps")]
    pub sprop_pps: Vec<Bytes>,
}

impl fmt::Debug for RtpHevcFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtpHevcFmtp")
            .field("profile_space", &self.profile_space)
            .field("profile_id", &self.profile_id)
            .field("tier_flag", &self.tier_flag)
            .field("level_id", &self.level_id)
            .field("vps_count", &self.sprop_vps.len())
            .field("sps_count", &self.sprop_sps.len())
            .field("pps_count", &self.sprop_pps.len())
            .finish()
    }
}

impl RtpHevcFmtp {
    pub const fn new() -> Self {
        Self {
            profile_space: None,
            profile_id: None,
            tier_flag: None,
            level_id: None,
            sprop_vps: Vec::new(),
            sprop_sps: Vec::new(),
            sprop_pps: Vec::new(),
        }
    }

    /// Synthesize an [`HevcVideoConfig`] (with parsed `VPS`/`SPS`/`PPS` and `hvcC`) when `sprop-sps` is present.
    pub fn to_video_config(&self) -> Result<Option<HevcVideoConfig>, RtpError> {
        HevcVideoConfig::from_parameter_sets(&self.sprop_vps, &self.sprop_sps, &self.sprop_pps).ctx(
            RtpError::HevcFmtpError,
            |e| {
                frame!(
                    "rtp.hevc_config",
                    vps_count = self.sprop_vps.len(),
                    sps_count = self.sprop_sps.len(),
                    pps_count = self.sprop_pps.len()
                )
                .with_reason(e.diagnostic())
            },
        )
    }
}

impl From<&HevcVideoConfig> for RtpHevcFmtp {
    fn from(cfg: &HevcVideoConfig) -> Self {
        if let Some(hvcc) = cfg.to_or_get_hvcc() {
            let ptl = &hvcc.profile_tier_level;
            let collect_type = |t: HevcNaluType| -> Vec<Bytes> {
                hvcc.arrays
                    .iter()
                    .filter(|a| a.nal_unit_type == t)
                    .flat_map(|a| a.nalus.iter().cloned())
                    .collect()
            };
            Self {
                profile_space: (ptl.general_profile_space != HevcProfileSpace::General)
                    .then_some(ptl.general_profile_space),
                profile_id: Some(ptl.general_profile_idc),
                tier_flag: Some(ptl.general_tier_flag),
                level_id: Some(ptl.general_level_idc),
                sprop_vps: collect_type(HevcNaluType::VpsNut),
                sprop_sps: collect_type(HevcNaluType::SpsNut),
                sprop_pps: collect_type(HevcNaluType::PpsNut),
            }
        } else {
            Self::new()
        }
    }
}

impl From<HevcVideoConfig> for RtpHevcFmtp {
    #[inline]
    fn from(cfg: HevcVideoConfig) -> Self {
        Self::from(&cfg)
    }
}

fn parameter_list<
    'a,
    C: TextCursor<'a>,
    T: WireInspect<Error = codec_hevc::errors::HevcCodecError>,
>(
    c: &mut C,
    value: &'a str,
    field: wire_codec::FieldSpec,
    separator: wire_codec::FieldSpec,
    attachment: &'static str,
) -> Result<Vec<Bytes>, RtpError> {
    let mut entries = DelimitedFields::new(value, ',', separator);
    let mut out = Vec::new();
    let root = c.root_str();
    while let Some(entry) = entries.next(c) {
        let index = out.len();
        let body = entry.trim_start();
        if entry.len() != body.len() {
            c.record_str(
                RtpHevcFmtp::F.list_padding,
                &entry[..entry.len() - body.len()],
            );
        }
        let token = body.trim_end();
        let raw = c.try_map_str_indexed(field, index as u32, token, |s| {
            let context = || {
                let mut frame = frame!(
                    "rtp.hevc_parameter",
                    field = field.descriptor().name,
                    index,
                    encoded_bytes = s.len()
                );
                if let Some(range) = wire_codec::subslice_byte_range(root.as_bytes(), s.as_bytes())
                {
                    frame = frame.field("byte_offset", range.start);
                }
                frame
            };
            super::check_nalu_count(index + 1).ctx(RtpError::HevcFmtpError, |e| {
                context().with_reason(e.diagnostic())
            })?;
            if s.is_empty() {
                return Err(TextFieldError::invalid(field, root, s))
                    .ctx(RtpError::HevcFmtpError, |e| {
                        context().with_reason(e.diagnostic())
                    });
            }
            BASE64
                .decode(s)
                .map(Bytes::from)
                .ctx(RtpError::HevcFmtpError, |_| {
                    context().with_reason(reason!("rtp.invalid_base64"))
                })
        })?;
        // The SDP envelope owns the base64 syntax. The decoded RBSP remains
        // available for inspection even when decoder setup would reject it.
        if C::TRACING {
            c.attach_decoded_to_last(attachment, raw.clone(), T::inspect_bytes(raw.clone()).tree);
        }
        out.push(raw);
        if token.len() != body.len() {
            c.record_str(RtpHevcFmtp::F.list_padding, &body[token.len()..]);
        }
    }
    Ok(out)
}

fn encode_b64_nalus(nalus: &[Bytes]) -> String {
    nalus
        .iter()
        .map(|b| BASE64.encode(b))
        .collect::<Vec<_>>()
        .join(",")
}

impl TextInspect for RtpHevcFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut out = Self::new();
        fmtp::decode(c, RtpError::HevcFmtpError, |c, p| {
            if p.is("profile-space") {
                out.profile_space =
                    Some(p.number(c, f.profile_space, HevcProfileSpace::try_from_u8)?);
            } else if p.is("profile-id") {
                out.profile_id = Some(p.number(c, f.profile_id, HevcProfileIdc::try_from_u8)?);
            } else if p.is("tier-flag") {
                out.tier_flag = Some(p.flag(c, f.tier_flag, |b| {
                    Ok::<_, RtpError>(HevcTier::from_bool(b))
                })?);
            } else if p.is("level-id") {
                out.level_id =
                    Some(p.number(c, f.level_id, |n| Ok::<_, RtpError>(HevcLevel::new(n)))?);
            } else if p.is("sprop-vps") {
                out.sprop_vps = parameter_list::<_, HevcVps>(
                    c,
                    p.value(),
                    f.sprop_vps,
                    f.vps_separator,
                    "base64_hevc_vps",
                )?;
            } else if p.is("sprop-sps") {
                out.sprop_sps = parameter_list::<_, HevcSps>(
                    c,
                    p.value(),
                    f.sprop_sps,
                    f.sps_separator,
                    "base64_hevc_sps",
                )?;
            } else if p.is("sprop-pps") {
                out.sprop_pps = parameter_list::<_, HevcPps>(
                    c,
                    p.value(),
                    f.sprop_pps,
                    f.pps_separator,
                    "base64_hevc_pps",
                )?;
            } else {
                p.unknown(c);
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// Pluggable [`SdpExtensionInspector`] expanding `a=fmtp:<pt> ...` lines for `H265` / `HEVC` tracks
/// and attaching Base64-decoded VPS, SPS and PPS bit-level syntax trees.
#[derive(Debug, Default, Clone, Copy)]
pub struct HevcFmtpSdpInspector;

impl SdpExtensionInspector for HevcFmtpSdpInspector {
    fn inspect_fmtp_params<'a>(
        &self,
        _fmt: u8,
        encoding_name: Option<&str>,
        params: &'a str,
        c: &mut InspectTextReader<'a>,
    ) -> bool {
        if encoding_name
            .is_some_and(|enc| enc.eq_ignore_ascii_case("H265") || enc.eq_ignore_ascii_case("HEVC"))
        {
            // The cursor keeps the failed field and its diagnostic on error.
            let _ = c.scope_str(RtpHevcFmtp::SCHEMA.root, params, RtpHevcFmtp::decode_text);
            return true;
        }
        false
    }
}

impl FromStr for RtpHevcFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RtpHevcFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::with_capacity(7);
        if let Some(ps) = self.profile_space {
            parts.push(format!("profile-space={}", ps.as_u8()));
        }
        if let Some(pid) = self.profile_id {
            parts.push(format!("profile-id={}", pid.as_u8()));
        }
        if let Some(tier) = self.tier_flag {
            parts.push(format!("tier-flag={}", u8::from(tier.is_high())));
        }
        if let Some(lid) = self.level_id {
            parts.push(format!("level-id={}", lid.get()));
        }
        if !self.sprop_vps.is_empty() {
            parts.push(format!("sprop-vps={}", encode_b64_nalus(&self.sprop_vps)));
        }
        if !self.sprop_sps.is_empty() {
            parts.push(format!("sprop-sps={}", encode_b64_nalus(&self.sprop_sps)));
        }
        if !self.sprop_pps.is_empty() {
            parts.push(format!("sprop-pps={}", encode_b64_nalus(&self.sprop_pps)));
        }
        f.write_str(&parts.join("; "))
    }
}
