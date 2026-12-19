//! RFC 7798 §7.1 HEVC SDP `a=fmtp` Media Type Parameters (`profile-space`, `profile-id`,
//! `tier-flag`, `level-id`, `sprop-vps`, `sprop-sps`, `sprop-pps`).

use std::{fmt, str::FromStr};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use codec_common::video::HevcVideoConfig;
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
    ptl::{HevcLevel, HevcProfileIdc, HevcProfileSpace, HevcTier},
};
use sdp_formats::attributes::extension::SdpExtensionInspector;
use tokio_util::bytes::Bytes;
use wire_codec::{
    InspectTextReader, StructSchema, TextCursor, TextInspect, WireDecode, WireInspect, WireSchema,
};

use crate::errors::RtpError;

/// Normative RFC 7798 §7.1 HEVC SDP `a=fmtp` parameter set.
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hevc_fmtp")]
#[wire_transient(unknown_param)]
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
        let Some(first_sps_raw) = self.sprop_sps.first() else {
            return Ok(None);
        };
        let sps_nalu = HevcNalUnit::decode_exact(first_sps_raw.clone())
            .map_err(|e| RtpError::HevcFmtpError(format!("invalid sprop-sps nalu: {e}")))?;
        let sps = HevcSps::try_from(&sps_nalu)
            .map_err(|e| RtpError::HevcFmtpError(format!("invalid sprop-sps rbsp: {e}")))?;

        let vps = self
            .sprop_vps
            .first()
            .and_then(|raw| HevcNalUnit::decode_exact(raw.clone()).ok())
            .and_then(|n| HevcVps::try_from(n).ok());
        let pps = self
            .sprop_pps
            .first()
            .and_then(|raw| HevcNalUnit::decode_exact(raw.clone()).ok())
            .and_then(|n| HevcPps::try_from(n).ok());

        let hvcc = HevcDecoderConfigurationRecord::from_parameter_sets(
            self.sprop_vps.clone(),
            self.sprop_sps.clone(),
            self.sprop_pps.clone(),
            &sps,
        );
        Ok(Some(HevcVideoConfig {
            vps,
            sps: Some(sps),
            pps,
            hvcc: Some(hvcc),
        }))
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

fn decode_b64_nalus_traced<'a, C: TextCursor<'a>>(
    c: &mut C,
    val: &'a str,
    field_spec: wire_codec::FieldSpec,
    field_name: &'static str,
    is_sps: bool,
) -> Result<Vec<Bytes>, RtpError> {
    let mut out = Vec::new();
    let mut idx = 0u32;
    for raw_part in val.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        let raw = c.try_map_str_indexed(field_spec, idx, part, |b64_str| {
            BASE64.decode(b64_str).map(Bytes::from).map_err(|e| {
                RtpError::HevcFmtpError(format!("invalid base64 in {field_name}: {e}"))
            })
        })?;
        if C::TRACING {
            if is_sps {
                let sps_rep = HevcSps::inspect_bytes(raw.clone());
                c.attach_decoded_to_last("base64_hevc_sps", raw.clone(), sps_rep.tree);
            } else {
                let nalu_rep = HevcNalUnit::inspect_bytes(raw.clone());
                c.attach_decoded_to_last("base64_hevc_nalu", raw.clone(), nalu_rep.tree);
            }
        }
        out.push(raw);
        idx += 1;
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
        let s = c.remaining_str();
        let mut out = Self::new();
        for raw_pair in s.split(';') {
            let pair = raw_pair.trim();
            if pair.is_empty() {
                continue;
            }
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "profile-space" => {
                    let space = c.try_map_uint_str(f.profile_space, val, |tok| {
                        let ps: u8 = tok.parse().map_err(|_| {
                            RtpError::HevcFmtpError(format!("invalid profile-space: {tok}"))
                        })?;
                        let sp = HevcProfileSpace::try_from_u8(ps)
                            .map_err(|e| RtpError::HevcFmtpError(e.to_string()))?;
                        Ok::<_, RtpError>((u64::from(ps), sp))
                    })?;
                    out.profile_space = Some(space);
                }
                "profile-id" => {
                    let prof = c.try_map_uint_str(f.profile_id, val, |tok| {
                        let pid: u8 = tok.parse().map_err(|_| {
                            RtpError::HevcFmtpError(format!("invalid profile-id: {tok}"))
                        })?;
                        let pr = HevcProfileIdc::try_from_u8(pid)
                            .map_err(|e| RtpError::HevcFmtpError(e.to_string()))?;
                        Ok::<_, RtpError>((u64::from(pid), pr))
                    })?;
                    out.profile_id = Some(prof);
                }
                "tier-flag" => {
                    let tier = c.try_map_uint_str(f.tier_flag, val, |tok| match tok {
                        "0" => Ok::<_, RtpError>((0, HevcTier::Main)),
                        "1" => Ok::<_, RtpError>((1, HevcTier::High)),
                        _ => Err(RtpError::HevcFmtpError(format!(
                            "invalid tier-flag: {tok} (expected 0 or 1)"
                        ))),
                    })?;
                    out.tier_flag = Some(tier);
                }
                "level-id" => {
                    let lvl = c.try_map_uint_str(f.level_id, val, |tok| {
                        let lid: u8 = tok.parse().map_err(|_| {
                            RtpError::HevcFmtpError(format!("invalid level-id: {tok}"))
                        })?;
                        Ok::<_, RtpError>((u64::from(lid), HevcLevel::new(lid)))
                    })?;
                    out.level_id = Some(lvl);
                }
                "sprop-vps" => {
                    out.sprop_vps =
                        decode_b64_nalus_traced(c, val, f.sprop_vps, "sprop-vps", false)?;
                }
                "sprop-sps" => {
                    out.sprop_sps =
                        decode_b64_nalus_traced(c, val, f.sprop_sps, "sprop-sps", true)?;
                }
                "sprop-pps" => {
                    out.sprop_pps =
                        decode_b64_nalus_traced(c, val, f.sprop_pps, "sprop-pps", false)?;
                }
                _ => {
                    let _ = c.record_str(f.unknown_param, pair);
                }
            }
        }
        Ok(out)
    }
}

/// Pluggable [`SdpExtensionInspector`] expanding `a=fmtp:<pt> ...` lines for `H265` / `HEVC` tracks
/// and attaching Base64-decoded [`HevcSps`] / [`HevcNalUnit`] bit-level syntax trees.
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
