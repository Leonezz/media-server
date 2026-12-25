use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum Gb28181ClientError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("SIP format error: {0}")]
    SipFormat(#[from] sip_formats::SipFormatError),
    #[error("SIP protocol error: {0}")]
    SipProto(#[from] sip_proto::SipProtoError),
    #[error("MPEG-PS adapter error: {0}")]
    MpegPs(#[from] mpegps_adapter::MpegPsAdapterError),
    #[error("RTP format error: {0}")]
    Rtp(#[from] rtp_formats::errors::RtpError),
    #[error("wire error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("invalid GB/T 28181 target URL: {0}")]
    InvalidTarget(&'static str),
    #[error("SIP registration timed out")]
    RegisterTimeout,
    #[error("unexpected EOF waiting for SIP response")]
    UnexpectedEof,
}

impl Diagnostic for Gb28181ClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::SipFormat(ref e) => return e.diagnostic(),
            Self::SipProto(ref e) => return e.diagnostic(),
            Self::MpegPs(ref e) => return e.diagnostic(),
            Self::Rtp(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidTarget(detail) => reason!("gb28181.client_target", detail),
            Self::RegisterTimeout => reason!("gb28181.register_timeout"),
            Self::UnexpectedEof => reason!("gb28181.client_eof"),
        })
    }
}

pub type Gb28181ClientResult<T> = Result<T, Gb28181ClientError>;
