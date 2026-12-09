use std::{io, time::Duration};

use client_utils::errors::ClientUtilsError;
use rtp_adapter::errors::RtpAdapterError;
use rtp_formats::{codec::mpeg4_generic::errors::RtpMpeg4Error, errors::RtpError};
use rtp_session::errors::RtpSessionError;
use rtsp_formats::{consts::status::RtspStatus, errors::RtspMessageError};
use sdp_formats::errors::SDPError;
use thiserror::Error;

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

    #[error("sdp error: {0}")]
    Sdp(#[from] SDPError),

    #[error("rtp format error: {0}")]
    RtpFormat(#[from] RtpError),

    #[error("rtp mpeg4 fmtp error: {0}")]
    RtpMpeg4(#[from] RtpMpeg4Error),

    #[error("rtp session error: {0}")]
    RtpSession(#[from] RtpSessionError),

    #[error("rtp adapter error: {0}")]
    RtpAdapter(#[from] RtpAdapterError),

    #[error("rtsp protocol error: {0}")]
    Protocol(String),

    #[error("rtsp status error on {method}: {status:?} ({detail})")]
    UnexpectedStatus {
        method: &'static str,
        status: RtspStatus,
        detail: String,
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

    #[error("rtsp connect timeout after {0:?}")]
    ConnectTimeout(Duration),

    #[error("rtsp read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),

    #[error("rtsp write stall timeout after {0:?}")]
    WriteStallTimeout(Duration),
}

pub type RtspClientResult<T> = Result<T, RtspClientError>;
