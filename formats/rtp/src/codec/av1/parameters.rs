//! AOMedia RTP Payload Format for AV1 v1.0 §7.2 SDP `a=fmtp` Parameters
//! (`profile`, `level-idx`, `tier`).

use std::{fmt, str::FromStr};

use codec_av1::{
    av1c::Av1CodecConfigurationRecord,
    seq::{Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
};
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::{codec::fmtp, errors::RtpError};

/// SDP `a=fmtp` parameters for AV1.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtp_av1_fmtp", spec = media_standards::AV1_RTP, syntax = "7.2.1", semantics = "7.1")]
pub struct RtpAv1Fmtp {
    /// `profile` (`0..=2`).
    #[wire(values = Av1Profile)]
    pub profile: Option<Av1Profile>,
    /// `level-idx` (`0..=31`).
    #[wire(values = Av1Level)]
    pub level_idx: Option<Av1Level>,
    /// `tier` (`0` = Main, `1` = High).
    #[wire(values = Av1Tier)]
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

impl TextInspect for RtpAv1Fmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut out = Self::default();
        fmtp::decode(cursor, RtpError::Av1FmtpError, |cursor, p| {
            if p.is("profile") {
                out.profile = Some(p.number(cursor, f.profile, Av1Profile::try_from_u8)?);
            } else if p.is("level-idx") {
                out.level_idx = Some(p.number(cursor, f.level_idx, |raw| {
                    let level = Av1Level::try_new(raw)?;
                    if let Some(tier) = out.tier {
                        level.validate_tier(tier)?;
                    }
                    Ok::<_, codec_av1::errors::Av1CodecError>(level)
                })?);
            } else if p.is("tier") {
                out.tier = Some(p.flag(cursor, f.tier, |high| {
                    let tier = Av1Tier::from_bool(high);
                    if let Some(level) = out.level_idx {
                        level.validate_tier(tier)?;
                    }
                    Ok::<_, codec_av1::errors::Av1CodecError>(tier)
                })?);
            } else {
                p.unknown(cursor);
            }
            Ok(())
        })?;
        Ok(out)
    }
}

impl FromStr for RtpAv1Fmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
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
