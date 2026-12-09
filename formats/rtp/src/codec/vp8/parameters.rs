//! RFC 7741 §6.1 SDP `a=fmtp` optional format parameters for `VP8/90000`.

use std::{fmt, num::NonZeroU32, str::FromStr};

use sdp_formats::attributes::fmtp::FormatParameters;
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::RtpError;

/// Normative RFC 7741 §6.1 SDP `a=fmtp` parameters for `VP8/90000`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtpVp8Fmtp {
    /// Maximum frame rate in frames/second (`max-fr`, strictly `> 0`).
    pub max_fr: Option<NonZeroU32>,
    /// Maximum frame size in `16x16` macroblocks (`max-fs`, strictly `> 0`).
    pub max_fs: Option<NonZeroU32>,
}

impl RtpVp8Fmtp {
    /// Maximum luma pixel area (`max_fs * 256`) signaled by `max-fs`.
    #[inline]
    pub fn max_luma_pixels(&self) -> Option<u64> {
        self.max_fs.map(|mb| u64::from(mb.get()) * 256)
    }
}

impl TryFrom<&FormatParameters> for RtpVp8Fmtp {
    type Error = RtpError;

    fn try_from(value: &FormatParameters) -> Result<Self, Self::Error> {
        value.params.parse()
    }
}

fn parse_nonzero_u32(key: &str, raw: &str) -> Result<NonZeroU32, RtpError> {
    let val = raw.parse::<u32>().map_err(|e| {
        RtpError::Vp8FmtpError(format!("invalid integer for '{key}' ('{raw}'): {e}"))
    })?;
    NonZeroU32::new(val).ok_or_else(|| {
        RtpError::Vp8FmtpError(format!("RFC 7741 parameter '{key}' must be > 0, got 0"))
    })
}

#[derive(WireSchema)]
#[wire(name = "rtp_vp8_fmtp")]
#[wire_transient(max_fr)]
#[wire_transient(max_fs)]
struct RtpVp8FmtpSchema;

impl TextInspect for RtpVp8Fmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtpVp8FmtpSchema::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtpVp8FmtpSchema::F;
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
            if key.eq_ignore_ascii_case("max-fr") {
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

impl FromStr for RtpVp8Fmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

impl fmt::Display for RtpVp8Fmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut items = Vec::new();
        if let Some(fr) = self.max_fr {
            items.push(format!("max-fr={fr}"));
        }
        if let Some(fs) = self.max_fs {
            items.push(format!("max-fs={fs}"));
        }
        write!(f, "{}", items.join(";"))
    }
}
