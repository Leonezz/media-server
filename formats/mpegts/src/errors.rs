use thiserror::Error;
use wire_codec::{FieldSpec, WireCodecError};
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum MpegTsFormatError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("invalid TS sync byte {actual:#04x}, expected 0x47")]
    SyncByte { actual: u8 },

    #[error("TS packet uses reserved adaptation_field_control 0b00")]
    ForbiddenAdaptationControl,

    #[error("adaptation_field_length {declared} is invalid (expected {expected})")]
    AdaptationFieldLength {
        declared: u8,
        expected: &'static str,
    },

    #[error("adaptation_field_extension_length {declared} exceeds remaining {remaining} bytes")]
    AdaptationExtensionLength { declared: u8, remaining: usize },

    #[error("adaptation_field private_data_length {declared} exceeds remaining {remaining} bytes")]
    AdaptationPrivateDataLength { declared: u8, remaining: usize },

    #[error("adaptation_field body needs {needed} bytes for {flag}, only {remaining} remain")]
    AdaptationFieldBodyTooShort {
        flag: &'static str,
        needed: usize,
        remaining: usize,
    },

    #[error("PCR base {value:#x} exceeds 33-bit range")]
    InvalidPcrBase { value: u64 },

    #[error("PCR extension {value} is outside 0..300")]
    InvalidPcrExtension { value: u16 },

    #[error("PID {value:#x} exceeds 13-bit range")]
    InvalidPid { value: u16 },

    #[error("PSI pointer_field {pointer} exceeds available {available} bytes")]
    PointerFieldOutOfBounds { pointer: u8, available: usize },

    #[error("PSI table_id {actual:#04x} does not match expected {expected:#04x}")]
    InvalidTableId { expected: u8, actual: u8 },

    #[error("PSI section_syntax_indicator must be 1 for table_id {table_id:#04x}")]
    InvalidSectionSyntaxIndicator { table_id: u8 },

    #[error("PSI section_length {declared} exceeds maximum {max}")]
    SectionLengthOutOfBounds { declared: u16, max: u16 },

    #[error("PSI section body length {actual} is too short for required fields and CRC")]
    SectionTooShort { actual: usize },

    #[error("PSI section body has {remaining} unconsumed trailing bytes")]
    SectionTrailingBytes { remaining: usize },

    #[error("PSI descriptor_length {declared} exceeds remaining {remaining} bytes")]
    DescriptorLengthOutOfBounds { declared: u8, remaining: usize },

    #[error("invalid PSI descriptor {field} value {value}: {reason}")]
    InvalidDescriptorField {
        field: &'static str,
        value: u64,
        reason: &'static str,
    },

    #[error("invalid VVC program {field} value {value}: {reason}")]
    InvalidVvcProgram {
        field: &'static str,
        value: u64,
        reason: &'static str,
    },

    #[error("PSI program_info_length {declared} exceeds available {available} bytes")]
    ProgramInfoLengthOutOfBounds { declared: u16, available: usize },

    #[error("PSI es_info_length {declared} exceeds available {available} bytes")]
    EsInfoLengthOutOfBounds { declared: u16, available: usize },

    #[error("PSI CRC-32 mismatch: expected {expected:#010x}, calculated {calculated:#010x}")]
    CrcMismatch { expected: u32, calculated: u32 },

    #[error("invalid PES start code prefix {actual:02x?}, expected [00, 00, 01]")]
    PesStartCode { actual: [u8; 3] },

    #[error("invalid PES marker or timestamp guard bits")]
    PesMarkerBits,

    #[error("PES uses forbidden pts_dts_flags 0b01")]
    ForbiddenPtsDtsFlags,

    #[error("PES header_data_length {header_data_len} exceeds packet_length {packet_len}")]
    PesHeaderLengthOutOfBounds {
        header_data_len: u8,
        packet_len: u16,
    },

    #[error("PES optional header needs {needed} bytes but header_data_length is {declared}")]
    PesOptionalFieldsTruncated { needed: usize, declared: u8 },

    #[error(
        "PES packet length 0 is only permitted for video stream_id 0xe0..=0xef, got {stream_id:#04x}"
    )]
    UnboundedNonVideoPes { stream_id: u8 },

    #[error("invalid Opus TS control header syncword {actual:#05x}, expected 0x3ff")]
    OpusSyncword { actual: u16 },

    #[error("invalid Opus TS control header: {0}")]
    OpusHeaderInvalid(&'static str),

    #[error("TS packet payload ({actual} bytes) exceeds maximum {max} bytes")]
    PayloadOverflow { actual: usize, max: usize },

    #[error("TS packet field out of range: {0}")]
    FieldOutOfRange(&'static str),
}

pub type MpegTsFormatResult<T> = Result<T, MpegTsFormatError>;

impl MpegTsFormatError {
    pub(crate) fn descriptor_field(
        field: FieldSpec,
        value: impl Into<u64>,
        reason: &'static str,
    ) -> Self {
        Self::InvalidDescriptorField {
            field: field.descriptor().name,
            value: value.into(),
            reason,
        }
    }

    #[inline]
    pub fn is_truncated(&self) -> bool {
        matches!(self, Self::Wire(WireCodecError::UnexpectedEof { .. }))
    }

    #[inline]
    pub fn is_sync_loss(&self) -> bool {
        matches!(self, Self::SyncByte { .. })
    }
}

impl Diagnostic for MpegTsFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref error) => return error.diagnostic(),
            Self::SyncByte { actual } => reason!("mpegts.sync_byte", actual),
            Self::ForbiddenAdaptationControl => reason!("mpegts.forbidden_afc"),
            Self::AdaptationFieldLength { declared, .. } => {
                reason!("mpegts.adaptation_length", declared)
            }
            Self::AdaptationExtensionLength {
                declared,
                remaining,
            } => reason!("mpegts.adaptation_ext_length", declared, remaining),
            Self::AdaptationPrivateDataLength {
                declared,
                remaining,
            } => reason!("mpegts.adaptation_private_len", declared, remaining),
            Self::AdaptationFieldBodyTooShort {
                flag,
                needed,
                remaining,
            } => reason!("mpegts.adaptation_body_short", flag, needed, remaining),
            Self::InvalidPcrBase { value } => reason!("mpegts.pcr_base", value),
            Self::InvalidPcrExtension { value } => reason!("mpegts.pcr_extension", value),
            Self::InvalidPid { value } => reason!("mpegts.invalid_pid", value),
            Self::PointerFieldOutOfBounds { pointer, available } => {
                reason!("mpegts.pointer_field", pointer, available)
            }
            Self::InvalidTableId { expected, actual } => {
                reason!("mpegts.table_id", expected, actual)
            }
            Self::InvalidSectionSyntaxIndicator { table_id } => {
                reason!("mpegts.section_syntax_indicator", table_id)
            }
            Self::SectionLengthOutOfBounds { declared, max } => {
                reason!("mpegts.section_length", declared, max)
            }
            Self::SectionTooShort { actual } => reason!("mpegts.section_too_short", actual),
            Self::SectionTrailingBytes { remaining } => {
                reason!("mpegts.section_trailing", remaining)
            }
            Self::DescriptorLengthOutOfBounds {
                declared,
                remaining,
            } => reason!("mpegts.descriptor_length", declared, remaining),
            Self::InvalidDescriptorField { field, value, .. } => {
                reason!("mpegts.descriptor_field", field, value)
            }
            Self::InvalidVvcProgram { field, value, .. } => {
                reason!("mpegts.vvc_program", field, value)
            }
            Self::ProgramInfoLengthOutOfBounds {
                declared,
                available,
            } => reason!("mpegts.program_info_length", declared, available),
            Self::EsInfoLengthOutOfBounds {
                declared,
                available,
            } => reason!("mpegts.es_info_length", declared, available),
            Self::CrcMismatch {
                expected,
                calculated,
            } => reason!("mpegts.crc_mismatch", expected, calculated),
            Self::PesStartCode { .. } => reason!("mpegts.pes_start_code"),
            Self::PesMarkerBits => reason!("mpegts.pes_marker_bits"),
            Self::ForbiddenPtsDtsFlags => reason!("mpegts.forbidden_pts_dts_flags"),
            Self::PesHeaderLengthOutOfBounds {
                header_data_len,
                packet_len,
            } => reason!("mpegts.pes_header_length", header_data_len, packet_len),
            Self::PesOptionalFieldsTruncated { needed, declared } => {
                reason!("mpegts.pes_optional_truncated", needed, declared)
            }
            Self::UnboundedNonVideoPes { stream_id } => {
                reason!("mpegts.unbounded_non_video_pes", stream_id)
            }
            Self::OpusSyncword { actual } => reason!("mpegts.opus_syncword", actual),
            Self::OpusHeaderInvalid(_) => reason!("mpegts.opus_header_invalid"),
            Self::PayloadOverflow { actual, max } => {
                reason!("mpegts.payload_overflow", actual, max)
            }
            Self::FieldOutOfRange(_) => reason!("mpegts.field_out_of_range"),
        })
    }
}

impl From<mpeg2_formats::TimestampError> for MpegTsFormatError {
    fn from(error: mpeg2_formats::TimestampError) -> Self {
        match error {
            mpeg2_formats::TimestampError::Wire(error) => Self::Wire(error),
            mpeg2_formats::TimestampError::InvalidMarker { .. } => Self::PesMarkerBits,
        }
    }
}
