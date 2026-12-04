use thiserror::Error;

#[derive(Debug, Error)]
pub enum WebRtcServerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sdp error: {0}")]
    Sdp(#[from] sdp_formats::errors::SDPError),
    #[error("stun error: {0}")]
    Stun(#[from] stun_formats::errors::StunMessageError),
    #[error("rtp format error: {0}")]
    RtpFormat(#[from] rtp_formats::errors::RtpError),
    #[error("rtp session error: {0}")]
    RtpSession(#[from] rtp_session::errors::RtpSessionError),
    #[error("stream center error: {0}")]
    StreamCenter(#[from] stream_center::errors::StreamCenterError),
    #[error("service bus error: {0}")]
    ServiceBus(#[from] server_utils::service_bus::errors::ServiceBusError),
    #[error("certificate generation error: {0}")]
    Cert(String),
    #[error("dtls error: {0}")]
    Dtls(String),
    #[error("srtp error: {0}")]
    Srtp(String),
    #[error("sdp negotiation error: {0}")]
    Negotiation(String),
    #[error("ice error: {0}")]
    Ice(String),
    #[error("session not found: {0}")]
    SessionNotFound(String),
}

pub type WebRtcServerResult<T> = Result<T, WebRtcServerError>;
