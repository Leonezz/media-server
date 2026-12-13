use std::{io, string};

use thiserror::Error;

#[cfg(feature = "media-types")]
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use wire_codec::WireCodecError;

#[derive(Debug, Error)]
pub enum RtpError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("h264 sequence failed: {0}")]
    H264SequenceFailed(String),
    #[error("h264 packetization failed: {0}")]
    H264PacketizationFailed(String),
    #[error("mpeg4 sequence failed: {0}")]
    Mpeg4SequenceFailed(String),
    #[error("mpeg4 packetization failed: {0}")]
    Mpeg4PacketizationFailed(String),
    #[error("unknown rtcp payload type: {0}")]
    UnknownRtcpPayloadType(u8),
    #[error("wrong payload type: {0}")]
    WrongPayloadType(String),
    #[error("unknown sdes type: {0}")]
    UnknownSdesType(u8),
    #[error("sdes value too large, exceeds u8 length: {0}")]
    SDESValueTooLarge(String),
    #[error("bye reason too large, exceeds u8 length: {0}")]
    ByeReasonTooLarge(String),
    #[error("sdes packet has too many chunks, exceeds 31")]
    SDESTooManyChunks,
    #[error("invalid utf8 data: {0}")]
    InvalidUtf8(#[from] string::FromUtf8Error),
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
    #[error("RTP access unit exceeds the reassembly limit or contains a sequence gap")]
    IncompleteAccessUnit,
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
    #[error("unsupported rtp encoding name: {0}")]
    UnsupportedEncodingName(String),
    #[cfg(feature = "media-types")]
    #[error("unsupported video codec for rtp: {0:?}")]
    UnsupportedVideoCodec(VideoCodecCommon),
    #[cfg(feature = "media-types")]
    #[error("unsupported audio codec for rtp: {0:?}")]
    UnsupportedAudioCodec(AudioCodecCommon),
}

pub type RtpResult<T> = Result<T, RtpError>;
