use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MpegTsAdapterError {
    #[error("mpegts format error: {0}")]
    Format(#[from] mpegts_formats::MpegTsFormatError),

    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),

    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),

    #[error("h264 codec error: {0}")]
    H264(#[from] codec_h264::errors::H264CodecError),

    #[error("hevc codec error: {0}")]
    Hevc(#[from] codec_hevc::errors::HevcCodecError),

    #[error("unsupported VVC transport on PID {pid:#06x}: {reason}")]
    UnsupportedVvc { pid: u16, reason: &'static str },

    #[error("aac codec error: {0}")]
    Aac(#[from] codec_aac::errors::AACCodecError),

    #[error("mp3 codec error: {0}")]
    Mp3(#[from] codec_mp3::Mp3Error),

    #[error("ac3 codec error: {0}")]
    Ac3(#[from] codec_ac3::Ac3Error),

    #[error("opus codec error: {0}")]
    Opus(#[from] codec_opus::errors::OpusCodecError),

    #[context]
    #[error("could not decode MPEG-TS PSI table")]
    DecodePsi,

    #[context]
    #[error("could not decode MPEG-TS PES packet")]
    DecodePes,

    #[context]
    #[error("could not decode MPEG-TS video access unit")]
    DecodeVideoAccessUnit,

    #[context]
    #[error("could not decode MPEG-TS audio access unit")]
    DecodeAudioAccessUnit,

    #[context]
    #[error("could not encode MPEG-TS video access unit")]
    EncodeVideoAccessUnit,

    #[context]
    #[error("could not encode MPEG-TS audio access unit")]
    EncodeAudioAccessUnit,

    #[error("unsupported video codec for MPEG-TS: {0:?}")]
    UnsupportedVideoCodec(VideoCodecCommon),

    #[error("unsupported audio codec for MPEG-TS: {0:?}")]
    UnsupportedAudioCodec(AudioCodecCommon),

    #[error("missing required codec configuration before media delivery: {0}")]
    MissingCodecConfig(&'static str),

    #[error("TS continuity discontinuity on PID {pid:#06x}: expected {expected}, got {actual}")]
    ContinuityDiscontinuity { pid: u16, expected: u8, actual: u8 },

    #[error("PES packet budget exceeded on PID {pid:#06x}: {packets} > {max_packets}")]
    PesPacketBudgetExceeded {
        pid: u16,
        packets: usize,
        max_packets: usize,
    },

    #[error("PES byte budget exceeded on PID {pid:#06x}: {bytes} > {max_bytes}")]
    PesByteBudgetExceeded {
        pid: u16,
        bytes: usize,
        max_bytes: usize,
    },

    #[error("PSI section byte budget exceeded on PID {pid:#06x}: {bytes} > {max_bytes}")]
    PsiSectionBudgetExceeded {
        pid: u16,
        bytes: usize,
        max_bytes: usize,
    },

    #[error("TS packet payload ({bytes} bytes) exceeds total demux buffer budget ({max_bytes})")]
    TotalBufferBudgetExceeded { bytes: usize, max_bytes: usize },

    #[error("TS transport error indicator set on PID {pid:#06x}")]
    TransportError { pid: u16 },

    #[error("scrambled MPEG-TS stream is not supported on PID {pid:#06x}")]
    ScrambledStreamUnsupported { pid: u16 },

    #[error("MPEG-TS timestamp arithmetic overflow or out of range")]
    TimestampOutOfRange,

    #[error("truncated MPEG-TS stream at EOF on PID {pid:#06x} ({buffered_bytes} buffered bytes)")]
    TruncatedAtEof { pid: u16, buffered_bytes: usize },

    #[error("conflicting declarations for elementary PID {pid:#06x} in program {program}")]
    ConflictingElementaryPid { program: u16, pid: u16 },

    #[error("no supported elementary streams found in MPEG-TS PMT")]
    NoSupportedElementaryStreams,

    #[error("invalid mux configuration: {0}")]
    InvalidConfig(&'static str),
}

pub type MpegTsAdapterResult<T> = Result<T, MpegTsAdapterError>;

impl MpegTsAdapterError {
    pub fn is_truncated(&self) -> bool {
        matches!(self, Self::TruncatedAtEof { .. })
            || matches!(self, Self::Format(err) if err.is_truncated())
    }
}

impl Diagnostic for MpegTsAdapterError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Format(ref error) => return error.diagnostic(),
            Self::Wire(ref error) => return error.diagnostic(),
            Self::CodecCommon(ref error) => return error.diagnostic(),
            Self::H264(ref error) => return error.diagnostic(),
            Self::Hevc(ref error) => return error.diagnostic(),
            Self::UnsupportedVvc { pid, reason } => reason!("mpegts.unsupported_vvc", pid, reason),
            Self::Aac(ref error) => return error.diagnostic(),
            Self::Mp3(ref error) => return error.diagnostic(),
            Self::Ac3(ref error) => return error.diagnostic(),
            Self::Opus(ref error) => return error.diagnostic(),
            Self::DecodePsi(ref error)
            | Self::DecodePes(ref error)
            | Self::DecodeVideoAccessUnit(ref error)
            | Self::DecodeAudioAccessUnit(ref error)
            | Self::EncodeVideoAccessUnit(ref error)
            | Self::EncodeAudioAccessUnit(ref error) => return error.diagnostic(),
            Self::UnsupportedVideoCodec(_) => reason!("mpegts.unsupported_video_codec"),
            Self::UnsupportedAudioCodec(_) => reason!("mpegts.unsupported_audio_codec"),
            Self::MissingCodecConfig(_) => reason!("mpegts.missing_codec_config"),
            Self::ContinuityDiscontinuity {
                pid,
                expected,
                actual,
            } => reason!("mpegts.cc_discontinuity", pid, expected, actual),
            Self::PesPacketBudgetExceeded {
                pid,
                packets,
                max_packets,
            } => reason!("mpegts.pes_packet_budget", pid, packets, max_packets),
            Self::PesByteBudgetExceeded {
                pid,
                bytes,
                max_bytes,
            } => reason!("mpegts.pes_byte_budget", pid, bytes, max_bytes),
            Self::PsiSectionBudgetExceeded {
                pid,
                bytes,
                max_bytes,
            } => reason!("mpegts.psi_byte_budget", pid, bytes, max_bytes),
            Self::TotalBufferBudgetExceeded { bytes, max_bytes } => {
                reason!("mpegts.total_buffer_budget", bytes, max_bytes)
            }
            Self::TransportError { pid } => reason!("mpegts.transport_error", pid),
            Self::ScrambledStreamUnsupported { pid } => {
                reason!("mpegts.scrambled_unsupported", pid)
            }
            Self::TimestampOutOfRange => reason!("mpegts.timestamp_out_of_range"),
            Self::TruncatedAtEof {
                pid,
                buffered_bytes,
            } => reason!("mpegts.truncated_eof", pid, buffered_bytes),
            Self::ConflictingElementaryPid { program, pid } => {
                reason!("mpegts.conflicting_elementary_pid", program, pid)
            }
            Self::NoSupportedElementaryStreams => reason!("mpegts.no_supported_streams"),
            Self::InvalidConfig(_) => reason!("mpegts.invalid_config"),
        })
    }
}
