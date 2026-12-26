use client_utils::errors::ClientUtilsError;
use mpegts_adapter::MpegTsAdapterError;
use mpegts_client::MpegTsClientError;
use srt_formats::{SrtFormatError, SrtRejectReason};
use srt_proto::SrtProtoError;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum SrtClientError {
    #[error("client utility error: {0}")]
    ClientUtils(#[from] ClientUtilsError),

    #[error("MPEG-TS client error: {0}")]
    MpegTsClient(#[from] MpegTsClientError),

    #[error("MPEG-TS adapter error: {0}")]
    MpegTsAdapter(#[from] MpegTsAdapterError),

    #[error("SRT protocol error: {0}")]
    Proto(#[from] SrtProtoError),

    #[error("SRT format error: {0}")]
    Format(#[from] SrtFormatError),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("SRT IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid SRT target: {0}")]
    InvalidTarget(&'static str),

    #[error("SRT handshake rejected by peer: {reason:?}")]
    Rejected { reason: SrtRejectReason },

    #[error("SRT session closed")]
    Closed,
}

pub type SrtClientResult<T> = Result<T, SrtClientError>;

impl SrtClientError {
    pub fn reason_code_fallback(&self) -> &'static str {
        match self {
            Self::Io(_) => "srt_client.io",
            Self::InvalidTarget(_) => "srt_client.invalid_target",
            Self::Rejected { .. } => "srt_client.rejected",
            Self::Closed => "srt_client.closed",
            _ => "srt_client.error",
        }
    }
}

impl Diagnostic for SrtClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::ClientUtils(ref e) => e.reason(),
            Self::MpegTsClient(ref e) => return e.diagnostic(),
            Self::MpegTsAdapter(ref e) => return e.diagnostic(),
            Self::Proto(ref e) => return e.diagnostic(),
            Self::Format(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Io(ref e) => reason!("srt_client.io", os_error = e.raw_os_error().unwrap_or(0)),
            Self::InvalidTarget(detail) => reason!("srt_client.invalid_target", detail),
            Self::Rejected { reason: r } => reason!("srt_client.rejected", code = r.to_wire()),
            Self::Closed => reason!("srt_client.closed"),
        })
    }
}
