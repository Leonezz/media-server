use std::{io, time::Duration};

use client_utils::errors::ClientUtilsError;
use rtp_adapter::errors::RtpAdapterError;
use rtp_formats::errors::RtpError;
use rtp_session::errors::RtpSessionError;
use rtsp_formats::{consts::status::RtspStatus, errors::RtspMessageError};
use thiserror::Error;
use yams_diagnostics::with_context;

#[with_context]
#[derive(Debug, Error)]
pub enum RtspClientError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("client utils error: {0}")]
    ClientUtils(#[from] ClientUtilsError),

    #[error("invalid rtsp url: {0}")]
    InvalidUrl(String),

    #[error("rtsp framing error: {0}")]
    RtspMessage(#[from] RtspMessageError),

    #[context]
    #[error("invalid RTSP session description")]
    ParseSdp,

    #[context]
    #[error("invalid RTSP track description")]
    SelectTrack,

    #[context]
    #[error("could not construct the RTSP session description")]
    BuildSdp,

    #[context]
    #[error("could not queue RTCP BYE")]
    Bye,

    #[error("rtp format error: {0}")]
    RtpFormat(#[from] RtpError),

    #[error("rtp session error: {0}")]
    RtpSession(#[from] RtpSessionError),

    #[error("rtp adapter error: {0}")]
    RtpAdapter(#[from] RtpAdapterError),

    #[error("rtsp protocol error: {0}")]
    Protocol(String),

    #[error("rtsp status error on {method}: {status:?}")]
    UnexpectedStatus {
        method: &'static str,
        status: RtspStatus,
    },

    #[error("rtsp authentication rejected on {method}: {detail}")]
    AuthenticationFailed {
        method: &'static str,
        detail: String,
    },

    #[error("rtsp unsupported transport on {method}: {detail}")]
    UnsupportedTransport {
        method: &'static str,
        detail: String,
    },

    #[error("no playable or publishable media tracks in SDP")]
    NoSupportedMediaTracks,

    #[error("unexpected EOF during {0}")]
    UnexpectedEof(&'static str),

    #[error("rtsp read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),

    #[error("rtsp write stall timeout after {0:?}")]
    WriteStallTimeout(Duration),
}

pub type RtspClientResult<T> = Result<T, RtspClientError>;
