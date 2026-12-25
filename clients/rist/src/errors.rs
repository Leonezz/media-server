use client_utils::errors::ClientUtilsError;
use mpegts_adapter::MpegTsAdapterError;
use mpegts_client::MpegTsClientError;
use rist_formats::RistFormatError;
use rist_proto::RistProtoError;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum RistClientError {
    #[error("client utility error: {0}")]
    ClientUtils(#[from] ClientUtilsError),

    #[error("MPEG-TS client error: {0}")]
    MpegTsClient(#[from] MpegTsClientError),

    #[error("MPEG-TS adapter error: {0}")]
    MpegTsAdapter(#[from] MpegTsAdapterError),

    #[error("RIST protocol error: {0}")]
    Proto(#[from] RistProtoError),

    #[error("RIST format error: {0}")]
    Format(#[from] RistFormatError),

    #[error("RTP format error: {0}")]
    Rtp(#[from] rtp_formats::errors::RtpError),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("RIST IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid RIST target: {0}")]
    InvalidTarget(&'static str),

    #[error("RIST session closed")]
    Closed,

    #[context]
    #[error("RIST client operation failed")]
    Context,
}

pub type RistClientResult<T> = Result<T, RistClientError>;

impl Diagnostic for RistClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::ClientUtils(ref e) => e.reason(),
            Self::MpegTsClient(ref e) => return e.diagnostic(),
            Self::MpegTsAdapter(ref e) => return e.diagnostic(),
            Self::Proto(ref e) => return e.diagnostic(),
            Self::Format(ref e) => return e.diagnostic(),
            Self::Rtp(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Io(ref e) => reason!("rist_client.io", os_error = e.raw_os_error().unwrap_or(0)),
            Self::InvalidTarget(detail) => reason!("rist_client.invalid_target", detail),
            Self::Closed => reason!("rist_client.closed"),
            Self::Context(ref ctx) => return ctx.diagnostic(),
        })
    }
}
