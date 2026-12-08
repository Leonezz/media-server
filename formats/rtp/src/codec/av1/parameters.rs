//! AOMedia RTP Payload Format for AV1 v1.0 §7.2 SDP `a=fmtp` Parameters
//! (`profile`, `level-idx`, `tier`).

use std::{fmt, str::FromStr};

use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    seq::{Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
};

use crate::errors::RtpError;

/// Normative RTP Payload Format for AV1 §7.2.2 SDP `a=fmtp` parameters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtpAv1Fmtp {
    /// `profile` (`0..=2`).
    pub profile: Option<Av1Profile>,
    /// `level-idx` (`0..=31`).
    pub level_idx: Option<Av1Level>,
    /// `tier` (`0` = Main, `1` = High).
    pub tier: Option<Av1Tier>,
}

impl RtpAv1Fmtp {
    pub const fn new() -> Self {
        Self {
            profile: None,
            level_idx: None,
            tier: None,
        }
    }
}

impl From<&Av1CodecConfigurationRecord> for RtpAv1Fmtp {
    fn from(av1c: &Av1CodecConfigurationRecord) -> Self {
        Self {
            profile: Some(av1c.seq_profile),
            level_idx: Some(av1c.seq_level_idx_0),
            tier: Some(av1c.seq_tier_0),
        }
    }
}

impl From<Av1CodecConfigurationRecord> for RtpAv1Fmtp {
    #[inline]
    fn from(av1c: Av1CodecConfigurationRecord) -> Self {
        Self::from(&av1c)
    }
}

impl From<&Av1SequenceHeader> for RtpAv1Fmtp {
    #[inline]
    fn from(seq: &Av1SequenceHeader) -> Self {
        Self {
            profile: Some(seq.seq_profile),
            level_idx: Some(seq.seq_level_idx_0),
            tier: Some(seq.seq_tier_0),
        }
    }
}

impl FromStr for RtpAv1Fmtp {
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
                "profile" => {
                    let p: u8 = val
                        .parse()
                        .map_err(|_| RtpError::Av1FmtpError(format!("invalid profile: {val}")))?;
                    let prof = Av1Profile::try_from_u8(p)
                        .map_err(|e| RtpError::Av1FmtpError(e.to_string()))?;
                    out.profile = Some(prof);
                }
                "level-idx" => {
                    let l: u8 = val
                        .parse()
                        .map_err(|_| RtpError::Av1FmtpError(format!("invalid level-idx: {val}")))?;
                    let lvl =
                        Av1Level::try_new(l).map_err(|e| RtpError::Av1FmtpError(e.to_string()))?;
                    out.level_idx = Some(lvl);
                }
                "tier" => match val {
                    "0" => out.tier = Some(Av1Tier::Main),
                    "1" => out.tier = Some(Av1Tier::High),
                    _ => {
                        return Err(RtpError::Av1FmtpError(format!(
                            "invalid tier: {val} (expected 0 or 1)"
                        )));
                    }
                },
                _ => {}
            }
        }
        if let (Some(lvl), Some(t)) = (out.level_idx, out.tier) {
            lvl.validate_tier(t)
                .map_err(|e| RtpError::Av1FmtpError(e.to_string()))?;
        }
        Ok(out)
    }
}

impl fmt::Display for RtpAv1Fmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::with_capacity(3);
        if let Some(l) = self.level_idx {
            parts.push(format!("level-idx={}", l.get()));
        }
        if let Some(p) = self.profile {
            parts.push(format!("profile={}", p.as_u8()));
        }
        if let Some(t) = self.tier {
            parts.push(format!("tier={}", u8::from(t.is_high())));
        }
        f.write_str(&parts.join(";"))
    }
}
