use thiserror::Error;
use wire_codec::WireCodecError;

#[derive(Debug, Error)]
pub enum OpusCodecError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("empty opus packet (missing mandatory RFC 6716 TOC byte)")]
    EmptyPacket,

    #[error("odd payload byte count {0} in RFC 6716 Code 1 equal-size two-frame packet")]
    OddCode1PayloadLength(usize),

    #[error("opus internal frame length {0} exceeds RFC 6716 §3.2.1 1275-byte limit")]
    FrameLengthTooLarge(usize),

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

    #[error("unsupported header version: {0}")]
    UnsupportedVersion(u8),

    #[error("invalid output channel count: {0} (must be 1..=255)")]
    InvalidChannelCount(u8),

    #[error("invalid channel mapping (family {family}): {reason}")]
    InvalidChannelMapping { family: u8, reason: String },
}

pub type OpusCodecResult<T> = Result<T, OpusCodecError>;
