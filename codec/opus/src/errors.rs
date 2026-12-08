use thiserror::Error;
use wire_codec::WireCodecError;

#[derive(Debug, Error)]
pub enum OpusCodecError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("empty opus packet (missing mandatory RFC 6716 TOC byte)")]
    EmptyPacket,

    #[error("invalid RFC 6716 TOC 5-bit configuration index: {0} (must be 0..=31)")]
    InvalidTocConfigIndex(u8),

    #[error("invalid RFC 6716 2-bit frame count code: {0} (must be 0..=3)")]
    InvalidFrameCountCode(u8),

    #[error("odd payload byte count {0} in RFC 6716 Code 1 equal-size two-frame packet")]
    OddCode1PayloadLength(usize),

    #[error("opus internal frame length {0} exceeds RFC 6716 §3.2.1 1275-byte limit")]
    FrameLengthTooLarge(usize),

    #[error("inconsistent opus frame packing {packing:?} for {frame_count} frame(s): {reason}")]
    InconsistentFramePacking {
        packing: crate::packet::OpusFramePacking,
        frame_count: usize,
        reason: &'static str,
    },

    #[error("invalid RFC 6716 Code 3 packet: {0}")]
    InvalidCode3Packet(String),

    #[error("invalid opus frame count {0} (must be in 1..=48)")]
    InvalidFrameCount(usize),

    #[error(
        "opus packet duration {total_samples_48k} samples (@48kHz) exceeds RFC 6716 120ms maximum (5760 samples)"
    )]
    PacketDurationExceeds120Ms { total_samples_48k: u32 },

    #[error(
        "cannot map ({mode:?}, {bandwidth:?}, {frame_duration:?}) to a valid RFC 6716 TOC config"
    )]
    UnsupportedTocConfiguration {
        mode: crate::toc::OpusMode,
        bandwidth: crate::toc::OpusBandwidth,
        frame_duration: crate::toc::OpusFrameDuration,
    },

    #[error("invalid magic signature: expected '{expected}'")]
    InvalidMagicSignature { expected: &'static str },

    #[error("unsupported header version: {0:#04x}")]
    UnsupportedVersion(u8),

    #[error("invalid output channel count: {0} (must be 1..=255)")]
    InvalidChannelCount(u8),

    #[error("Q7.8 output gain {0} dB is out of representable i16 range (-128.0..128.0 dB)")]
    OutputGainOutOfRange(f64),

    #[error("invalid channel mapping (family {family}): {reason}")]
    InvalidChannelMapping { family: u8, reason: String },

    #[error("invalid RFC 7845 OpusTags comment '{comment}': {reason}")]
    InvalidCommentTag {
        comment: String,
        reason: &'static str,
    },

    #[error("invalid RFC 7845 R128 Q7.8 gain tag '{tag}={value}'")]
    InvalidR128GainTag { tag: &'static str, value: String },
}

pub type OpusCodecResult<T> = Result<T, OpusCodecError>;
