use stream_center::errors::StreamCenterError;
use thiserror::Error;
use webrtc_proto::errors::WebRtcProtoError;
use webrtc_signaling::WebRtcSignalingError;
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason, with_context};

#[with_context]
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
    #[error("rtp adapter error: {0}")]
    RtpAdapter(#[from] rtp_adapter::errors::RtpAdapterError),
    #[error("rtp format error: {0}")]
    RtpFormat(#[from] rtp_formats::errors::RtpError),
    #[error("rtp session error: {0}")]
    RtpSession(#[from] rtp_session::errors::RtpSessionError),
    #[error("stream center error: {0}")]
    StreamCenter(#[from] StreamCenterError),
    #[error("WebRTC transport failed")]
    Proto(#[from] WebRtcProtoError),
    #[context]
    #[error("invalid RTP format parameters")]
    MediaParameters,
    #[error("sdp negotiation error: {0}")]
    Negotiation(String),
    #[error("ice error: {0}")]
    Ice(String),
    #[error("session not found: {0}")]
    SessionNotFound(String),
}

impl Diagnostic for WebRtcServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(error) => error.diagnostic_or("webrtc.io"),
            Self::Proto(error) => error.diagnostic_or("webrtc.transport"),
            Self::Stun(error) => error.diagnostic_or("webrtc.stun"),
            Self::StreamCenter(error) => error.reason(),
            Self::Forbidden => reason!("webrtc.forbidden"),
            Self::Sdp(error) => error.diagnostic_or("webrtc.sdp"),
            Self::RtpAdapter(e) => e.diagnostic_or("webrtc.rtp_adapter"),
            Self::RtpFormat(error) => error.diagnostic_or("webrtc.rtp_format"),
            Self::RtpSession(error) => error.diagnostic_or("webrtc.rtp_session"),
            Self::MediaParameters(_) => reason!("webrtc.rtp_parameters"),
            Self::Negotiation(_) => reason!("webrtc.negotiation"),
            Self::Ice(_) => reason!("webrtc.ice"),
            Self::SessionNotFound(_) => reason!("webrtc.session_not_found"),
        })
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
        other => {
            let frame = frame!("webrtc.stream").with_reason(other.reason());
            ContextError::with_frame(other, frame).into_variant(WebRtcSignalingError::Internal)
        }
    }
}
