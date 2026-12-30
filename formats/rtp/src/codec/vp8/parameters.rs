//! RFC 7741 §6.1 SDP `a=fmtp` optional format parameters for `VP8/90000`.

use std::{fmt, num::NonZeroU32, str::FromStr};

use sdp_formats::attributes::fmtp::FormatParameters;
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::{codec::fmtp, errors::RtpError};

/// SDP `a=fmtp` parameters for `VP8/90000`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "rtp_vp8_fmtp", spec = media_standards::RFC7741, syntax = "6.2.1", semantics = "6.1")]
pub struct RtpVp8Fmtp {
    /// Maximum frame rate in frames/second (`max-fr`, strictly `> 0`).
    #[wire(domain = Numeric)]
    pub max_fr: Option<NonZeroU32>,
    /// Maximum frame size in `16x16` macroblocks (`max-fs`, strictly `> 0`).
    #[wire(domain = Numeric)]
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

impl TextInspect for RtpVp8Fmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut out = Self::default();
        fmtp::decode(cursor, RtpError::Vp8FmtpError, |cursor, p| {
            if p.is("max-fr") {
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
