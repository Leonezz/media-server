use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum WebRtcTimeout {
    #[error("ICE establishment")]
    IceEstablish,
    #[error("ICE consent expired")]
    IceConsent,
    #[error("DTLS handshake")]
    DtlsHandshake,
    #[error("signaling")]
    Signaling,
    #[context]
    #[error("ICE restart")]
    IceRestart,
    #[context]
    #[error("layer selection")]
    LayerSelection,
}

impl WebRtcTimeout {
    fn phase(&self) -> &'static str {
        match self {
            Self::IceEstablish => "ice_establish",
            Self::IceConsent => "ice_consent",
            Self::DtlsHandshake => "dtls_handshake",
            Self::Signaling => "signaling",
            Self::IceRestart(_) => "ice_restart",
            Self::LayerSelection(_) => "layer_selection",
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum WebRtcClientError {
    #[context]
    #[error("WebRTC transport write failed")]
    Write,
    #[context]
    #[error("WebRTC candidate connection failed")]
    Dial,
    #[context]
    #[error("WebRTC UDP socket failed")]
    Socket,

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

    #[context]
    #[error("invalid remote session description")]
    InvalidRemoteSdp,

    #[context]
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

    #[error(
        "no usable local ICE candidate (IPv4 requested={ipv4}, IPv6 requested={ipv6}, explicit configuration={explicit})"
    )]
    NoIceCandidates {
        ipv4: bool,
        ipv6: bool,
        explicit: bool,
    },

    #[error("WHIP source track changed since the initial offer: {0:?}")]
    WhipTracksChanged(rtp_formats::payload_types::RtpCodec),

    #[error("peer closed WebRTC transport")]
    PeerClosed,

    #[error("webrtc protocol error: {0}")]
    Protocol(String),

    #[error("webrtc client timed out waiting for {0}")]
    Timeout(#[from] WebRtcTimeout),
}

impl WebRtcClientError {
    /// Distinguish an interrupted path from malformed packets, invalid bind
    /// options, and failures of a transport worker itself.
    pub fn is_transport_interruption(&self) -> bool {
        use client_utils::errors::interrupted_transport;
        use webrtc_transport::WriteError;
        use yams_diagnostics::find_source;
        match self {
            Self::NoIceCandidates { explicit, .. } => !explicit,
            Self::Io(error) => interrupted_transport(error),
            Self::Socket(error) => interrupted_transport(error),
            Self::Dial(error) => {
                interrupted_transport(error)
                    || find_source::<tokio::time::error::Elapsed>(error).is_some()
            }
            Self::Write(error) => match find_source::<WriteError>(error) {
                Some(
                    WriteError::Closed
                    | WriteError::Full
                    | WriteError::TunnelClosed
                    | WriteError::TunnelFull
                    | WriteError::Timeout(_),
                ) => true,
                Some(WriteError::Tcp(_) | WriteError::Datagram(_) | WriteError::Tunnel(_)) => {
                    interrupted_transport(error)
                }
                _ => false,
            },
            _ => false,
        }
    }
}

impl Diagnostic for WebRtcClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::ClientUtils(error) => error.reason(),
            Self::UnexpectedHttpStatus { status } => reason!("http.status", status = *status),
            Self::Io(error) => error.diagnostic_or("webrtc.io"),
            Self::Write(_) => reason!("webrtc.write"),
            Self::Dial(_) => reason!("webrtc.dial"),
            Self::Socket(_) => reason!("webrtc.socket"),
            Self::Url(_) => reason!("webrtc.url"),
            Self::Json(_) => reason!("webrtc.json"),
            Self::Proto(error) => error.diagnostic_or("webrtc.transport"),
            Self::InvalidRemoteSdp(_) => reason!("webrtc.invalid_sdp"),
            Self::InvalidIceRestartFragment(_) => reason!("webrtc.invalid_restart"),
            Self::RtpFormat(error) => error.diagnostic_or("webrtc.rtp_format"),
            Self::RtpSession(error) => error.diagnostic_or("webrtc.rtp_session"),
            Self::RtpAdapter(e) => e.diagnostic_or("webrtc.rtp_adapter"),
            Self::MissingLocationHeader => reason!("webrtc.missing_location"),
            Self::NoSupportedMediaTracks => reason!("webrtc.no_tracks"),
            Self::NoIceCandidates {
                ipv4,
                ipv6,
                explicit,
            } => reason!(
                "webrtc.no_ice_candidates",
                ipv4 = *ipv4,
                ipv6 = *ipv6,
                explicit = *explicit
            ),
            Self::WhipTracksChanged(codec) => {
                reason!("webrtc.whip_tracks_changed", codec = codec.as_sdp_name())
            }
            Self::PeerClosed => reason!("webrtc.peer_closed"),
            Self::Protocol(_) => reason!("webrtc.protocol"),
            Self::Timeout(stage) => reason!("client.timeout", phase = stage.phase()),
        })
    }
}

pub type WebRtcClientResult<T> = Result<T, WebRtcClientError>;

#[cfg(test)]
mod tests {
    use super::*;
    use webrtc_transport::WriteError;
    use yams_diagnostics::{ContextError, find_source};

    #[test]
    fn transport_errors_keep_their_typed_cause_and_failure_class() {
        for (kind, transient) in [
            (io::ErrorKind::ConnectionReset, true),
            (io::ErrorKind::WriteZero, true),
            (io::ErrorKind::InvalidData, false),
            (io::ErrorKind::PermissionDenied, false),
        ] {
            let source = || ContextError::new(io::Error::from(kind));
            for error in [
                WebRtcClientError::Dial(source()),
                WebRtcClientError::Socket(source()),
                WebRtcClientError::Write(ContextError::new(WriteError::Tcp(source()))),
                WebRtcClientError::Write(ContextError::new(WriteError::Tunnel(source()))),
            ] {
                assert_eq!(find_source::<io::Error>(&error).unwrap().kind(), kind);
                assert_eq!(error.is_transport_interruption(), transient);
            }
        }
        let write = |cause| WebRtcClientError::Write(ContextError::new(cause));
        assert!(write(WriteError::Closed).is_transport_interruption());
        assert!(write(WriteError::Full).is_transport_interruption());
        assert!(write(WriteError::TunnelClosed).is_transport_interruption());
        assert!(write(WriteError::TunnelFull).is_transport_interruption());
        assert!(!write(WriteError::DeadlineOverflow).is_transport_interruption());
    }
}
