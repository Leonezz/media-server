use std::{io, str::Utf8Error};

use thiserror::Error;

#[cfg(feature = "media-types")]
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

/// The first reason the access unit became unusable. Later packets in
/// the rejected suffix report the same failure until a new boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReassemblyError {
    #[error("expected RTP sequence {expected}, received {received}")]
    SequenceGap { expected: u16, received: u16 },
    #[error("RTP access unit exceeds {limit} bytes ({bytes} received)")]
    ByteLimit { limit: usize, bytes: usize },
    #[error("RTP access unit exceeds {limit} packets ({packets} received)")]
    PacketLimit { limit: usize, packets: usize },
}

#[cfg_attr(feature = "codecs", yams_diagnostics::with_context)]
#[derive(Debug, Error)]
pub enum RtpError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[cfg(feature = "codecs")]
    #[context]
    #[error("H.264 RTP sequencing failed")]
    H264SequenceFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("H.264 RTP packetization failed")]
    H264PacketizationFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("MPEG4-generic RTP sequencing failed")]
    Mpeg4SequenceFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("MPEG4-generic RTP packetization failed")]
    Mpeg4PacketizationFailed,
    #[error("{codec} frame timestamp was not set")]
    MissingTimestamp { codec: &'static str },
    #[error("packetizer expected {expected} media")]
    WrongPacketizer { expected: &'static str },
    #[error("interleaved NAL unit has no decoding order number")]
    MissingDecodeOrderNumber,
    #[error("unknown rtcp payload type: {0}")]
    UnknownRtcpPayloadType(u8),
    #[error("wrong payload type: {0}")]
    WrongPayloadType(String),
    #[error("unknown sdes type: {0}")]
    UnknownSdesType(u8),
    #[error("sdes value too large, exceeds u8 length: {0}")]
    SDESValueTooLarge(usize),
    #[error("bye reason too large, exceeds u8 length: {0}")]
    ByeReasonTooLarge(usize),
    #[error("sdes packet has too many chunks, exceeds 31")]
    SDESTooManyChunks,
    #[error("invalid utf8 data: {0}")]
    InvalidUtf8(#[from] Utf8Error),
    #[error("invalid compound packet: empty")]
    EmptyRtcpCompoundPacket,
    #[error("invalid compound packet: the first rtcp packet must be sr or rr")]
    BadFirstPacketInRtcpCompound,
    #[error("invalid compound packet: missing cname")]
    MissingCnameInRtcpCompound,
    #[error("reduced-size feedback requires feedback packets, optionally preceded by reports")]
    InvalidReducedFeedback,
    #[error("RTCP count exceeds five bits: {0}")]
    InvalidRtcpCount(usize),
    #[error("RTCP packet length exceeds 65536 words")]
    RtcpPacketTooLong,
    #[error("RTCP loss report exceeds its wire range")]
    InvalidLossReport,
    #[error("only the last RTCP packet may be padded")]
    UnexpectedRtcpPadding,
    #[error("RTP reorder buffer exceeds its byte limit")]
    ReorderCapacity,
    #[error("incomplete RTP access unit: {0}")]
    IncompleteAccessUnit(#[from] ReassemblyError),
    #[error("rtp payload is empty")]
    EmptyPayload,
    #[error("Bad padding size: {0}")]
    BadPaddingSize(usize),
    #[error("unsupported RTP version {0}, expected 2")]
    InvalidVersion(u8),
    #[error("invalid RTP payload type {0}, expected 0..=127")]
    InvalidPayloadType(u8),
    #[error("too many CSRCs for an RTP header, exceeds 15")]
    TooManyCSRC,
    #[error("too many report blocks in a report packet, exceeds 31")]
    TooManyReportBlocks,

    #[error("MTU is too small: {0}")]
    MTUTooSmall(usize),
    #[error("payload too large, exceeds u16 length: {0}")]
    PayloadTooLarge(usize),
    #[error("invalid rtp header extension: {0}")]
    InvalidHeaderExtension(String),
    #[error("invalid rtcp feedback packet: {0}")]
    InvalidRtcpFeedback(String),
    #[error("opus packetization failed: {0}")]
    OpusPacketizationFailed(String),
    #[error("invalid opus sdp fmtp parameters: {0}")]
    OpusFmtpError(String),
    #[error("vp8 rtp descriptor/sequence error: {0}")]
    Vp8SequenceFailed(String),
    #[error("vp8 packetization failed: {0}")]
    Vp8PacketizationFailed(String),
    #[error("invalid vp8 sdp fmtp parameters: {0}")]
    Vp8FmtpError(String),
    #[error("vp9 rtp descriptor/sequence error: {0}")]
    Vp9SequenceFailed(String),
    #[error("vp9 packetization failed: {0}")]
    Vp9PacketizationFailed(String),
    #[error("invalid vp9 sdp fmtp parameters: {0}")]
    Vp9FmtpError(String),
    #[error("hevc rtp sequence error: {0}")]
    HevcSequenceFailed(String),
    #[error("hevc packetization failed: {0}")]
    HevcPacketizationFailed(String),
    #[error("invalid hevc sdp fmtp parameters: {0}")]
    HevcFmtpError(String),
    #[error("av1 rtp sequence error: {0}")]
    Av1SequenceFailed(String),
    #[error("av1 packetization failed: {0}")]
    Av1PacketizationFailed(String),
    #[error("invalid av1 sdp fmtp parameters: {0}")]
    Av1FmtpError(String),
    #[error("unsupported RTP encoding name ({bytes} bytes)")]
    UnsupportedEncodingName { bytes: usize },
    #[cfg(feature = "media-types")]
    #[error("unsupported video codec for rtp: {0:?}")]
    UnsupportedVideoCodec(VideoCodecCommon),
    #[cfg(feature = "media-types")]
    #[error("unsupported audio codec for rtp: {0:?}")]
    UnsupportedAudioCodec(AudioCodecCommon),
}

impl Diagnostic for RtpError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::MissingTimestamp { codec } => reason!("rtp.missing_timestamp", codec),
            Self::WrongPacketizer { expected } => reason!("rtp.wrong_packetizer", expected),
            Self::MissingDecodeOrderNumber => reason!("rtp.missing_don"),
            Self::UnknownRtcpPayloadType(pt) => reason!("rtcp.unknown_type", pt),
            Self::WrongPayloadType(_) => reason!("rtp.wrong_type"),
            Self::UnknownSdesType(kind) => reason!("rtcp.unknown_sdes", kind),
            Self::SDESValueTooLarge(bytes) => reason!("rtcp.sdes_length", bytes),
            Self::ByeReasonTooLarge(bytes) => reason!("rtcp.bye_length", bytes),
            Self::SDESTooManyChunks => reason!("rtcp.sdes_chunks"),
            Self::InvalidUtf8(e) => reason!("rtcp.invalid_utf8", valid_up_to = e.valid_up_to()),
            Self::EmptyRtcpCompoundPacket => reason!("rtcp.empty_compound"),
            Self::BadFirstPacketInRtcpCompound => reason!("rtcp.first_packet"),
            Self::MissingCnameInRtcpCompound => reason!("rtcp.missing_cname"),
            Self::InvalidReducedFeedback => reason!("rtcp.reduced_feedback"),
            Self::InvalidRtcpCount(count) => reason!("rtcp.count", count),
            Self::RtcpPacketTooLong => reason!("rtcp.packet_length"),
            Self::InvalidLossReport => reason!("rtcp.loss_report"),
            Self::UnexpectedRtcpPadding => reason!("rtcp.padding"),
            Self::ReorderCapacity => reason!("rtp.reorder_limit"),
            Self::IncompleteAccessUnit(cause) => match cause {
                ReassemblyError::SequenceGap { expected, received } => {
                    reason!("rtp.sequence_gap", expected, received)
                }
                ReassemblyError::ByteLimit { limit, bytes } => {
                    reason!("rtp.reassembly_bytes", limit, bytes)
                }
                ReassemblyError::PacketLimit { limit, packets } => {
                    reason!("rtp.reassembly_packets", limit, packets)
                }
            },
            Self::EmptyPayload => reason!("rtp.empty_payload"),
            Self::BadPaddingSize(bytes) => reason!("rtp.padding", bytes),
            Self::InvalidVersion(version) => reason!("rtp.invalid_version", version),
            Self::InvalidPayloadType(pt) => reason!("rtp.invalid_payload_type", pt),
            Self::TooManyCSRC => reason!("rtp.csrc_count"),
            Self::TooManyReportBlocks => reason!("rtcp.report_count"),
            Self::MTUTooSmall(mtu) => reason!("rtp.mtu", mtu),
            Self::PayloadTooLarge(bytes) => reason!("rtp.payload_length", bytes),
            Self::InvalidHeaderExtension(_) => reason!("rtp.header_extension"),
            Self::InvalidRtcpFeedback(_) => reason!("rtcp.feedback"),
            #[cfg(feature = "codecs")]
            Self::H264SequenceFailed(_) => reason!("rtp.sequence", codec = "h264"),
            #[cfg(feature = "codecs")]
            Self::H264PacketizationFailed(_) => reason!("rtp.packetize", codec = "h264"),
            #[cfg(feature = "codecs")]
            Self::Mpeg4SequenceFailed(_) => reason!("rtp.sequence", codec = "mpeg4"),
            #[cfg(feature = "codecs")]
            Self::Mpeg4PacketizationFailed(_) => reason!("rtp.packetize", codec = "mpeg4"),
            Self::OpusPacketizationFailed(_) => reason!("rtp.packetize", codec = "opus"),
            Self::OpusFmtpError(_) => reason!("rtp.fmtp", codec = "opus"),
            Self::Vp8SequenceFailed(_) => reason!("rtp.sequence", codec = "vp8"),
            Self::Vp8PacketizationFailed(_) => reason!("rtp.packetize", codec = "vp8"),
            Self::Vp8FmtpError(_) => reason!("rtp.fmtp", codec = "vp8"),
            Self::Vp9SequenceFailed(_) => reason!("rtp.sequence", codec = "vp9"),
            Self::Vp9PacketizationFailed(_) => reason!("rtp.packetize", codec = "vp9"),
            Self::Vp9FmtpError(_) => reason!("rtp.fmtp", codec = "vp9"),
            Self::HevcSequenceFailed(_) => reason!("rtp.sequence", codec = "hevc"),
            Self::HevcPacketizationFailed(_) => reason!("rtp.packetize", codec = "hevc"),
            Self::HevcFmtpError(_) => reason!("rtp.fmtp", codec = "hevc"),
            Self::Av1SequenceFailed(_) => reason!("rtp.sequence", codec = "av1"),
            Self::Av1PacketizationFailed(_) => reason!("rtp.packetize", codec = "av1"),
            Self::Av1FmtpError(_) => reason!("rtp.fmtp", codec = "av1"),
            Self::UnsupportedEncodingName { bytes } => reason!("rtp.unsupported_encoding", bytes),
            #[cfg(feature = "media-types")]
            Self::UnsupportedVideoCodec(_) => reason!("rtp.unsupported_video"),
            #[cfg(feature = "media-types")]
            Self::UnsupportedAudioCodec(_) => reason!("rtp.unsupported_audio"),
        })
    }
}

pub type RtpResult<T> = Result<T, RtpError>;
