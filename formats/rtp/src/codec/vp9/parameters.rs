//! RFC 9628 §6 SDP `a=fmtp` optional format parameters for `VP9/90000` (`profile-id`, `max-fr`, `max-fs`).

use std::{fmt, num::NonZeroU32, str::FromStr};

use codec_vp9::header::Vp9Profile;
use sdp_formats::attributes::fmtp::FormatParameters;
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::RtpError;

/// Normative RFC 9628 §6 SDP `a=fmtp` parameters for `VP9/90000`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtpVp9Fmtp {
    /// VP9 coding profile (`profile-id` in `0..=3`, default `Profile0` when omitted).
    pub profile_id: Option<Vp9Profile>,
    /// Maximum frame rate in frames/second (`max-fr`, strictly `> 0`).
    pub max_fr: Option<NonZeroU32>,
    /// Maximum frame size in `16x16` macroblocks (`max-fs`, strictly `> 0`).
    pub max_fs: Option<NonZeroU32>,
}

impl RtpVp9Fmtp {
    #[inline]
    pub const fn effective_profile(&self) -> Vp9Profile {
        match self.profile_id {
            Some(p) => p,
            None => Vp9Profile::Profile0,
        }
    }
}

impl TryFrom<&FormatParameters> for RtpVp9Fmtp {
    type Error = RtpError;

    fn try_from(value: &FormatParameters) -> Result<Self, Self::Error> {
        value.params.parse()
    }
}

fn parse_nonzero_u32(key: &str, raw: &str) -> Result<NonZeroU32, RtpError> {
    let val = raw.parse::<u32>().map_err(|e| {
        RtpError::Vp9FmtpError(format!("invalid integer for '{key}' ('{raw}'): {e}"))
    })?;
    NonZeroU32::new(val).ok_or_else(|| {
        RtpError::Vp9FmtpError(format!("RFC 9628 parameter '{key}' must be > 0, got 0"))
    })
}

#[derive(WireSchema)]
#[wire(name = "rtp_vp9_fmtp")]
#[wire_transient(profile_id)]
#[wire_transient(max_fr)]
#[wire_transient(max_fs)]
struct RtpVp9FmtpSchema;

impl TextInspect for RtpVp9Fmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtpVp9FmtpSchema::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtpVp9FmtpSchema::F;
        let mut out = Self::default();
        for part in cursor.remaining_str().split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("profile-id") {
                let prof = cursor.try_map_uint_str(f.profile_id, val, |s| {
                    let raw_p = s.parse::<u8>().map_err(|e| {
                        RtpError::Vp9FmtpError(format!("invalid VP9 profile-id ('{val}'): {e}"))
                    })?;
                    let prof = Vp9Profile::try_from_u8(raw_p)
                        .map_err(|e| RtpError::Vp9FmtpError(e.to_string()))?;
                    Ok::<_, RtpError>((u64::from(raw_p), prof))
                })?;
                out.profile_id = Some(prof);
            } else if key.eq_ignore_ascii_case("max-fr") {
                out.max_fr =
                    Some(cursor.try_map_str(f.max_fr, val, |s| parse_nonzero_u32(key, s))?);
            } else if key.eq_ignore_ascii_case("max-fs") {
                out.max_fs =
                    Some(cursor.try_map_str(f.max_fs, val, |s| parse_nonzero_u32(key, s))?);
            }
        }
        Ok(out)
    }
}

impl FromStr for RtpVp9Fmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RtpVp9Fmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut items = Vec::new();
        if let Some(p) = self.profile_id {
            items.push(format!("profile-id={}", p.as_u8()));
        }
        if let Some(fr) = self.max_fr {
            items.push(format!("max-fr={fr}"));
        }
        if let Some(fs) = self.max_fs {
            items.push(format!("max-fs={fs}"));
        }
        write!(f, "{}", items.join(";"))
    }
}
