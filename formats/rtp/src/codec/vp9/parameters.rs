//! RFC 9628 §6 SDP `a=fmtp` optional format parameters for `VP9/90000` (`profile-id`, `max-fr`, `max-fs`).

use std::{fmt, num::NonZeroU32, str::FromStr};

use codec_vp9::header::Vp9Profile;
use sdp_formats::attributes::fmtp::FormatParameters;
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::{codec::fmtp, errors::RtpError};

/// SDP `a=fmtp` parameters for `VP9/90000`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtp_vp9_fmtp", spec = media_standards::RFC9628, syntax = "6.1.1", semantics = "7")]
pub struct RtpVp9Fmtp {
    /// VP9 coding profile (`profile-id` in `0..=3`, default `Profile0` when omitted).
    #[wire(values = Vp9Profile)]
    pub profile_id: Option<Vp9Profile>,
    /// Maximum frame rate in frames/second (`max-fr`, strictly `> 0`).
    #[wire(domain = Numeric)]
    pub max_fr: Option<NonZeroU32>,
    /// Maximum frame size in `16x16` macroblocks (`max-fs`, strictly `> 0`).
    #[wire(domain = Numeric)]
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

impl TextInspect for RtpVp9Fmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut out = Self::default();
        fmtp::decode(cursor, RtpError::Vp9FmtpError, |cursor, p| {
            if p.is("profile-id") {
                out.profile_id = Some(p.number(cursor, f.profile_id, Vp9Profile::try_from_u8)?);
            } else if p.is("max-fr") {
                out.max_fr = Some(p.positive(cursor, f.max_fr)?);
            } else if p.is("max-fs") {
                out.max_fs = Some(p.positive(cursor, f.max_fs)?);
            } else {
                p.unknown(cursor);
            }
            Ok(())
        })?;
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
