use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MpegPsFormatError {
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid PS start code prefix (expected 00 00 01)")]
    InvalidStartCodePrefix,
    #[error("unexpected PS stream id {stream_id:#04x}")]
    UnexpectedStreamId { stream_id: u8 },
    #[error("invalid presence of {field} for stream {stream_id:#04x} (required: {required})")]
    StreamIdExtensionPresence {
        field: &'static str,
        stream_id: u8,
        required: bool,
    },
    #[error("invalid marker bit in {field} (got {value})")]
    InvalidMarker { field: &'static str, value: u8 },
    #[error("invalid program stream value {value} for {field}")]
    InvalidValue { field: &'static str, value: u64 },
    #[error("forbidden PTS/DTS flags 0b01")]
    ForbiddenPtsDtsFlags,
    #[error(
        "invalid PSM length {len} (expected {}..={})",
        crate::MIN_PSM_LENGTH,
        crate::MAX_PSM_LENGTH
    )]
    InvalidPsmLength { len: usize },
    #[error("PSM CRC-32 mismatch: expected {expected:#010x}, actual {actual:#010x}")]
    PsmCrcMismatch { expected: u32, actual: u32 },
    #[error("PES packet header length {header_len} exceeds packet length {packet_len}")]
    PesHeaderOverflow {
        header_len: usize,
        packet_len: usize,
    },
    #[error("unsupported unbounded PES length 0 for PS stream {stream_id:#04x}")]
    UnboundedPesLength { stream_id: u8 },
    #[error("invalid PS length {len} for {field}")]
    InvalidLength { field: &'static str, len: usize },
    #[error("trailing bytes ({remaining}) inside {field}")]
    TrailingBytes {
        field: &'static str,
        remaining: usize,
    },
}

impl Diagnostic for MpegPsFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref err) => return err.diagnostic(),
            Self::InvalidStartCodePrefix => reason!("mpegps.start_code_prefix"),
            Self::UnexpectedStreamId { stream_id } => reason!("mpegps.stream_id", stream_id),
            Self::StreamIdExtensionPresence {
                field,
                stream_id,
                required,
            } => {
                reason!("mpegps.extension_presence", field, stream_id, required)
            }
            Self::InvalidMarker { field, value } => reason!("mpegps.marker", field, value),
            Self::InvalidValue { field, value } => reason!("mpegps.value", field, value),
            Self::ForbiddenPtsDtsFlags => reason!("mpegps.pts_dts_flags"),
            Self::InvalidPsmLength { len } => reason!("mpegps.psm_length", len),
            Self::PsmCrcMismatch { expected, actual } => {
                reason!("mpegps.psm_crc", expected, actual)
            }
            Self::PesHeaderOverflow {
                header_len,
                packet_len,
            } => reason!("mpegps.pes_header_overflow", header_len, packet_len),
            Self::UnboundedPesLength { stream_id } => reason!("mpegps.unbounded_pes", stream_id),
            Self::InvalidLength { field, len } => reason!("mpegps.length", field, len),
            Self::TrailingBytes { field, remaining } => {
                reason!("mpegps.trailing_bytes", field, remaining)
            }
        })
    }
}

pub type MpegPsFormatResult<T> = Result<T, MpegPsFormatError>;

impl From<mpeg2_formats::TimestampError> for MpegPsFormatError {
    fn from(error: mpeg2_formats::TimestampError) -> Self {
        match error {
            mpeg2_formats::TimestampError::Wire(error) => Self::Wire(error),
            mpeg2_formats::TimestampError::InvalidMarker { field, value } => {
                Self::InvalidMarker { field, value }
            }
        }
    }
}
