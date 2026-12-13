use server_utils::contracts::webrtc::WebRtcSignalingError;
use stream_center::errors::StreamCenterError;
use thiserror::Error;
use webrtc_proto::errors::WebRtcProtoError;

#[derive(Debug, Error)]
pub enum WebRtcServerError {
    #[error("authorization expired or out of scope")]
    Forbidden,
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
    StreamCenter(#[from] StreamCenterError),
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

impl From<WebRtcProtoError> for WebRtcServerError {
    fn from(err: WebRtcProtoError) -> Self {
        match err {
            WebRtcProtoError::Io(e) => Self::Io(e),
            WebRtcProtoError::Sdp(e) => Self::Sdp(e),
            WebRtcProtoError::Stun(e) => Self::Stun(e),
            WebRtcProtoError::RtpFormat(e) => Self::RtpFormat(e),
            WebRtcProtoError::Cert(msg) => Self::Cert(msg),
            WebRtcProtoError::Dtls(msg) => Self::Dtls(msg),
            WebRtcProtoError::Srtp(msg) => Self::Srtp(msg),
            WebRtcProtoError::Negotiation(msg) => Self::Negotiation(msg),
            WebRtcProtoError::Ice(msg) => Self::Ice(msg),
        }
    }
}

pub type WebRtcServerResult<T> = Result<T, WebRtcServerError>;

pub(crate) fn signaling_error(err: StreamCenterError) -> WebRtcSignalingError {
    match err {
        StreamCenterError::Closed | StreamCenterError::Busy => WebRtcSignalingError::Unavailable,
        StreamCenterError::DuplicateStream(id) => {
            WebRtcSignalingError::Conflict(format!("stream is already publishing: {id}"))
        }
        StreamCenterError::StreamNotFound(id) => {
            WebRtcSignalingError::NotFound(format!("stream not found: {id}"))
        }
        StreamCenterError::SubscriberNotFound(id) => {
            WebRtcSignalingError::NotFound(format!("subscriber not found: {id}"))
        }
        StreamCenterError::PublicationChanged
        | StreamCenterError::NegotiationStale
        | StreamCenterError::TrackUnavailable => WebRtcSignalingError::Conflict(
            "stream changed during negotiation, retry playback".into(),
        ),
        StreamCenterError::InvalidLayer(_) => {
            WebRtcSignalingError::BadRequest("invalid simulcast layer".into())
        }
        other => WebRtcSignalingError::Internal(other.to_string()),
    }
}
