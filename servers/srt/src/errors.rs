use srt_formats::SrtFormatError;
use srt_proto::SrtProtoError;
use stream_center::errors::StreamCenterError;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum SrtServerError {
    #[error("SRT server IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SRT wire format error: {0}")]
    Format(#[from] SrtFormatError),

    #[error("SRT protocol error: {0}")]
    Proto(#[from] SrtProtoError),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("MPEG-TS adapter error: {0}")]
    MpegTs(#[from] mpegts_adapter::MpegTsAdapterError),

    #[error("stream center error: {0}")]
    Center(#[from] StreamCenterError),

    #[error("invalid SRT server config: {0}")]
    InvalidConfig(&'static str),

    #[context]
    #[error("SRT server operation failed")]
    Context,
}

pub type SrtServerResult<T> = Result<T, SrtServerError>;

impl Diagnostic for SrtServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => reason!("srt.io", os_error = e.raw_os_error().unwrap_or(0)),
            Self::Format(ref e) => return e.diagnostic(),
            Self::Proto(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::MpegTs(ref e) => return e.diagnostic(),
            Self::Center(ref e) => return e.diagnostic(),
            Self::InvalidConfig(detail) => reason!("srt.invalid_config", detail),
            Self::Context(ref ctx) => return ctx.diagnostic(),
        })
    }
}
