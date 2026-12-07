//! RFC 7798 §7.1 HEVC SDP `a=fmtp` Media Type Parameters (`profile-space`, `profile-id`,
//! `tier-flag`, `level-id`, `sprop-vps`, `sprop-sps`, `sprop-pps`).

use std::{fmt, str::FromStr};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use codec_common::video::HevcVideoConfig;
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
    ptl::HevcTier,
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::errors::RtpError;

/// Normative RFC 7798 §7.1 HEVC SDP `a=fmtp` parameter set.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RtpHevcFmtp {
    /// `profile-space` (`0..=3`, default `0`).
    pub profile_space: Option<u8>,
    /// `profile-id` (`0..=31`, `general_profile_idc`).
    pub profile_id: Option<u8>,
    /// `tier-flag` (`0` = Main, `1` = High).
    pub tier_flag: Option<HevcTier>,
    /// `level-id` (`0..=255`, `general_level_idc`).
    pub level_id: Option<u8>,
    /// `sprop-vps`: raw `VPS` NAL units decoded from comma-separated Base64.
    pub sprop_vps: Vec<Bytes>,
    /// `sprop-sps`: raw `SPS` NAL units decoded from comma-separated Base64.
    pub sprop_sps: Vec<Bytes>,
    /// `sprop-pps`: raw `PPS` NAL units decoded from comma-separated Base64.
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
        let sps_nalu = HevcNalUnit::decode_from_bytes(first_sps_raw.clone())
            .map_err(|e| RtpError::HevcFmtpError(format!("invalid sprop-sps nalu: {e}")))?;
        let sps = HevcSps::from_nalu(&sps_nalu)
            .map_err(|e| RtpError::HevcFmtpError(format!("invalid sprop-sps rbsp: {e}")))?;

        let vps = self
            .sprop_vps
            .first()
            .and_then(|raw| HevcNalUnit::decode_from_bytes(raw.clone()).ok())
            .and_then(|n| HevcVps::from_nalu(&n).ok());
        let pps = self
            .sprop_pps
            .first()
            .and_then(|raw| HevcNalUnit::decode_from_bytes(raw.clone()).ok())
            .and_then(|n| HevcPps::from_nalu(&n).ok());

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
                profile_space: (ptl.general_profile_space != 0)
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

fn decode_b64_nalus(val: &str, field: &'static str) -> Result<Vec<Bytes>, RtpError> {
    let mut out = Vec::new();
    for part in val.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let raw = BASE64
            .decode(part)
            .map_err(|e| RtpError::HevcFmtpError(format!("invalid base64 in {field}: {e}")))?;
        out.push(Bytes::from(raw));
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

impl FromStr for RtpHevcFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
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
                    let ps: u8 = val.parse().map_err(|_| {
                        RtpError::HevcFmtpError(format!("invalid profile-space: {val}"))
                    })?;
                    if ps > 3 {
                        return Err(RtpError::HevcFmtpError(format!(
                            "profile-space {ps} out of range 0..=3"
                        )));
                    }
                    out.profile_space = Some(ps);
                }
                "profile-id" => {
                    let pid: u8 = val.parse().map_err(|_| {
                        RtpError::HevcFmtpError(format!("invalid profile-id: {val}"))
                    })?;
                    if pid > 31 {
                        return Err(RtpError::HevcFmtpError(format!(
                            "profile-id {pid} out of range 0..=31"
                        )));
                    }
                    out.profile_id = Some(pid);
                }
                "tier-flag" => match val {
                    "0" => out.tier_flag = Some(HevcTier::Main),
                    "1" => out.tier_flag = Some(HevcTier::High),
                    _ => {
                        return Err(RtpError::HevcFmtpError(format!(
                            "invalid tier-flag: {val} (expected 0 or 1)"
                        )));
                    }
                },
                "level-id" => {
                    let lid: u8 = val
                        .parse()
                        .map_err(|_| RtpError::HevcFmtpError(format!("invalid level-id: {val}")))?;
                    out.level_id = Some(lid);
                }
                "sprop-vps" => out.sprop_vps = decode_b64_nalus(val, "sprop-vps")?,
                "sprop-sps" => out.sprop_sps = decode_b64_nalus(val, "sprop-sps")?,
                "sprop-pps" => out.sprop_pps = decode_b64_nalus(val, "sprop-pps")?,
                _ => {}
            }
        }
        Ok(out)
    }
}

impl fmt::Display for RtpHevcFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::with_capacity(7);
        if let Some(ps) = self.profile_space {
            parts.push(format!("profile-space={ps}"));
        }
        if let Some(pid) = self.profile_id {
            parts.push(format!("profile-id={pid}"));
        }
        if let Some(tier) = self.tier_flag {
            parts.push(format!("tier-flag={}", u8::from(tier.is_high())));
        }
        if let Some(lid) = self.level_id {
            parts.push(format!("level-id={lid}"));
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
