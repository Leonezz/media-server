use rist_proto::RistProtoError;
use stream_center::errors::StreamCenterError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum RistServerError {
    #[error("RIST server IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("RIST protocol error: {0}")]
    Proto(#[from] RistProtoError),

    #[error("MPEG-TS adapter error: {0}")]
    MpegTs(#[from] mpegts_adapter::MpegTsAdapterError),

    #[error("stream center error: {0}")]
    Center(#[from] StreamCenterError),

    #[error("invalid RIST server config: {0}")]
    InvalidConfig(&'static str),

    #[context]
    #[error("RIST server operation failed")]
    Context,
}

pub type RistServerResult<T> = Result<T, RistServerError>;

impl Diagnostic for RistServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => reason!("rist.io", os_error = e.raw_os_error().unwrap_or(0)),
            Self::Proto(ref e) => return e.diagnostic(),
            Self::MpegTs(ref e) => return e.diagnostic(),
            Self::Center(ref e) => return e.diagnostic(),
            Self::InvalidConfig(detail) => reason!("rist.invalid_config", detail),
            Self::Context(ref ctx) => return ctx.diagnostic(),
        })
    }
}
