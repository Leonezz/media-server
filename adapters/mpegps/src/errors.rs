use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MpegPsAdapterError {
    #[error("MPEG-PS format error: {0}")]
    Format(#[from] mpegps_formats::MpegPsFormatError),
    #[error("wire error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("RTP format error: {0}")]
    Rtp(#[from] rtp_formats::errors::RtpError),
    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),
    #[error("H.264 codec error: {0}")]
    H264(#[from] codec_h264::errors::H264CodecError),
    #[error("HEVC codec error: {0}")]
    Hevc(#[from] codec_hevc::errors::HevcCodecError),
    #[error("AAC codec error: {0}")]
    Aac(#[from] codec_aac::errors::AACCodecError),
    #[error("demux buffer limit exceeded ({len} > {limit} bytes)")]
    BufferLimitExceeded { len: usize, limit: usize },
    #[error("MPEG-PS start code resync exceeded {limit} bytes")]
    ResyncLimitExceeded { limit: usize },
    #[error("truncated PS record at an access-unit boundary ({buffered} bytes buffered)")]
    TruncatedRecord { buffered: usize },
    #[error("timestamp conversion out of range")]
    TimestampOutOfRange,
    #[error("conflicting stream types for stream_id {stream_id:#04x} in MPEG-PS map")]
    ConflictingStreamType { stream_id: u8 },
    #[error("unsupported media codec for MPEG-PS muxing")]
    UnsupportedCodec,
    #[error("missing codec configuration before muxing {codec}")]
    MissingConfig { codec: &'static str },
    #[error("invalid RFC 4571 frame length {len} (max {max})")]
    InvalidRfc4571Length { len: usize, max: usize },
    #[error("invalid RTP max payload length {len}")]
    InvalidMaxPayloadLen { len: usize },
    #[error("corrupt ADTS frame at offset {offset}: {reason}")]
    CorruptAdts { offset: usize, reason: &'static str },
}

impl Diagnostic for MpegPsAdapterError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Format(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Rtp(ref e) => return e.diagnostic(),
            Self::CodecCommon(ref e) => return e.diagnostic(),
            Self::H264(ref e) => return e.diagnostic(),
            Self::Hevc(ref e) => return e.diagnostic(),
            Self::Aac(ref e) => return e.diagnostic(),
            Self::BufferLimitExceeded { len, limit } => {
                reason!("mpegps.buffer_limit", len, limit)
            }
            Self::ResyncLimitExceeded { limit } => reason!("mpegps.resync_limit", limit),
            Self::TruncatedRecord { buffered } => reason!("mpegps.truncated_record", buffered),
            Self::TimestampOutOfRange => reason!("mpegps.timestamp_range"),
            Self::ConflictingStreamType { stream_id } => {
                reason!("mpegps.conflicting_stream_type", stream_id)
            }
            Self::UnsupportedCodec => reason!("mpegps.unsupported_codec"),
            Self::MissingConfig { codec } => reason!("mpegps.missing_config", codec),
            Self::InvalidRfc4571Length { len, max } => reason!("mpegps.rfc4571_len", len, max),
            Self::InvalidMaxPayloadLen { len } => reason!("mpegps.max_payload_len", len),
            Self::CorruptAdts { offset, reason: r } => {
                reason!("mpegps.corrupt_adts", offset, detail = r)
            }
        })
    }
}

pub type MpegPsAdapterResult<T> = Result<T, MpegPsAdapterError>;
