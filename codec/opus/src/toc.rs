//! RFC 6716 §3.1 Opus Table of Contents (TOC) byte parser and encoder.
//!
//! ```text
//!  0
//!  0 1 2 3 4 5 6 7
//! +-+-+-+-+-+-+-+-+
//! | config  |s| c |
//! +-+-+-+-+-+-+-+-+
//! ```

use std::fmt;
use std::time::Duration;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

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

/// 2-bit packet frame packing code (`c` bits `0..=3`, RFC 6716 §3.1).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpusFrameCountCode {
    /// `0`: 1 frame in the packet.
    SingleFrame = 0,
    /// `1`: 2 frames in the packet, each with equal compressed size.
    TwoEqualFrames = 1,
    /// `2`: 2 frames in the packet, with different compressed sizes.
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
    pub const fn to_bits(self) -> u8 {
        self as u8
    }
}

/// Parsed RFC 6716 §3.1 Table of Contents (TOC) byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpusToc {
    /// 5-bit configuration number (`0..=31`).
    pub config: u8,
    pub mode: OpusMode,
    pub bandwidth: OpusBandwidth,
    pub frame_duration: OpusFrameDuration,
    /// `s` bit: `false` = mono (`1` channel), `true` = stereo (`2` channels).
    pub stereo: bool,
    /// `c` bits (`0..=3`): packet frame packing code.
    pub frame_count_code: OpusFrameCountCode,
}

impl OpusToc {
    /// Decode all 8 bits of an RFC 6716 §3.1 TOC byte (infallible for all 256 byte values).
    #[inline]
    pub const fn from_byte(byte: u8) -> Self {
        let config = byte >> 3;
        let stereo = (byte & 0x04) != 0;
        let frame_count_code = OpusFrameCountCode::from_bits(byte & 0x03);
        let (mode, bandwidth, frame_duration) = decode_config_table(config);
        Self {
            config,
            mode,
            bandwidth,
            frame_duration,
            stereo,
            frame_count_code,
        }
    }

    /// Construct a validated [`OpusToc`] from semantic coding parameters.
    pub const fn from_parameters(
        mode: OpusMode,
        bandwidth: OpusBandwidth,
        frame_duration: OpusFrameDuration,
        stereo: bool,
        frame_count_code: OpusFrameCountCode,
    ) -> OpusCodecResult<Self> {
        let Some(config) = encode_config_table(mode, bandwidth, frame_duration) else {
            return Err(OpusCodecError::UnsupportedTocConfiguration {
                mode,
                bandwidth,
                frame_duration,
            });
        };
        Ok(Self {
            config,
            mode,
            bandwidth,
            frame_duration,
            stereo,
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
        ((self.config & 0x1F) << 3) | ((self.stereo as u8) << 2) | self.frame_count_code.to_bits()
    }

    /// Number of channels signaled in this single Opus stream (`1` or `2`).
    #[inline]
    pub const fn channels(self) -> u8 {
        if self.stereo { 2 } else { 1 }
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

impl WireDecode for OpusToc {
    type Error = OpusCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        if !reader.has_remaining() {
            return Err(OpusCodecError::EmptyPacket);
        }
        Ok(Self::from_byte(reader.read_u8()?))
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

/// Normative RFC 6716 §3.1 Table 2 lookup (`config 0..=31`).
const fn decode_config_table(config: u8) -> (OpusMode, OpusBandwidth, OpusFrameDuration) {
    use OpusBandwidth::{Fullband, Mediumband, Narrowband, SuperWideband, Wideband};
    use OpusFrameDuration::{Ms2_5, Ms5, Ms10, Ms20, Ms40, Ms60};
    use OpusMode::{CeltOnly, Hybrid, SilkOnly};

    match config & 0x1F {
        0 => (SilkOnly, Narrowband, Ms10),
        1 => (SilkOnly, Narrowband, Ms20),
        2 => (SilkOnly, Narrowband, Ms40),
        3 => (SilkOnly, Narrowband, Ms60),

        4 => (SilkOnly, Mediumband, Ms10),
        5 => (SilkOnly, Mediumband, Ms20),
        6 => (SilkOnly, Mediumband, Ms40),
        7 => (SilkOnly, Mediumband, Ms60),

        8 => (SilkOnly, Wideband, Ms10),
        9 => (SilkOnly, Wideband, Ms20),
        10 => (SilkOnly, Wideband, Ms40),
        11 => (SilkOnly, Wideband, Ms60),

        12 => (Hybrid, SuperWideband, Ms10),
        13 => (Hybrid, SuperWideband, Ms20),
        14 => (Hybrid, Fullband, Ms10),
        15 => (Hybrid, Fullband, Ms20),

        16 => (CeltOnly, Narrowband, Ms2_5),
        17 => (CeltOnly, Narrowband, Ms5),
        18 => (CeltOnly, Narrowband, Ms10),
        19 => (CeltOnly, Narrowband, Ms20),

        20 => (CeltOnly, Wideband, Ms2_5),
        21 => (CeltOnly, Wideband, Ms5),
        22 => (CeltOnly, Wideband, Ms10),
        23 => (CeltOnly, Wideband, Ms20),

        24 => (CeltOnly, SuperWideband, Ms2_5),
        25 => (CeltOnly, SuperWideband, Ms5),
        26 => (CeltOnly, SuperWideband, Ms10),
        27 => (CeltOnly, SuperWideband, Ms20),

        28 => (CeltOnly, Fullband, Ms2_5),
        29 => (CeltOnly, Fullband, Ms5),
        30 => (CeltOnly, Fullband, Ms10),
        _ => (CeltOnly, Fullband, Ms20),
    }
}

const fn encode_config_table(
    mode: OpusMode,
    bandwidth: OpusBandwidth,
    frame_duration: OpusFrameDuration,
) -> Option<u8> {
    use OpusBandwidth::{Fullband, Mediumband, Narrowband, SuperWideband, Wideband};
    use OpusFrameDuration::{Ms2_5, Ms5, Ms10, Ms20, Ms40, Ms60};
    use OpusMode::{CeltOnly, Hybrid, SilkOnly};

    let code = match (mode, bandwidth, frame_duration) {
        (SilkOnly, Narrowband, Ms10) => 0,
        (SilkOnly, Narrowband, Ms20) => 1,
        (SilkOnly, Narrowband, Ms40) => 2,
        (SilkOnly, Narrowband, Ms60) => 3,

        (SilkOnly, Mediumband, Ms10) => 4,
        (SilkOnly, Mediumband, Ms20) => 5,
        (SilkOnly, Mediumband, Ms40) => 6,
        (SilkOnly, Mediumband, Ms60) => 7,

        (SilkOnly, Wideband, Ms10) => 8,
        (SilkOnly, Wideband, Ms20) => 9,
        (SilkOnly, Wideband, Ms40) => 10,
        (SilkOnly, Wideband, Ms60) => 11,

        (Hybrid, SuperWideband, Ms10) => 12,
        (Hybrid, SuperWideband, Ms20) => 13,
        (Hybrid, Fullband, Ms10) => 14,
        (Hybrid, Fullband, Ms20) => 15,

        (CeltOnly, Narrowband, Ms2_5) => 16,
        (CeltOnly, Narrowband, Ms5) => 17,
        (CeltOnly, Narrowband, Ms10) => 18,
        (CeltOnly, Narrowband, Ms20) => 19,

        (CeltOnly, Wideband, Ms2_5) => 20,
        (CeltOnly, Wideband, Ms5) => 21,
        (CeltOnly, Wideband, Ms10) => 22,
        (CeltOnly, Wideband, Ms20) => 23,

        (CeltOnly, SuperWideband, Ms2_5) => 24,
        (CeltOnly, SuperWideband, Ms5) => 25,
        (CeltOnly, SuperWideband, Ms10) => 26,
        (CeltOnly, SuperWideband, Ms20) => 27,

        (CeltOnly, Fullband, Ms2_5) => 28,
        (CeltOnly, Fullband, Ms5) => 29,
        (CeltOnly, Fullband, Ms10) => 30,
        (CeltOnly, Fullband, Ms20) => 31,

        _ => return None,
    };
    Some(code)
}
