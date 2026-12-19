use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;

use crate::errors::RtpError;

#[derive(Debug, Error)]
pub enum RtpMpeg4Error {
    #[error("io error: {0}")]
    IoError(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid stream type: {0}")]
    InvalidStreamType(u8),
    #[error("invalid MPEG4-generic mode")]
    InvalidMode,
    #[error("generic mode is not supported")]
    UnsupportedGenericMode,
    #[error("missing MPEG4-generic fmtp key/value separator")]
    InvalidFmtp,
    #[error("invalid hexadecimal MPEG4-generic config")]
    InvalidConfig,
    #[error("invalid integer in MPEG4-generic {field}")]
    InvalidInteger {
        field: &'static str,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("invalid randomAccessIndication")]
    InvalidRandomAccess(#[source] std::str::ParseBoolError),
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
    #[error("Au header count {0} and au count {1} mismatch")]
    AuHeaderCountMissmatch(usize, usize),
    #[error("Rtp Error: {0}")]
    RtpError(#[from] RtpError),
    #[error("Packetize to RTP failed: {0}")]
    PacketizeToRtpFailed(String),
    #[error("Unexpected fragment packet: {0}")]
    UnexpectedFragmentPacket(String),
    #[error("aac codec error: {0}")]
    AACCodecError(#[from] codec_aac::errors::AACCodecError),
}

pub type RtpMpeg4Result<T> = Result<T, RtpMpeg4Error>;
