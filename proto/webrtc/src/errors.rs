use std::io;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use sdp_formats::attributes::media_direction::MediaDirection;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, SourceLocation, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum WebRtcProtoError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("sdp error: {0}")]
    Sdp(#[from] sdp_formats::errors::SDPError),

    #[context]
    #[error("conflicting SDP payload declarations")]
    Payloads,

    #[error("SDP answer media {media_index} expected {expected}, got {actual}")]
    AnswerDirection {
        media_index: usize,
        expected: MediaDirection,
        actual: MediaDirection,
        origin: SourceLocation,
    },

    #[error("stun error: {0}")]
    Stun(#[from] stun_formats::errors::StunMessageError),

    #[error("rtp format error: {0}")]
    RtpFormat(#[from] rtp_formats::errors::RtpError),

    #[context]
    #[error("certificate generation failed")]
    Cert,

    #[context]
    #[error("DTLS operation failed")]
    Dtls,

    #[error("cannot replace an active DTLS association")]
    DtlsActive,

    #[error("DTLS peer verification failed ({})", .0.as_str())]
    DtlsClosed(crate::peer::CloseReason),

    #[error("SRTP error: {0}")]
    Srtp(#[from] crate::srtp::SrtpError),

    /// Supported, active media sections in a WHEP offer for which the
    /// source has no usable track. The server decides whether to retry.
    #[error("no compatible source tracks for the WHEP offer")]
    NoCompatibleWhepTracks { video: bool, audio: bool },

    #[error("sdp negotiation error: {0}")]
    Negotiation(String),

    #[error("unsupported WHIP audio codec: {0:?}")]
    UnsupportedWhipAudio(AudioCodecCommon),

    #[error("unsupported WebRTC video codec: {0:?}")]
    UnsupportedVideo(VideoCodecCommon),

    #[error("ice error: {0}")]
    Ice(String),

    #[error("SCTP/DataChannel error: {0}")]
    Sctp(#[from] crate::sctp::SctpError),
}

impl Diagnostic for WebRtcProtoError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(error) => error.diagnostic_or("webrtc.io"),
            Self::Stun(error) => error.diagnostic_or("webrtc.stun"),
            Self::Sdp(error) => error.diagnostic_or("webrtc.sdp"),
            Self::Payloads(error) => error.diagnostic_or("webrtc.payloads"),
            Self::AnswerDirection {
                media_index,
                expected,
                actual,
                origin,
            } => reason!(
                "webrtc.answer_direction",
                media_index = *media_index,
                expected = expected.to_str(),
                actual = actual.to_str()
            )
            .with_origin(*origin),
            Self::RtpFormat(error) => error.diagnostic_or("webrtc.rtp_format"),
            Self::Cert(_) => reason!("webrtc.certificate"),
            Self::Dtls(_) => reason!("webrtc.dtls"),
            Self::DtlsActive => reason!("webrtc.dtls_active"),
            Self::DtlsClosed(reason) => Reason::new(reason.as_str()),
            Self::Srtp(error) => error.diagnostic_or("webrtc.srtp"),
            Self::NoCompatibleWhepTracks { video, audio } => reason!(
                "webrtc.no_compatible_tracks",
                video = *video,
                audio = *audio
            ),
            Self::Negotiation(_) => reason!("webrtc.negotiation"),
            Self::UnsupportedVideo(codec) => {
                reason!("webrtc.unsupported_video", codec = codec.get_codec_name())
            }
            Self::UnsupportedWhipAudio(codec) => {
                reason!(
                    "webrtc.unsupported_whip_audio",
                    codec = codec.get_codec_name()
                )
            }
            Self::Ice(_) => reason!("webrtc.ice"),
            Self::Sctp(_) => reason!("webrtc.sctp"),
        })
    }
}

pub type WebRtcProtoResult<T> = Result<T, WebRtcProtoError>;
