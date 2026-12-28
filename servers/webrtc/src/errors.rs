use codec_common::audio::AudioCodecCommon;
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
    #[error("the requested source tracks have not been announced yet")]
    TracksPending,
    #[error("WHEP media requires a nominated ICE path and established SRTP")]
    MediaNotReady,
    #[error("sdp negotiation error: {0}")]
    Negotiation(String),
    #[error("WHEP cannot deliver the requested {0:?} audio track")]
    UnsupportedWhepAudio(AudioCodecCommon),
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
            Self::TracksPending => reason!("webrtc.tracks_pending"),
            Self::MediaNotReady => reason!("webrtc.media_not_ready"),
            Self::Negotiation(_) => reason!("webrtc.negotiation"),
            Self::UnsupportedWhepAudio(codec) => reason!(
                "webrtc.unsupported_whep_audio",
                codec = codec.get_codec_name()
            ),
            Self::Ice(_) => reason!("webrtc.ice"),
            Self::SessionNotFound(_) => reason!("webrtc.session_not_found"),
        })
    }
}

pub type WebRtcServerResult<T> = Result<T, WebRtcServerError>;

/// MPA and AC-3 can use RTSP's RTP transport, but are not negotiated by WHEP.
pub(crate) fn check_whep_audio(codec: AudioCodecCommon) -> WebRtcServerResult<()> {
    match codec {
        AudioCodecCommon::MP3
        | AudioCodecCommon::MP38KHZ
        | AudioCodecCommon::AC3
        | AudioCodecCommon::EAC3 => Err(WebRtcServerError::UnsupportedWhepAudio(codec)),
        _ => Ok(()),
    }
}

pub(crate) fn signaling_error(err: StreamCenterError) -> WebRtcSignalingError {
    match err {
        StreamCenterError::Closed | StreamCenterError::Busy => WebRtcSignalingError::Unavailable,
        // Replay admission can fail while other subscribers hold the source's
        // delivery budget. The signaling request itself was well formed.
        source @ (StreamCenterError::Source(_) | StreamCenterError::ReplayTooLarge) => {
            let frame = frame!("webrtc.stream").with_reason(source.reason());
            ContextError::with_frame(source, frame)
                .into_variant(WebRtcSignalingError::SourceUnavailable)
        }
        StreamCenterError::DuplicateStream(_) => {
            WebRtcSignalingError::Conflict("stream is already publishing".into())
        }
        StreamCenterError::StreamNotFound(_) => {
            WebRtcSignalingError::NotFound("stream not found".into())
        }
        StreamCenterError::SubscriberNotFound(_) => {
            WebRtcSignalingError::NotFound("subscriber not found".into())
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

#[cfg(test)]
mod tests {
    use super::*;
    use yams_diagnostics::{DiagnosticReport, ResultExt, find_source};

    #[test]
    fn source_unavailable_preserves_the_private_cause_and_safe_reason() {
        let cause = std::io::Error::other("private-origin");
        let source = Err::<(), _>(cause)
            .ctx(StreamCenterError::Source, |_| {
                frame!("relay.acquire").with_reason(reason!("relay.demand_busy"))
            })
            .unwrap_err();
        let error = signaling_error(source);
        assert!(matches!(error, WebRtcSignalingError::SourceUnavailable(_)));
        assert!(find_source::<std::io::Error>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "relay.demand_busy");
        assert!(!format!("{report} {error:?} {error}").contains("private-origin"));
    }
}
