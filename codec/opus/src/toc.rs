//! RFC 6716 §3.1 Opus Table of Contents (TOC) byte parser and encoder.
//!
//! ```text
//!  0
//!  0 1 2 3 4 5 6 7
//! +-+-+-+-+-+-+-+-+
//! | config  |s| c |
//! +-+-+-+-+-+-+-+-+
//! ```

use std::{fmt, num::NonZeroU8, time::Duration};

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::errors::{OpusCodecError, OpusCodecResult};

/// Internal Opus coding mode signaled by `config` (`0..=31`, RFC 6716 §3.1 Table 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpusMode {
    /// Linear prediction speech coding (`config 0..=11`).
    SilkOnly,
    /// Combined SILK + CELT coding (`config 12..=15`).
    Hybrid,
    /// MDCT low-delay audio coding (`config 16..=31`).
    CeltOnly,
}

impl fmt::Display for OpusMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SilkOnly => write!(f, "SILK-only"),
            Self::Hybrid => write!(f, "Hybrid"),
            Self::CeltOnly => write!(f, "CELT-only"),
        }
    }
}

/// Encoded audio passband bandwidth signaled by `config` (RFC 6716 §2 Table 1 & §3.1 Table 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OpusBandwidth {
    /// Narrowband (`NB`): 4 kHz audio passband, 8 kHz effective sample rate.
    Narrowband,
    /// Medium-band (`MB`): 6 kHz audio passband, 12 kHz effective sample rate.
    Mediumband,
    /// Wideband (`WB`): 8 kHz audio passband, 16 kHz effective sample rate.
    Wideband,
    /// Super-wideband (`SWB`): 12 kHz audio passband, 24 kHz effective sample rate.
    SuperWideband,
    /// Fullband (`FB`): 20 kHz audio passband, 48 kHz effective sample rate.
    Fullband,
}

impl OpusBandwidth {
    /// Effective Nyquist sample rate in Hz (`8000`, `12000`, `16000`, `24000`, or `48000`).
    #[inline]
    pub const fn effective_sample_rate_hz(self) -> u32 {
        match self {
            Self::Narrowband => 8_000,
            Self::Mediumband => 12_000,
            Self::Wideband => 16_000,
            Self::SuperWideband => 24_000,
            Self::Fullband => 48_000,
        }
    }

    #[inline]
    pub const fn short_name(self) -> &'static str {
        match self {
            Self::Narrowband => "NB",
            Self::Mediumband => "MB",
            Self::Wideband => "WB",
            Self::SuperWideband => "SWB",
            Self::Fullband => "FB",
        }
    }
}

impl fmt::Display for OpusBandwidth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.short_name())
    }
}

/// Duration of a single Opus frame within a packet (RFC 6716 §3.1 Table 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OpusFrameDuration {
    /// 2.5 ms (`120` samples @ 48 kHz).
    Ms2_5,
    /// 5 ms (`240` samples @ 48 kHz).
    Ms5,
    /// 10 ms (`480` samples @ 48 kHz).
    Ms10,
    /// 20 ms (`960` samples @ 48 kHz).
    Ms20,
    /// 40 ms (`1920` samples @ 48 kHz).
    Ms40,
    /// 60 ms (`2880` samples @ 48 kHz).
    Ms60,
}

impl OpusFrameDuration {
    /// Decoded PCM samples per channel at the canonical 48 kHz Opus clock rate.
    #[inline]
    pub const fn samples_48k(self) -> u32 {
        match self {
            Self::Ms2_5 => 120,
            Self::Ms5 => 240,
            Self::Ms10 => 480,
            Self::Ms20 => 960,
            Self::Ms40 => 1_920,
            Self::Ms60 => 2_880,
        }
    }

    /// Frame duration in microseconds.
    #[inline]
    pub const fn as_micros(self) -> u64 {
        match self {
            Self::Ms2_5 => 2_500,
            Self::Ms5 => 5_000,
            Self::Ms10 => 10_000,
            Self::Ms20 => 20_000,
            Self::Ms40 => 40_000,
            Self::Ms60 => 60_000,
        }
    }

    #[inline]
    pub const fn as_duration(self) -> Duration {
        Duration::from_micros(self.as_micros())
    }

    /// Number of internal 10/20 ms SILK sub-frames per Opus frame (`1` for 10/20ms, `2` for 40ms, `3` for 60ms).
    #[inline]
    pub(crate) const fn silk_subframe_count(self) -> u32 {
        match self {
            Self::Ms40 => 2,
            Self::Ms60 => 3,
            _ => 1,
        }
    }
}

impl From<OpusFrameDuration> for Duration {
    #[inline]
    fn from(dur: OpusFrameDuration) -> Self {
        dur.as_duration()
    }
}

/// Normative 32-entry 5-bit TOC `config` enumeration (`0..=31`, RFC 6716 §3.1 Table 2).
///
/// Modeling `config` as a closed 32-variant enum makes out-of-range indices (`>= 32`) and
/// illegal `(mode, bandwidth, frame_duration)` combinations (such as CELT Medium-band or
/// Hybrid 60 ms) unrepresentable at compile time.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, InspectLabel)]
#[inspect(table = "opus.toc.config", spec = media_standards::RFC6716, clause = "Table 2")]
pub enum OpusTocConfig {
    /// SILK-only, narrowband, 10 ms frames.
    SilkNb10Ms = 0,
    /// SILK-only, narrowband, 20 ms frames.
    SilkNb20Ms = 1,
    /// SILK-only, narrowband, 40 ms frames.
    SilkNb40Ms = 2,
    /// SILK-only, narrowband, 60 ms frames.
    SilkNb60Ms = 3,

    /// SILK-only, medium-band, 10 ms frames.
    SilkMb10Ms = 4,
    /// SILK-only, medium-band, 20 ms frames.
    SilkMb20Ms = 5,
    /// SILK-only, medium-band, 40 ms frames.
    SilkMb40Ms = 6,
    /// SILK-only, medium-band, 60 ms frames.
    SilkMb60Ms = 7,

    /// SILK-only, wideband, 10 ms frames.
    SilkWb10Ms = 8,
    /// SILK-only, wideband, 20 ms frames.
    SilkWb20Ms = 9,
    /// SILK-only, wideband, 40 ms frames.
    SilkWb40Ms = 10,
    /// SILK-only, wideband, 60 ms frames.
    SilkWb60Ms = 11,

    /// Hybrid, super-wideband, 10 ms frames.
    HybridSwb10Ms = 12,
    /// Hybrid, super-wideband, 20 ms frames.
    HybridSwb20Ms = 13,
    /// Hybrid, fullband, 10 ms frames.
    HybridFb10Ms = 14,
    /// Hybrid, fullband, 20 ms frames.
    HybridFb20Ms = 15,

    /// CELT-only, narrowband, 2.5 ms frames.
    CeltNb2_5Ms = 16,
    /// CELT-only, narrowband, 5 ms frames.
    CeltNb5Ms = 17,
    /// CELT-only, narrowband, 10 ms frames.
    CeltNb10Ms = 18,
    /// CELT-only, narrowband, 20 ms frames.
    CeltNb20Ms = 19,

    /// CELT-only, wideband, 2.5 ms frames.
    CeltWb2_5Ms = 20,
    /// CELT-only, wideband, 5 ms frames.
    CeltWb5Ms = 21,
    /// CELT-only, wideband, 10 ms frames.
    CeltWb10Ms = 22,
    /// CELT-only, wideband, 20 ms frames.
    CeltWb20Ms = 23,

    /// CELT-only, super-wideband, 2.5 ms frames.
    CeltSwb2_5Ms = 24,
    /// CELT-only, super-wideband, 5 ms frames.
    CeltSwb5Ms = 25,
    /// CELT-only, super-wideband, 10 ms frames.
    CeltSwb10Ms = 26,
    /// CELT-only, super-wideband, 20 ms frames.
    CeltSwb20Ms = 27,

    /// CELT-only, fullband, 2.5 ms frames.
    CeltFb2_5Ms = 28,
    /// CELT-only, fullband, 5 ms frames.
    CeltFb5Ms = 29,
    /// CELT-only, fullband, 10 ms frames.
    CeltFb10Ms = 30,
    /// CELT-only, fullband, 20 ms frames.
    CeltFb20Ms = 31,
}

impl OpusTocConfig {
    /// Decode a 5-bit configuration index (`0..=31`) in `const` context.
    pub const fn from_index_opt(index: u8) -> Option<Self> {
        let ok = match index {
            0 => Self::SilkNb10Ms,
            1 => Self::SilkNb20Ms,
            2 => Self::SilkNb40Ms,
            3 => Self::SilkNb60Ms,
            4 => Self::SilkMb10Ms,
            5 => Self::SilkMb20Ms,
            6 => Self::SilkMb40Ms,
            7 => Self::SilkMb60Ms,
            8 => Self::SilkWb10Ms,
            9 => Self::SilkWb20Ms,
            10 => Self::SilkWb40Ms,
            11 => Self::SilkWb60Ms,
            12 => Self::HybridSwb10Ms,
            13 => Self::HybridSwb20Ms,
            14 => Self::HybridFb10Ms,
            15 => Self::HybridFb20Ms,
            16 => Self::CeltNb2_5Ms,
            17 => Self::CeltNb5Ms,
            18 => Self::CeltNb10Ms,
            19 => Self::CeltNb20Ms,
            20 => Self::CeltWb2_5Ms,
            21 => Self::CeltWb5Ms,
            22 => Self::CeltWb10Ms,
            23 => Self::CeltWb20Ms,
            24 => Self::CeltSwb2_5Ms,
            25 => Self::CeltSwb5Ms,
            26 => Self::CeltSwb10Ms,
            27 => Self::CeltSwb20Ms,
            28 => Self::CeltFb2_5Ms,
            29 => Self::CeltFb5Ms,
            30 => Self::CeltFb10Ms,
            31 => Self::CeltFb20Ms,
            _ => return None,
        };
        Some(ok)
    }

    /// Decode a 5-bit configuration index (`0..=31`).
    #[inline]
    pub fn try_from_index(index: u8) -> OpusCodecResult<Self> {
        Self::from_index_opt(index).ok_or(OpusCodecError::InvalidTocConfigIndex(index))
    }

    #[inline]
    pub(crate) const fn from_low5_bits(bits: u8) -> Self {
        match Self::from_index_opt(bits & 0x1F) {
            Some(cfg) => cfg,
            None => unreachable!(),
        }
    }

    pub const fn from_parameters_opt(
        mode: OpusMode,
        bandwidth: OpusBandwidth,
        frame_duration: OpusFrameDuration,
    ) -> Option<Self> {
        use OpusBandwidth::{Fullband, Mediumband, Narrowband, SuperWideband, Wideband};
        use OpusFrameDuration::{Ms2_5, Ms5, Ms10, Ms20, Ms40, Ms60};
        use OpusMode::{CeltOnly, Hybrid, SilkOnly};

        let cfg = match (mode, bandwidth, frame_duration) {
            (SilkOnly, Narrowband, Ms10) => Self::SilkNb10Ms,
            (SilkOnly, Narrowband, Ms20) => Self::SilkNb20Ms,
            (SilkOnly, Narrowband, Ms40) => Self::SilkNb40Ms,
            (SilkOnly, Narrowband, Ms60) => Self::SilkNb60Ms,

            (SilkOnly, Mediumband, Ms10) => Self::SilkMb10Ms,
            (SilkOnly, Mediumband, Ms20) => Self::SilkMb20Ms,
            (SilkOnly, Mediumband, Ms40) => Self::SilkMb40Ms,
            (SilkOnly, Mediumband, Ms60) => Self::SilkMb60Ms,

            (SilkOnly, Wideband, Ms10) => Self::SilkWb10Ms,
            (SilkOnly, Wideband, Ms20) => Self::SilkWb20Ms,
            (SilkOnly, Wideband, Ms40) => Self::SilkWb40Ms,
            (SilkOnly, Wideband, Ms60) => Self::SilkWb60Ms,

            (Hybrid, SuperWideband, Ms10) => Self::HybridSwb10Ms,
            (Hybrid, SuperWideband, Ms20) => Self::HybridSwb20Ms,
            (Hybrid, Fullband, Ms10) => Self::HybridFb10Ms,
            (Hybrid, Fullband, Ms20) => Self::HybridFb20Ms,

            (CeltOnly, Narrowband, Ms2_5) => Self::CeltNb2_5Ms,
            (CeltOnly, Narrowband, Ms5) => Self::CeltNb5Ms,
            (CeltOnly, Narrowband, Ms10) => Self::CeltNb10Ms,
            (CeltOnly, Narrowband, Ms20) => Self::CeltNb20Ms,

            (CeltOnly, Wideband, Ms2_5) => Self::CeltWb2_5Ms,
            (CeltOnly, Wideband, Ms5) => Self::CeltWb5Ms,
            (CeltOnly, Wideband, Ms10) => Self::CeltWb10Ms,
            (CeltOnly, Wideband, Ms20) => Self::CeltWb20Ms,

            (CeltOnly, SuperWideband, Ms2_5) => Self::CeltSwb2_5Ms,
            (CeltOnly, SuperWideband, Ms5) => Self::CeltSwb5Ms,
            (CeltOnly, SuperWideband, Ms10) => Self::CeltSwb10Ms,
            (CeltOnly, SuperWideband, Ms20) => Self::CeltSwb20Ms,

            (CeltOnly, Fullband, Ms2_5) => Self::CeltFb2_5Ms,
            (CeltOnly, Fullband, Ms5) => Self::CeltFb5Ms,
            (CeltOnly, Fullband, Ms10) => Self::CeltFb10Ms,
            (CeltOnly, Fullband, Ms20) => Self::CeltFb20Ms,

            _ => return None,
        };
        Some(cfg)
    }

    pub fn from_parameters(
        mode: OpusMode,
        bandwidth: OpusBandwidth,
        frame_duration: OpusFrameDuration,
    ) -> OpusCodecResult<Self> {
        Self::from_parameters_opt(mode, bandwidth, frame_duration).ok_or(
            OpusCodecError::UnsupportedTocConfiguration {
                mode,
                bandwidth,
                frame_duration,
            },
        )
    }

    #[inline]
    pub const fn index(self) -> u8 {
        self as u8
    }

    #[inline]
    pub const fn parameters(self) -> (OpusMode, OpusBandwidth, OpusFrameDuration) {
        use OpusBandwidth::{Fullband, Mediumband, Narrowband, SuperWideband, Wideband};
        use OpusFrameDuration::{Ms2_5, Ms5, Ms10, Ms20, Ms40, Ms60};
        use OpusMode::{CeltOnly, Hybrid, SilkOnly};

        match self {
            Self::SilkNb10Ms => (SilkOnly, Narrowband, Ms10),
            Self::SilkNb20Ms => (SilkOnly, Narrowband, Ms20),
            Self::SilkNb40Ms => (SilkOnly, Narrowband, Ms40),
            Self::SilkNb60Ms => (SilkOnly, Narrowband, Ms60),

            Self::SilkMb10Ms => (SilkOnly, Mediumband, Ms10),
            Self::SilkMb20Ms => (SilkOnly, Mediumband, Ms20),
            Self::SilkMb40Ms => (SilkOnly, Mediumband, Ms40),
            Self::SilkMb60Ms => (SilkOnly, Mediumband, Ms60),

            Self::SilkWb10Ms => (SilkOnly, Wideband, Ms10),
            Self::SilkWb20Ms => (SilkOnly, Wideband, Ms20),
            Self::SilkWb40Ms => (SilkOnly, Wideband, Ms40),
            Self::SilkWb60Ms => (SilkOnly, Wideband, Ms60),

            Self::HybridSwb10Ms => (Hybrid, SuperWideband, Ms10),
            Self::HybridSwb20Ms => (Hybrid, SuperWideband, Ms20),
            Self::HybridFb10Ms => (Hybrid, Fullband, Ms10),
            Self::HybridFb20Ms => (Hybrid, Fullband, Ms20),

            Self::CeltNb2_5Ms => (CeltOnly, Narrowband, Ms2_5),
            Self::CeltNb5Ms => (CeltOnly, Narrowband, Ms5),
            Self::CeltNb10Ms => (CeltOnly, Narrowband, Ms10),
            Self::CeltNb20Ms => (CeltOnly, Narrowband, Ms20),

            Self::CeltWb2_5Ms => (CeltOnly, Wideband, Ms2_5),
            Self::CeltWb5Ms => (CeltOnly, Wideband, Ms5),
            Self::CeltWb10Ms => (CeltOnly, Wideband, Ms10),
            Self::CeltWb20Ms => (CeltOnly, Wideband, Ms20),

            Self::CeltSwb2_5Ms => (CeltOnly, SuperWideband, Ms2_5),
            Self::CeltSwb5Ms => (CeltOnly, SuperWideband, Ms5),
            Self::CeltSwb10Ms => (CeltOnly, SuperWideband, Ms10),
            Self::CeltSwb20Ms => (CeltOnly, SuperWideband, Ms20),

            Self::CeltFb2_5Ms => (CeltOnly, Fullband, Ms2_5),
            Self::CeltFb5Ms => (CeltOnly, Fullband, Ms5),
            Self::CeltFb10Ms => (CeltOnly, Fullband, Ms10),
            Self::CeltFb20Ms => (CeltOnly, Fullband, Ms20),
        }
    }

    #[inline]
    pub const fn mode(self) -> OpusMode {
        self.parameters().0
    }

    #[inline]
    pub const fn bandwidth(self) -> OpusBandwidth {
        self.parameters().1
    }

    #[inline]
    pub const fn frame_duration(self) -> OpusFrameDuration {
        self.parameters().2
    }
}

impl TryFrom<u8> for OpusTocConfig {
    type Error = OpusCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_index(value)
    }
}

impl From<OpusTocConfig> for u8 {
    #[inline]
    fn from(cfg: OpusTocConfig) -> Self {
        cfg.index()
    }
}

impl TryFrom<(OpusMode, OpusBandwidth, OpusFrameDuration)> for OpusTocConfig {
    type Error = OpusCodecError;

    #[inline]
    fn try_from(
        (mode, bandwidth, frame_duration): (OpusMode, OpusBandwidth, OpusFrameDuration),
    ) -> Result<Self, Self::Error> {
        Self::from_parameters(mode, bandwidth, frame_duration)
    }
}

impl From<OpusTocConfig> for (OpusMode, OpusBandwidth, OpusFrameDuration) {
    #[inline]
    fn from(cfg: OpusTocConfig) -> Self {
        cfg.parameters()
    }
}

/// Single-stream TOC channel mode bit (`s` bit in RFC 6716 §3.1: `0` = mono, `1` = stereo).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "opus.toc.stereo", spec = media_standards::RFC6716, clause = "3.1")]
pub enum OpusChannelMode {
    /// One coded channel.
    Mono = 0,
    /// Two coded channels.
    Stereo = 1,
}

impl OpusChannelMode {
    #[inline]
    pub const fn from_stereo_flag(stereo: bool) -> Self {
        if stereo { Self::Stereo } else { Self::Mono }
    }

    #[inline]
    pub const fn is_stereo(self) -> bool {
        matches!(self, Self::Stereo)
    }

    #[inline]
    pub const fn channels(self) -> NonZeroU8 {
        match self {
            Self::Mono => NonZeroU8::new(1).unwrap(),
            Self::Stereo => NonZeroU8::new(2).unwrap(),
        }
    }
}

/// 2-bit packet frame packing code (`c` bits `0..=3`, RFC 6716 §3.1).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "opus.toc.frame_count_code", spec = media_standards::RFC6716, clause = "3.1")]
pub enum OpusFrameCountCode {
    /// `0`: 1 frame in the packet.
    SingleFrame = 0,
    /// `1`: 2 frames in the packet, each with equal compressed size.
    TwoEqualFrames = 1,
    /// `2`: Two frames with the first frame length explicitly coded. Their sizes may be equal.
    #[inspect(label = "TwoVariableFrames", semantics = "3.2.4")]
    TwoDifferentFrames = 2,
    /// `3`: An arbitrary number of frames `M` (`1..=48`) signaled in byte 1.
    ArbitraryFrames = 3,
}

impl OpusFrameCountCode {
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        match bits & 0x03 {
            0 => Self::SingleFrame,
            1 => Self::TwoEqualFrames,
            2 => Self::TwoDifferentFrames,
            _ => Self::ArbitraryFrames,
        }
    }

    #[inline]
    pub const fn try_from_u8(val: u8) -> OpusCodecResult<Self> {
        match val {
            0 => Ok(Self::SingleFrame),
            1 => Ok(Self::TwoEqualFrames),
            2 => Ok(Self::TwoDifferentFrames),
            3 => Ok(Self::ArbitraryFrames),
            other => Err(OpusCodecError::InvalidFrameCountCode(other)),
        }
    }

    #[inline]
    pub const fn to_bits(self) -> u8 {
        self as u8
    }
}

impl TryFrom<u8> for OpusFrameCountCode {
    type Error = OpusCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<OpusFrameCountCode> for u8 {
    #[inline]
    fn from(code: OpusFrameCountCode) -> Self {
        code.to_bits()
    }
}

/// Table of Contents (TOC) byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "opus_toc", spec = media_standards::RFC6716, syntax = "3.1")]
#[wire_scope(
    bits,
    doc = "MSB-first bitfield grouping of the 1-byte Opus TOC into config (5 bits), stereo flag (1 bit), and frame count code (2 bits)."
)]
pub struct OpusToc {
    /// 5-bit configuration index (0..=31) selecting SILK, Hybrid, or CELT mode, audio bandwidth, and frame duration.
    #[wire(values = OpusTocConfig)]
    pub config: OpusTocConfig,
    /// 1-bit stereo flag (0 = mono, 1 = stereo) for this Opus stream.
    #[wire(rename = "s", values = OpusChannelMode)]
    pub channel_mode: OpusChannelMode,
    /// Frame packing code selecting one frame (0), two equal-size frames (1), two frames with an explicit first length (2) or a frame count byte (3).
    #[wire(rename = "c", values = OpusFrameCountCode)]
    pub frame_count_code: OpusFrameCountCode,
}

impl OpusToc {
    /// Decode all 8 bits of an RFC 6716 §3.1 TOC byte (infallible for all 256 byte values).
    #[inline]
    pub const fn from_byte(byte: u8) -> Self {
        let config = OpusTocConfig::from_low5_bits(byte >> 3);
        let channel_mode = OpusChannelMode::from_stereo_flag((byte & 0x04) != 0);
        let frame_count_code = OpusFrameCountCode::from_bits(byte & 0x03);
        Self {
            config,
            channel_mode,
            frame_count_code,
        }
    }

    /// Construct a validated [`OpusToc`] from semantic coding parameters.
    pub fn from_parameters(
        mode: OpusMode,
        bandwidth: OpusBandwidth,
        frame_duration: OpusFrameDuration,
        channel_mode: OpusChannelMode,
        frame_count_code: OpusFrameCountCode,
    ) -> OpusCodecResult<Self> {
        let config = OpusTocConfig::from_parameters(mode, bandwidth, frame_duration)?;
        Ok(Self {
            config,
            channel_mode,
            frame_count_code,
        })
    }

    #[inline]
    pub const fn with_frame_count_code(mut self, code: OpusFrameCountCode) -> Self {
        self.frame_count_code = code;
        self
    }

    /// Encode into a single RFC 6716 TOC byte.
    #[inline]
    pub const fn to_byte(self) -> u8 {
        (self.config.index() << 3)
            | ((self.channel_mode as u8) << 2)
            | self.frame_count_code.to_bits()
    }

    #[inline]
    pub const fn mode(self) -> OpusMode {
        self.config.mode()
    }

    #[inline]
    pub const fn bandwidth(self) -> OpusBandwidth {
        self.config.bandwidth()
    }

    #[inline]
    pub const fn frame_duration(self) -> OpusFrameDuration {
        self.config.frame_duration()
    }

    #[inline]
    pub const fn is_stereo(self) -> bool {
        self.channel_mode.is_stereo()
    }

    /// Non-zero number of channels signaled in this single Opus stream (`1` or `2`).
    #[inline]
    pub const fn channels(self) -> NonZeroU8 {
        self.channel_mode.channels()
    }
}

impl From<u8> for OpusToc {
    #[inline]
    fn from(byte: u8) -> Self {
        Self::from_byte(byte)
    }
}

impl From<OpusToc> for u8 {
    #[inline]
    fn from(toc: OpusToc) -> Self {
        toc.to_byte()
    }
}

impl WireInspect for OpusToc {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if !c.has_remaining() {
            return Err(OpusCodecError::EmptyPacket);
        }
        c.msb_fields::<1, _, _, OpusCodecError, _>(f.bits, |b| {
            let config = b.try_map_bits(f.config, 5, |v| {
                Ok::<_, OpusCodecError>(OpusTocConfig::from_low5_bits(v as u8))
            })?;
            let channel_mode = b.try_map_bit(f.channel_mode, |stereo| {
                Ok::<_, OpusCodecError>(OpusChannelMode::from_stereo_flag(stereo))
            })?;
            let frame_count_code = b.try_map_bits(f.frame_count_code, 2, |v| {
                Ok::<_, OpusCodecError>(OpusFrameCountCode::from_bits(v as u8))
            })?;
            Ok(Self {
                config,
                channel_mode,
                frame_count_code,
            })
        })
    }
}

impl WireDecode for OpusToc {
    type Error = OpusCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OpusToc {
    type Error = OpusCodecError;

    #[inline]
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.to_byte());
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        1
    }
}
