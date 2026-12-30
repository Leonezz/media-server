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
    #[error("{codec} fragment unfinished at RTP sequence {sequence}")]
    UnfinishedFragment { codec: &'static str, sequence: u16 },
    #[error("{codec} access unit missing RTP marker after sequence {sequence}")]
    MissingMarker { codec: &'static str, sequence: u16 },
    #[error("unexpected {codec} fragment at RTP sequence {sequence}")]
    FragmentMismatch { codec: &'static str, sequence: u16 },
    #[error("discarding suffix of access unit rejected at RTP sequence {sequence}")]
    RejectedPrefix { sequence: u16 },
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
    #[error("invalid {codec} RTP clock rate {clock_rate} Hz")]
    InvalidAudioClock {
        codec: &'static str,
        clock_rate: u64,
    },
    #[error("RFC 2250 supports MPEG-1 and MPEG-2, received MPEG-2.5")]
    UnsupportedMpaVersion,
    #[error("{codec} audio format does not match the frame")]
    AudioFormatMismatch { codec: &'static str },
    #[error("invalid MPA parameter {parameter}: {source}")]
    MpaFmtp {
        parameter: u32,
        source: wire_codec::TextFieldError,
    },
    #[error("unsupported MPA parameter {parameter}")]
    UnsupportedMpaParameter { parameter: u32 },
    #[error("invalid telephone-event parameter {index}: {source}")]
    TelephoneEventFmtp {
        index: u32,
        #[source]
        source: wire_codec::TextFieldError,
    },
    #[error("interleaved NAL unit has no decoding order number")]
    MissingDecodeOrderNumber,
    #[error("missing associated payload type in RTX parameters")]
    RtxMissingApt {
        origin: yams_diagnostics::SourceLocation,
    },
    #[error("invalid RTX parameter {parameter}: {source}")]
    RtxFmtp {
        parameter: u32,
        #[source]
        source: wire_codec::TextFieldError,
    },
    #[error("invalid FEC/RED packet: {0}")]
    FecPacket(&'static str),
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
    #[error("RTP payload field {field} is {value}, expected {min}..={max}")]
    PayloadField {
        field: &'static str,
        value: usize,
        min: usize,
        max: usize,
        origin: yams_diagnostics::SourceLocation,
    },
    #[error("rtp payload is empty")]
    EmptyPayload,
    #[error("Bad padding size: {0}")]
    BadPaddingSize(usize),
    #[error("unsupported RTP version {0}, expected 2")]
    InvalidVersion(u8),
    #[error("invalid RTP payload type {0}, expected 0..=127")]
    InvalidPayloadType(u8),
    #[error("expected negotiated RTP payload type {expected}, received {received}")]
    UnexpectedPayloadType { expected: u8, received: u8 },
    #[error("RTP audio drain exceeds {limit} frames")]
    AudioFrameLimit { limit: usize },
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
    #[error("truncated {field} at FCI byte {fci_offset}")]
    TruncatedTwcc {
        field: &'static str,
        fci_offset: usize,
        source: WireCodecError,
    },
    #[cfg(feature = "codecs")]
    #[context]
    #[error("Opus RTP packetization failed")]
    OpusPacketizationFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("Opus RTP sequence failed")]
    OpusSequenceFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("invalid in-band RTP audio frame")]
    InbandAudioFrame,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("invalid Opus SDP parameters")]
    OpusFmtpError,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("VP8 RTP sequence failed")]
    Vp8SequenceFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("VP8 RTP packetization failed")]
    Vp8PacketizationFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("invalid VP8 SDP parameters")]
    Vp8FmtpError,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("VP9 RTP sequence failed")]
    Vp9SequenceFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("VP9 RTP packetization failed")]
    Vp9PacketizationFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("invalid VP9 SDP parameters")]
    Vp9FmtpError,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("HEVC RTP sequence failed")]
    HevcSequenceFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("HEVC RTP packetization failed")]
    HevcPacketizationFailed,
    #[error("unsupported HEVC RTP payload type {kind}")]
    UnsupportedHevcPayload { kind: u8 },
    #[cfg(feature = "codecs")]
    #[context]
    #[error("invalid HEVC SDP parameters")]
    HevcFmtpError,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("invalid VVC SDP parameters")]
    VvcFmtpError,
    #[cfg(feature = "codecs")]
    #[error("invalid VVC NAL unit: {0}")]
    Vvc(#[from] codec_vvc::VvcCodecError),
    #[cfg(feature = "codecs")]
    #[error("unsupported or incomplete VVC RTP interleaving policy")]
    VvcInterleavingUnsupported,
    #[cfg(feature = "codecs")]
    #[error("VVC RTP needs at least {required} de-packetization bytes, declared {declared}")]
    VvcDepackBufferTooSmall { required: usize, declared: usize },
    #[cfg(feature = "codecs")]
    #[error("unsupported VVC RTP configuration: {0}")]
    VvcConfiguration(&'static str),
    #[cfg(feature = "codecs")]
    #[error("inconsistent or out-of-range VVC RTP presentation timestamp")]
    VvcPresentationTime,
    #[cfg(feature = "codecs")]
    #[error("waiting for a random access picture after a VVC RTP clock discontinuity")]
    VvcClockNeedsRefresh,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("AV1 RTP sequence failed")]
    Av1SequenceFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("AV1 RTP packetization failed")]
    Av1PacketizationFailed,
    #[cfg(feature = "codecs")]
    #[context]
    #[error("invalid AV1 SDP parameters")]
    Av1FmtpError,
    #[error("unsupported RTP encoding name ({bytes} bytes)")]
    UnsupportedEncodingName { bytes: usize },
    #[cfg(feature = "media-types")]
    #[error("unsupported video codec for rtp: {0:?}")]
    UnsupportedVideoCodec(VideoCodecCommon),
    #[cfg(feature = "media-types")]
    #[error("unsupported audio codec for rtp: {0:?}")]
    UnsupportedAudioCodec(AudioCodecCommon),
    #[cfg(feature = "codecs")]
    #[error("MPEG-TS format error: {0}")]
    MpegTs(#[from] mpegts_formats::MpegTsFormatError),
}

impl RtpError {
    #[track_caller]
    pub fn payload_field(
        field: &'static str,
        value: impl Into<usize>,
        min: usize,
        max: usize,
    ) -> Self {
        Self::PayloadField {
            field,
            value: value.into(),
            min,
            max,
            origin: yams_diagnostics::SourceLocation::caller(),
        }
    }
}

impl Diagnostic for RtpError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::MissingTimestamp { codec } => reason!("rtp.missing_timestamp", codec),
            Self::WrongPacketizer { expected } => reason!("rtp.wrong_packetizer", expected),
            Self::InvalidAudioClock { codec, clock_rate } => {
                reason!("rtp.audio_clock", codec, clock_rate)
            }
            Self::UnsupportedMpaVersion => reason!("rtp.mpa_version", version = "2.5"),
            Self::AudioFormatMismatch { codec } => reason!("rtp.audio_format_mismatch", codec),
            Self::MpaFmtp {
                parameter,
                ref source,
            } => source
                .diagnostic_or("rtp.mpa_fmtp")
                .field("parameter", parameter),
            Self::UnsupportedMpaParameter { parameter } => {
                reason!("rtp.unsupported_mpa_parameter", parameter)
            }
            Self::TelephoneEventFmtp { index, ref source } => source
                .diagnostic_or("rtp.telephone_event_fmtp")
                .field("index", index),
            Self::MissingDecodeOrderNumber => reason!("rtp.missing_don"),
            Self::RtxMissingApt { origin } => reason!("rtx.missing_apt").with_origin(origin),
            Self::RtxFmtp {
                parameter,
                ref source,
            } => source
                .diagnostic_or("rtx.invalid_parameter")
                .field("parameter", parameter),
            Self::FecPacket(_) => reason!("rtp.fec_packet"),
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
                ReassemblyError::UnfinishedFragment { codec, sequence } => {
                    reason!("rtp.unfinished_fragment", codec, sequence)
                }
                ReassemblyError::MissingMarker { codec, sequence } => {
                    reason!("rtp.missing_marker", codec, sequence)
                }
                ReassemblyError::FragmentMismatch { codec, sequence } => {
                    reason!("rtp.fragment_mismatch", codec, sequence)
                }
                ReassemblyError::RejectedPrefix { sequence } => {
                    reason!("rtp.rejected_prefix", sequence)
                }
            },
            Self::PayloadField {
                field,
                value,
                min,
                max,
                origin,
            } => reason!("rtp.payload_field", field, value, min, max).with_origin(origin),
            Self::EmptyPayload => reason!("rtp.empty_payload"),
            Self::BadPaddingSize(bytes) => reason!("rtp.padding", bytes),
            Self::InvalidVersion(version) => reason!("rtp.invalid_version", version),
            Self::InvalidPayloadType(pt) => reason!("rtp.invalid_payload_type", pt),
            Self::UnexpectedPayloadType { expected, received } => {
                reason!("rtp.unexpected_payload_type", expected, received)
            }
            Self::AudioFrameLimit { limit } => reason!("rtp.audio_frame_limit", limit),
            Self::TooManyCSRC => reason!("rtp.csrc_count"),
            Self::TooManyReportBlocks => reason!("rtcp.report_count"),
            Self::MTUTooSmall(mtu) => reason!("rtp.mtu", mtu),
            Self::PayloadTooLarge(bytes) => reason!("rtp.payload_length", bytes),
            Self::InvalidHeaderExtension(_) => reason!("rtp.header_extension"),
            Self::InvalidRtcpFeedback(_) => reason!("rtcp.feedback"),
            Self::TruncatedTwcc {
                field,
                fci_offset,
                ref source,
            } => source
                .diagnostic_or("rtcp.feedback")
                .field("field", field)
                .field("fci_offset", fci_offset),
            #[cfg(feature = "codecs")]
            Self::H264SequenceFailed(ref e) => e
                .diagnostic()
                .unwrap_or_else(|| reason!("rtp.sequence", codec = "h264")),
            #[cfg(feature = "codecs")]
            Self::H264PacketizationFailed(ref e) => e
                .diagnostic()
                .unwrap_or_else(|| reason!("rtp.packetize", codec = "h264")),
            #[cfg(feature = "codecs")]
            Self::Mpeg4SequenceFailed(ref e) => e
                .diagnostic()
                .unwrap_or_else(|| reason!("rtp.sequence", codec = "mpeg4")),
            #[cfg(feature = "codecs")]
            Self::Mpeg4PacketizationFailed(ref e) => e
                .diagnostic()
                .unwrap_or_else(|| reason!("rtp.packetize", codec = "mpeg4")),
            #[cfg(feature = "codecs")]
            Self::OpusPacketizationFailed(ref e) => e.diagnostic_or("rtp.opus_packetize"),
            #[cfg(feature = "codecs")]
            Self::OpusSequenceFailed(ref e) => e.diagnostic_or("rtp.opus_sequence"),
            #[cfg(feature = "codecs")]
            Self::InbandAudioFrame(ref e) => e.diagnostic_or("rtp.inband_audio"),
            #[cfg(feature = "codecs")]
            Self::OpusFmtpError(ref e) => e.diagnostic_or("rtp.opus_fmtp"),
            #[cfg(feature = "codecs")]
            Self::Vp8SequenceFailed(ref e) => e.diagnostic_or("rtp.vp8_sequence"),
            #[cfg(feature = "codecs")]
            Self::Vp8PacketizationFailed(ref e) => e.diagnostic_or("rtp.vp8_packetize"),
            #[cfg(feature = "codecs")]
            Self::Vp8FmtpError(ref e) => e.diagnostic_or("rtp.vp8_fmtp"),
            #[cfg(feature = "codecs")]
            Self::Vp9SequenceFailed(ref e) => e.diagnostic_or("rtp.vp9_sequence"),
            #[cfg(feature = "codecs")]
            Self::Vp9PacketizationFailed(ref e) => e.diagnostic_or("rtp.vp9_packetize"),
            #[cfg(feature = "codecs")]
            Self::Vp9FmtpError(ref e) => e.diagnostic_or("rtp.vp9_fmtp"),
            #[cfg(feature = "codecs")]
            Self::HevcSequenceFailed(ref e) => e.diagnostic_or("rtp.hevc_sequence"),
            #[cfg(feature = "codecs")]
            Self::HevcPacketizationFailed(ref e) => e.diagnostic_or("rtp.hevc_packetize"),
            Self::UnsupportedHevcPayload { kind } => reason!("rtp.hevc_unsupported_payload", kind),
            #[cfg(feature = "codecs")]
            Self::HevcFmtpError(ref e) => e.diagnostic_or("rtp.hevc_fmtp"),
            #[cfg(feature = "codecs")]
            Self::VvcFmtpError(ref e) => e.diagnostic_or("rtp.vvc_fmtp"),
            #[cfg(feature = "codecs")]
            Self::Vvc(ref e) => return e.diagnostic(),
            #[cfg(feature = "codecs")]
            Self::VvcInterleavingUnsupported => reason!("rtp.vvc_interleaving_unsupported"),
            #[cfg(feature = "codecs")]
            Self::VvcDepackBufferTooSmall { required, declared } => {
                reason!("rtp.vvc_depack_buffer", required, declared)
            }
            #[cfg(feature = "codecs")]
            Self::VvcConfiguration(feature) => reason!("rtp.vvc_configuration", feature),
            #[cfg(feature = "codecs")]
            Self::VvcPresentationTime => reason!("rtp.vvc_presentation_time"),
            #[cfg(feature = "codecs")]
            Self::VvcClockNeedsRefresh => reason!("rtp.vvc_clock_needs_refresh"),
            #[cfg(feature = "codecs")]
            Self::Av1SequenceFailed(ref e) => e.diagnostic_or("rtp.av1_sequence"),
            #[cfg(feature = "codecs")]
            Self::Av1PacketizationFailed(ref e) => e.diagnostic_or("rtp.av1_packetize"),
            #[cfg(feature = "codecs")]
            Self::Av1FmtpError(ref e) => e.diagnostic_or("rtp.av1_fmtp"),
            Self::UnsupportedEncodingName { bytes } => reason!("rtp.unsupported_encoding", bytes),
            #[cfg(feature = "media-types")]
            Self::UnsupportedVideoCodec(_) => reason!("rtp.unsupported_video"),
            #[cfg(feature = "media-types")]
            Self::UnsupportedAudioCodec(_) => reason!("rtp.unsupported_audio"),
            #[cfg(feature = "codecs")]
            Self::MpegTs(ref e) => return e.diagnostic(),
        })
    }
}

pub type RtpResult<T> = Result<T, RtpError>;
