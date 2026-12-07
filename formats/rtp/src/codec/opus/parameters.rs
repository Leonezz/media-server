//! RFC 7587 §6.1 & §7 SDP `a=fmtp` format parameters for Opus over RTP (`opus/48000/2`).

use std::{fmt, str::FromStr};

use codec_common::audio::{ChannelLayout, OpusConfig, SampleRate};
use sdp_formats::attributes::fmtp::FormatParameters;

use crate::errors::RtpError;

/// Normative RFC 7587 §6.1 SDP `a=fmtp` parameters for `opus/48000/2`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtpOpusFmtp {
    /// Maximum playback sample rate in Hz (`8000..=48000`, default `48000`).
    pub maxplaybackrate: Option<u32>,
    /// Sender maximum capture sample rate hint in Hz (`8000..=48000`, default `48000`).
    pub sprop_maxcapturerate: Option<u32>,
    /// Maximum average receive bitrate in bits/sec (`6000..=510000`).
    pub maxaveragebitrate: Option<u32>,
    /// Receiver preference for stereo (`1`) vs mono (`0`, default `0`).
    pub stereo: Option<bool>,
    /// Sender hint whether stream is stereo (`1`) vs mono (`0`, default `0`).
    pub sprop_stereo: Option<bool>,
    /// Receiver preference for constant bitrate (`1`) vs VBR (`0`, default `0`).
    pub cbr: Option<bool>,
    /// Receiver capability to utilize SILK in-band LBRR FEC (`1` or `0`, default `0`).
    pub useinbandfec: Option<bool>,
    /// Receiver preference for Discontinuous Transmission (`1` or `0`, default `0`).
    pub usedtx: Option<bool>,
    /// Preferred packet duration in ms (`3..=120`, default `20`).
    pub ptime: Option<u32>,
    /// Minimum packet duration in ms (`3..=120`, default `3`).
    pub minptime: Option<u32>,
    /// Maximum packet duration in ms (`3..=120`, default `120`).
    pub maxptime: Option<u32>,
}

impl RtpOpusFmtp {
    /// Convert parsed SDP parameters into a YAMS [`OpusConfig`].
    pub fn to_opus_config(&self) -> OpusConfig {
        let channels = if self.sprop_stereo == Some(false)
            || (self.sprop_stereo.is_none() && self.stereo == Some(false))
        {
            ChannelLayout::Mono
        } else {
            ChannelLayout::Stereo
        };
        OpusConfig {
            sample_rate: SampleRate::Hz48000,
            channels,
            inband_fec: self.useinbandfec.unwrap_or(false),
            dtx: self.usedtx.unwrap_or(false),
            ..Default::default()
        }
    }
}

impl From<&OpusConfig> for RtpOpusFmtp {
    fn from(cfg: &OpusConfig) -> Self {
        let is_stereo = cfg.channels.count() >= 2;
        let capture_hz = cfg.sample_rate.as_hz();
        Self {
            maxplaybackrate: None,
            sprop_maxcapturerate: (8_000..48_000).contains(&capture_hz).then_some(capture_hz),
            maxaveragebitrate: None,
            stereo: is_stereo.then_some(true),
            sprop_stereo: is_stereo.then_some(true),
            cbr: None,
            useinbandfec: Some(cfg.inband_fec),
            usedtx: cfg.dtx.then_some(true),
            ptime: None,
            minptime: Some(10),
            maxptime: None,
        }
    }
}

impl TryFrom<&FormatParameters> for RtpOpusFmtp {
    type Error = RtpError;

    fn try_from(value: &FormatParameters) -> Result<Self, Self::Error> {
        value.params.parse()
    }
}

fn parse_zero_or_one(key: &str, raw: &str) -> Result<bool, RtpError> {
    match raw {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(RtpError::OpusFmtpError(format!(
            "RFC 7587 parameter '{key}' must be 0 or 1, got '{raw}'"
        ))),
    }
}

fn parse_bounded_u32(key: &str, raw: &str, min: u32, max: u32) -> Result<u32, RtpError> {
    let v = raw.parse::<u32>().map_err(|e| {
        RtpError::OpusFmtpError(format!("invalid integer for '{key}' ('{raw}'): {e}"))
    })?;
    if !(min..=max).contains(&v) {
        return Err(RtpError::OpusFmtpError(format!(
            "RFC 7587 parameter '{key}'={v} out of range {min}..={max}"
        )));
    }
    Ok(v)
}

impl FromStr for RtpOpusFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut out = Self::default();
        for part in s.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((k, v)) = trimmed.split_once('=') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();

            if key.eq_ignore_ascii_case("maxplaybackrate") {
                out.maxplaybackrate = Some(parse_bounded_u32(key, val, 8_000, 48_000)?);
            } else if key.eq_ignore_ascii_case("sprop-maxcapturerate") {
                out.sprop_maxcapturerate = Some(parse_bounded_u32(key, val, 8_000, 48_000)?);
            } else if key.eq_ignore_ascii_case("maxaveragebitrate") {
                out.maxaveragebitrate = Some(parse_bounded_u32(key, val, 6_000, 510_000)?);
            } else if key.eq_ignore_ascii_case("stereo") {
                out.stereo = Some(parse_zero_or_one(key, val)?);
            } else if key.eq_ignore_ascii_case("sprop-stereo") {
                out.sprop_stereo = Some(parse_zero_or_one(key, val)?);
            } else if key.eq_ignore_ascii_case("cbr") {
                out.cbr = Some(parse_zero_or_one(key, val)?);
            } else if key.eq_ignore_ascii_case("useinbandfec") {
                out.useinbandfec = Some(parse_zero_or_one(key, val)?);
            } else if key.eq_ignore_ascii_case("usedtx") {
                out.usedtx = Some(parse_zero_or_one(key, val)?);
            } else if key.eq_ignore_ascii_case("ptime") {
                out.ptime = Some(parse_bounded_u32(key, val, 3, 120)?);
            } else if key.eq_ignore_ascii_case("minptime") {
                out.minptime = Some(parse_bounded_u32(key, val, 3, 120)?);
            } else if key.eq_ignore_ascii_case("maxptime") {
                out.maxptime = Some(parse_bounded_u32(key, val, 3, 120)?);
            }
            // RFC 7587 §6.1: unknown optional parameters MUST be ignored for forward compatibility.
        }
        Ok(out)
    }
}

impl fmt::Display for RtpOpusFmtp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut items = Vec::new();
        if let Some(v) = self.minptime {
            items.push(format!("minptime={v}"));
        }
        if let Some(v) = self.ptime {
            items.push(format!("ptime={v}"));
        }
        if let Some(v) = self.maxptime {
            items.push(format!("maxptime={v}"));
        }
        if let Some(v) = self.maxplaybackrate {
            items.push(format!("maxplaybackrate={v}"));
        }
        if let Some(v) = self.sprop_maxcapturerate {
            items.push(format!("sprop-maxcapturerate={v}"));
        }
        if let Some(v) = self.maxaveragebitrate {
            items.push(format!("maxaveragebitrate={v}"));
        }
        if let Some(v) = self.stereo {
            items.push(format!("stereo={}", u8::from(v)));
        }
        if let Some(v) = self.sprop_stereo {
            items.push(format!("sprop-stereo={}", u8::from(v)));
        }
        if let Some(v) = self.cbr {
            items.push(format!("cbr={}", u8::from(v)));
        }
        if let Some(v) = self.useinbandfec {
            items.push(format!("useinbandfec={}", u8::from(v)));
        }
        if let Some(v) = self.usedtx {
            items.push(format!("usedtx={}", u8::from(v)));
        }
        write!(f, "{}", items.join(";"))
    }
}
