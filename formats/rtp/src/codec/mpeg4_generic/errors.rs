use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::errors::RtpError;

#[yams_diagnostics::with_context]
#[derive(Debug, Error)]
pub enum RtpMpeg4Error {
    #[error("io error: {0}")]
    IoError(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),
    #[error("expected codec configuration")]
    ExpectedConfiguration,
    #[error("invalid RTP {field} for PT {payload_type} at {clock_rate} Hz")]
    InvalidMapping {
        field: &'static str,
        payload_type: u8,
        clock_rate: u64,
    },
    #[error("invalid stream type: {0}")]
    InvalidStreamType(u8),
    #[error("invalid MPEG4-generic mode")]
    InvalidMode,
    #[error("generic mode is not supported")]
    UnsupportedGenericMode,
    #[error("missing MPEG4-generic fmtp key/value separator")]
    InvalidFmtp,
    #[context]
    #[error("invalid hexadecimal MPEG4-generic config")]
    InvalidConfig,
    #[context]
    #[error("invalid MPEG4-generic integer")]
    InvalidInteger,
    #[context]
    #[error("invalid randomAccessIndication")]
    InvalidRandomAccess,
    #[error("incompatible {mode} format parameters: {reason}")]
    IncompatibleFmtp {
        mode: super::parameters::mode::Mode,
        reason: &'static str,
    },
    #[error("Syntax error: {0}")]
    SyntaxError(String),
    #[error("Auxiliary data should be empty")]
    AuxiliaryDataEmpty,
    #[error("Access Unit is empty")]
    AccessUnitEmpty,
    #[error("Access Unit Fragment overread, expected {0} bytes, read {1} bytes instead")]
    AccessUnitOverread(usize, usize),
    #[error("missing access unit headers")]
    MissingAuHeaders,
    #[error("expected {expected} access unit headers, got {actual}")]
    AuHeaderCount { expected: usize, actual: usize },
    #[error("Rtp Error: {0}")]
    RtpError(#[from] RtpError),
    #[error("Packetize to RTP failed: {0}")]
    PacketizeToRtpFailed(String),
    #[error("fragmented AAC access unit is invalid")]
    InvalidFragment,
    #[error("fragmentation not negotiated")]
    FragmentationDisabled,
    #[error("aac codec error: {0}")]
    AACCodecError(#[from] codec_aac::errors::AACCodecError),
}

impl Diagnostic for RtpMpeg4Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::IoError(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::RtpError(ref e) => return e.diagnostic(),
            Self::CodecCommon(ref e) => return e.diagnostic(),
            Self::ExpectedConfiguration => reason!("rtp.expected_configuration"),
            Self::InvalidMapping {
                field,
                payload_type,
                clock_rate,
            } => {
                reason!("rtp.mapping", field, pt = payload_type, clock_rate)
            }
            Self::InvalidStreamType(stream_type) => reason!("rtp.mpeg4_stream_type", stream_type),
            Self::InvalidMode | Self::UnsupportedGenericMode => reason!("rtp.mpeg4_mode"),
            Self::InvalidFmtp | Self::IncompatibleFmtp { .. } => {
                reason!("rtp.fmtp", codec = "mpeg4-generic")
            }
            Self::InvalidConfig(ref e) => e.diagnostic_or("rtp.mpeg4_config"),
            Self::InvalidInteger(ref e) => e.diagnostic_or("rtp.mpeg4_integer"),
            Self::InvalidRandomAccess(ref e) => e.diagnostic_or("rtp.mpeg4_random_access"),
            Self::SyntaxError(_) => reason!("rtp.mpeg4_syntax"),
            Self::AuxiliaryDataEmpty => reason!("rtp.mpeg4_auxiliary"),
            Self::AccessUnitEmpty => reason!("rtp.empty_access_unit"),
            Self::AccessUnitOverread(expected, actual) => {
                reason!("rtp.access_unit_size", expected, actual)
            }
            Self::MissingAuHeaders => reason!("rtp.au_headers_missing"),
            Self::AuHeaderCount { expected, actual } => {
                reason!("rtp.au_header_count", expected, actual)
            }
            Self::PacketizeToRtpFailed(_) => reason!("rtp.packetize", codec = "mpeg4-generic"),
            Self::InvalidFragment => reason!("rtp.mpeg4_fragment"),
            Self::FragmentationDisabled => reason!("rtp.fragmentation_disabled"),
            Self::AACCodecError(ref e) => return e.diagnostic(),
        })
    }
}

pub type RtpMpeg4Result<T> = Result<T, RtpMpeg4Error>;
