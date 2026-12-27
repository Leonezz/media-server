use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum Gb28181ServerError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("SIP format error: {0}")]
    SipFormat(#[from] sip_formats::SipFormatError),
    #[error("SIP protocol error: {0}")]
    SipProto(#[from] sip_proto::SipProtoError),
    #[error("MPEG-PS adapter error: {0}")]
    MpegPs(#[from] mpegps_adapter::MpegPsAdapterError),
    #[error("authorization failed: {0}")]
    Auth(#[from] server_utils::auth::AuthError),
    #[error("stream center error: {0}")]
    StreamCenter(#[from] stream_center::errors::StreamCenterError),
    #[error("invalid stream identifier: {0}")]
    InvalidStream(#[from] stream_types::InvalidStreamValue),
    #[error("GB28181 registration expired during catalog query")]
    DeviceExpired,
    #[error("GB28181 device unregistered during catalog query")]
    DeviceUnregistered,
    #[error("GB28181 control channel closed")]
    ControlClosed,
    #[error("GB28181 command timed out")]
    Timeout,
    #[error("invalid configuration: {0}")]
    InvalidConfig(&'static str),
}

impl Diagnostic for Gb28181ServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::SipFormat(ref e) => return e.diagnostic(),
            Self::SipProto(ref e) => return e.diagnostic(),
            Self::MpegPs(ref e) => return e.diagnostic(),
            Self::Auth(ref e) => return e.diagnostic(),
            Self::StreamCenter(ref e) => return e.diagnostic(),
            Self::InvalidStream(_) => reason!("gb28181.invalid_stream"),
            Self::DeviceExpired => reason!("gb28181.device_expired"),
            Self::DeviceUnregistered => reason!("gb28181.device_unregistered"),
            Self::ControlClosed => reason!("gb28181.control_closed"),
            Self::Timeout => reason!("gb28181.timeout"),
            Self::InvalidConfig(detail) => reason!("gb28181.config", detail),
        })
    }
}

pub type Gb28181ServerResult<T> = Result<T, Gb28181ServerError>;
