use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum CommentIssue {
    #[error("empty field name")]
    EmptyField,
    #[error("field name must be printable ASCII excluding '='")]
    InvalidField,
    #[error("missing '=' delimiter")]
    MissingDelimiter,
}

#[with_context]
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

    #[context]
    #[error("failed to decode OpusTags vendor")]
    ReadVendor,

    #[context]
    #[error("failed to decode OpusTags comment")]
    ReadComment,

    #[context]
    #[error("failed to encode OpusTags comment")]
    WriteComment,

    #[error("invalid OpusTags comment ({bytes} bytes): {issue}")]
    InvalidCommentTag {
        bytes: usize,
        #[source]
        issue: CommentIssue,
    },

    #[error("invalid R128 gain in comment {index} ({tag}, {bytes} bytes)")]
    InvalidR128GainTag {
        tag: &'static str,
        index: usize,
        bytes: usize,
        #[source]
        source: std::num::ParseIntError,
    },
}

impl Diagnostic for OpusCodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::ReadVendor(ref e) | Self::ReadComment(ref e) | Self::WriteComment(ref e) => {
                return e.diagnostic();
            }
            Self::EmptyPacket => reason!("opus.empty_packet"),
            Self::InvalidTocConfigIndex(index) => reason!("opus.toc_index", index),
            Self::InvalidFrameCountCode(code) => reason!("opus.frame_count_code", code),
            Self::OddCode1PayloadLength(bytes) => reason!("opus.code1_length", bytes),
            Self::FrameLengthTooLarge(bytes) => reason!("opus.frame_length", bytes),
            Self::InconsistentFramePacking { frame_count, .. } => {
                reason!("opus.packing", frame_count)
            }
            Self::InvalidCode3Packet(_) => reason!("opus.code3_packet"),
            Self::InvalidFrameCount(count) => reason!("opus.frame_count", count),
            Self::PacketDurationExceeds120Ms { total_samples_48k } => {
                reason!("opus.packet_duration", total_samples_48k)
            }
            Self::UnsupportedTocConfiguration { .. } => reason!("opus.toc_configuration"),
            Self::InvalidMagicSignature { expected } => reason!("opus.magic", expected),
            Self::UnsupportedVersion(version) => reason!("opus.version", version),
            Self::InvalidChannelCount(channels) => reason!("opus.channel_count", channels),
            Self::OutputGainOutOfRange(_) => reason!("opus.output_gain"),
            Self::InvalidChannelMapping { family, .. } => reason!("opus.channel_mapping", family),
            Self::InvalidCommentTag { issue, bytes } => {
                let code = match issue {
                    CommentIssue::EmptyField => "opus.empty_field",
                    CommentIssue::InvalidField => "opus.invalid_field",
                    CommentIssue::MissingDelimiter => "opus.missing_delimiter",
                };
                reason!(code, bytes)
            }
            Self::InvalidR128GainTag {
                tag, index, bytes, ..
            } => reason!("opus.r128_gain", tag, index, bytes),
        })
    }
}

pub type OpusCodecResult<T> = Result<T, OpusCodecError>;
