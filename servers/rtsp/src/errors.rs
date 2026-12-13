use rtp_formats::errors::RtpError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RtspServerError {
    #[error("RTSP outbound queue limit exceeded")]
    OutputLimit,
    #[error("io error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("rtsp message error: {0}")]
    RtspMessageError(#[from] rtsp_formats::errors::RtspMessageError),
    #[error(transparent)]
    Parameters(#[from] server_utils::params::ParamError),
    #[error(transparent)]
    Authorization(#[from] server_utils::auth::AuthError),
    #[error("stream center error: {0}")]
    StreamCenterError(#[from] stream_center::errors::StreamCenterError),
    #[error("media publication failed: {0}")]
    Publish(#[from] stream_center::events::PublishError),
    #[error("sdp error: {0}")]
    SdpError(#[from] sdp_formats::errors::SDPError),
    #[error("rtp session error: {0}")]
    RtpSession(#[from] rtp_session::errors::RtpSessionError),
    #[error("rtp adapter error: {0}")]
    RtpAdapter(#[from] rtp_adapter::errors::RtpAdapterError),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid media description: {0}")]
    InvalidMediaDescription(String),
    #[error("invalid transport: {0}")]
    InvalidTransport(String),
    #[error("rtp packetize failed: {0}")]
    RtpPacketizeFailed(#[from] RtpError),
    #[error("gracefully exit")]
    GracefulExit,
}

pub type RtspServerResult<T> = Result<T, RtspServerError>;
