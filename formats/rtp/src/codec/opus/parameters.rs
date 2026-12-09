//! RFC 7587 §6.1 & §7 SDP `a=fmtp` format parameters for Opus over RTP (`opus/48000/2`).

use std::{fmt, str::FromStr};

use codec_common::audio::{ChannelLayout, OpusConfig, SampleRate};
use codec_opus::toc::OpusBandwidth;
use sdp_formats::attributes::fmtp::FormatParameters;
use wire_codec::{StructSchema, TextCursor, TextInspect, WireSchema};

use crate::errors::RtpError;

/// Validated RFC 7587 §6.1 sample-rate hint (`8000..=48000` Hz) for `maxplaybackrate`
/// and `sprop-maxcapturerate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OpusSampleRateHint(u32);

impl OpusSampleRateHint {
    pub const MIN_HZ: u32 = 8_000;
    pub const MAX_HZ: u32 = 48_000;

    /// Narrowband (`8000` Hz, RFC 7587 §6.1 Table 1).
    pub const NB: Self = Self(8_000);
    /// Medium-band (`12000` Hz, RFC 7587 §6.1 Table 1).
    pub const MB: Self = Self(12_000);
    /// Wideband (`16000` Hz, RFC 7587 §6.1 Table 1).
    pub const WB: Self = Self(16_000);
    /// Super-wideband (`24000` Hz, RFC 7587 §6.1 Table 1).
    pub const SWB: Self = Self(24_000);
    /// Fullband (`48000` Hz, RFC 7587 §6.1 Table 1).
    pub const FB: Self = Self(48_000);

    pub fn try_new(hz: u32) -> Result<Self, RtpError> {
        if !(Self::MIN_HZ..=Self::MAX_HZ).contains(&hz) {
            return Err(RtpError::OpusFmtpError(format!(
                "RFC 7587 sample rate hint {hz} Hz out of range {}..={}",
                Self::MIN_HZ,
                Self::MAX_HZ
            )));
        }
        Ok(Self(hz))
    }

    #[inline]
    pub const fn as_hz(self) -> u32 {
        self.0
    }

    /// Map this sample-rate hint to the corresponding RFC 6716 / RFC 7587 §6.1 Table 1 [`OpusBandwidth`].
    #[inline]
    pub const fn effective_bandwidth(self) -> OpusBandwidth {
        match self.0 {
            ..=8_000 => OpusBandwidth::Narrowband,
            8_001..=12_000 => OpusBandwidth::Mediumband,
            12_001..=16_000 => OpusBandwidth::Wideband,
            16_001..=24_000 => OpusBandwidth::SuperWideband,
            _ => OpusBandwidth::Fullband,
        }
    }
}

impl Default for OpusSampleRateHint {
    fn default() -> Self {
        Self::FB
    }
}

impl TryFrom<u32> for OpusSampleRateHint {
    type Error = RtpError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<OpusSampleRateHint> for u32 {
    fn from(value: OpusSampleRateHint) -> Self {
        value.0
    }
}

impl FromStr for OpusSampleRateHint {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hz = s.parse::<u32>().map_err(|e| {
            RtpError::OpusFmtpError(format!("invalid integer for sample rate hint ('{s}'): {e}"))
        })?;
        Self::try_new(hz)
    }
}

impl fmt::Display for OpusSampleRateHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Validated RFC 7587 §6.1 `maxaveragebitrate` in bits per second (`6000..=510000` bps).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OpusBitrateBps(u32);

impl OpusBitrateBps {
    pub const MIN_BPS: u32 = 6_000;
    pub const MAX_BPS: u32 = 510_000;

    pub fn try_new(bps: u32) -> Result<Self, RtpError> {
        if !(Self::MIN_BPS..=Self::MAX_BPS).contains(&bps) {
            return Err(RtpError::OpusFmtpError(format!(
                "RFC 7587 maxaveragebitrate {bps} bps out of range {}..={}",
                Self::MIN_BPS,
                Self::MAX_BPS
            )));
        }
        Ok(Self(bps))
    }

    #[inline]
    pub const fn as_bps(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for OpusBitrateBps {
    type Error = RtpError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<OpusBitrateBps> for u32 {
    fn from(value: OpusBitrateBps) -> Self {
        value.0
    }
}

impl FromStr for OpusBitrateBps {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bps = s.parse::<u32>().map_err(|e| {
            RtpError::OpusFmtpError(format!(
                "invalid integer for 'maxaveragebitrate' ('{s}'): {e}"
            ))
        })?;
        Self::try_new(bps)
    }
}

impl fmt::Display for OpusBitrateBps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Validated RFC 7587 §6.1 packet duration parameter (`3..=120` ms) for `ptime`, `minptime`,
/// and `maxptime` (`3` ms corresponds to `2.5` ms rounded up per RFC 7587 Table 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OpusPtimeMs(u8);

impl OpusPtimeMs {
    pub const MIN_MS: u8 = 3;
    pub const MAX_MS: u8 = 120;

    pub const MS_3: Self = Self(3);
    pub const MS_5: Self = Self(5);
    pub const MS_10: Self = Self(10);
    pub const MS_20: Self = Self(20);
    pub const MS_40: Self = Self(40);
    pub const MS_60: Self = Self(60);
    pub const MS_120: Self = Self(120);

    pub fn try_new(ms: u8) -> Result<Self, RtpError> {
        if !(Self::MIN_MS..=Self::MAX_MS).contains(&ms) {
            return Err(RtpError::OpusFmtpError(format!(
                "RFC 7587 packet duration {ms} ms out of range {}..={}",
                Self::MIN_MS,
                Self::MAX_MS
            )));
        }
        Ok(Self(ms))
    }

    #[inline]
    pub const fn as_ms(self) -> u8 {
        self.0
    }
}

impl Default for OpusPtimeMs {
    fn default() -> Self {
        Self::MS_20
    }
}

impl TryFrom<u8> for OpusPtimeMs {
    type Error = RtpError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<OpusPtimeMs> for u8 {
    fn from(value: OpusPtimeMs) -> Self {
        value.0
    }
}

impl FromStr for OpusPtimeMs {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let ms_u32 = s.parse::<u32>().map_err(|e| {
            RtpError::OpusFmtpError(format!("invalid integer for packet time ('{s}'): {e}"))
        })?;
        let ms = u8::try_from(ms_u32).map_err(|_| {
            RtpError::OpusFmtpError(format!(
                "RFC 7587 packet duration {ms_u32} ms out of range {}..={}",
                Self::MIN_MS,
                Self::MAX_MS
            ))
        })?;
        Self::try_new(ms)
    }
}

impl fmt::Display for OpusPtimeMs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Normative RFC 7587 §6.1 SDP `a=fmtp` parameters for `opus/48000/2`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RtpOpusFmtp {
    /// Maximum playback sample rate in Hz (`8000..=48000`, default `48000`).
    pub maxplaybackrate: Option<OpusSampleRateHint>,
    /// Sender maximum capture sample rate hint in Hz (`8000..=48000`, default `48000`).
    pub sprop_maxcapturerate: Option<OpusSampleRateHint>,
    /// Maximum average receive bitrate in bits/sec (`6000..=510000`).
    pub maxaveragebitrate: Option<OpusBitrateBps>,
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
    pub ptime: Option<OpusPtimeMs>,
    /// Minimum packet duration in ms (`3..=120`, default `3`).
    pub minptime: Option<OpusPtimeMs>,
    /// Maximum packet duration in ms (`3..=120`, default `120`).
    pub maxptime: Option<OpusPtimeMs>,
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
        let sprop_maxcapturerate = (OpusSampleRateHint::MIN_HZ..OpusSampleRateHint::MAX_HZ)
            .contains(&capture_hz)
            .then(|| OpusSampleRateHint::try_new(capture_hz).ok())
            .flatten();
        Self {
            maxplaybackrate: None,
            sprop_maxcapturerate,
            maxaveragebitrate: None,
            stereo: is_stereo.then_some(true),
            sprop_stereo: is_stereo.then_some(true),
            cbr: None,
            useinbandfec: Some(cfg.inband_fec),
            usedtx: cfg.dtx.then_some(true),
            ptime: None,
            minptime: Some(OpusPtimeMs::MS_10),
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

impl wire_codec::InspectLabel for OpusSampleRateHint {}
impl wire_codec::InspectLabel for OpusBitrateBps {}
impl wire_codec::InspectLabel for OpusPtimeMs {}

#[derive(WireSchema)]
#[wire(name = "rtp_opus_fmtp")]
#[wire_transient(maxplaybackrate)]
#[wire_transient(sprop_maxcapturerate)]
#[wire_transient(maxaveragebitrate)]
#[wire_transient(stereo)]
#[wire_transient(sprop_stereo)]
#[wire_transient(cbr)]
#[wire_transient(useinbandfec)]
#[wire_transient(usedtx)]
#[wire_transient(ptime)]
#[wire_transient(minptime)]
#[wire_transient(maxptime)]
struct RtpOpusFmtpSchema;

impl TextInspect for RtpOpusFmtp {
    type Error = RtpError;
    const SCHEMA: &'static StructSchema = &RtpOpusFmtpSchema::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &RtpOpusFmtpSchema::F;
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

            if key.eq_ignore_ascii_case("maxplaybackrate") {
                out.maxplaybackrate =
                    Some(cursor.parse_from_str(f.maxplaybackrate, val, std::convert::identity)?);
            } else if key.eq_ignore_ascii_case("sprop-maxcapturerate") {
                out.sprop_maxcapturerate = Some(cursor.parse_from_str(
                    f.sprop_maxcapturerate,
                    val,
                    std::convert::identity,
                )?);
            } else if key.eq_ignore_ascii_case("maxaveragebitrate") {
                out.maxaveragebitrate = Some(cursor.parse_from_str(
                    f.maxaveragebitrate,
                    val,
                    std::convert::identity,
                )?);
            } else if key.eq_ignore_ascii_case("stereo") {
                out.stereo =
                    Some(cursor.try_map_str(f.stereo, val, |s| parse_zero_or_one(key, s))?);
            } else if key.eq_ignore_ascii_case("sprop-stereo") {
                out.sprop_stereo =
                    Some(cursor.try_map_str(f.sprop_stereo, val, |s| parse_zero_or_one(key, s))?);
            } else if key.eq_ignore_ascii_case("cbr") {
                out.cbr = Some(cursor.try_map_str(f.cbr, val, |s| parse_zero_or_one(key, s))?);
            } else if key.eq_ignore_ascii_case("useinbandfec") {
                out.useinbandfec =
                    Some(cursor.try_map_str(f.useinbandfec, val, |s| parse_zero_or_one(key, s))?);
            } else if key.eq_ignore_ascii_case("usedtx") {
                out.usedtx =
                    Some(cursor.try_map_str(f.usedtx, val, |s| parse_zero_or_one(key, s))?);
            } else if key.eq_ignore_ascii_case("ptime") {
                out.ptime = Some(cursor.parse_from_str(f.ptime, val, std::convert::identity)?);
            } else if key.eq_ignore_ascii_case("minptime") {
                out.minptime =
                    Some(cursor.parse_from_str(f.minptime, val, std::convert::identity)?);
            } else if key.eq_ignore_ascii_case("maxptime") {
                out.maxptime =
                    Some(cursor.parse_from_str(f.maxptime, val, std::convert::identity)?);
            }
            // RFC 7587 §6.1: unknown optional parameters MUST be ignored for forward compatibility.
        }
        Ok(out)
    }
}

impl FromStr for RtpOpusFmtp {
    type Err = RtpError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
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
