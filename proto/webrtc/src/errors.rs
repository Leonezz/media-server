use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum WebRtcProtoError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("sdp error: {0}")]
    Sdp(#[from] sdp_formats::errors::SDPError),

    #[error("stun error: {0}")]
    Stun(#[from] stun_formats::errors::StunMessageError),

    #[error("rtp format error: {0}")]
    RtpFormat(#[from] rtp_formats::errors::RtpError),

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
}

pub type WebRtcProtoResult<T> = Result<T, WebRtcProtoError>;
