use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum WebRtcClientError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("url parse error: {0}")]
    Url(#[from] url::ParseError),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),

    #[error("webrtc proto error: {0}")]
    Proto(#[from] webrtc_proto::errors::WebRtcProtoError),

    #[error("invalid remote session description")]
    InvalidRemoteSdp,

    #[error("invalid ICE restart response fragment")]
    InvalidIceRestartFragment,

    #[error("rtp format error: {0}")]
    RtpFormat(#[from] rtp_formats::errors::RtpError),

    #[error("rtp session error: {0}")]
    RtpSession(#[from] rtp_session::errors::RtpSessionError),

    #[error("rtp adapter error: {0}")]
    RtpAdapter(#[from] rtp_adapter::errors::RtpAdapterError),

    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },

    #[error("WHIP/WHEP 201 Created response missing Location header")]
    MissingLocationHeader,

    #[error("no supported video or audio media tracks negotiated")]
    NoSupportedMediaTracks,

    #[error("webrtc protocol error: {0}")]
    Protocol(String),

    #[error("webrtc client timed out waiting for {0}")]
    Timeout(&'static str),
}

pub type WebRtcClientResult<T> = Result<T, WebRtcClientError>;
