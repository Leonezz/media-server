use std::{io, time::Duration};

use client_utils::errors::{AuthChallengeError, ClientUtilsError};
use rtp_adapter::errors::RtpAdapterError;
use rtp_formats::errors::RtpError;
use rtp_session::errors::RtpSessionError;
use rtsp_formats::{consts::status::RtspStatus, errors::RtspMessageError};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

/// A final response to the current background request. Media may still flow.
#[derive(Debug, Error, Clone, Copy)]
#[error("RTSP keepalive {method} (CSeq {cseq}) rejected with {}", u16::from(*status))]
pub struct KeepaliveRejection {
    pub method: &'static str,
    pub cseq: u32,
    pub status: RtspStatus,
    #[source]
    pub challenge: Option<AuthChallengeError>,
}

impl Diagnostic for KeepaliveRejection {
    fn diagnostic(&self) -> Option<Reason> {
        let mut reason = reason!(
            "rtsp.keepalive_rejected",
            method = self.method,
            cseq = self.cseq,
            status = u16::from(self.status)
        );
        if let Some(cause) = self.challenge.and_then(|error| error.diagnostic()) {
            reason = reason.field("challenge", cause.code());
        }
        Some(reason)
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum RtspClientError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[context]
    #[error("RTSP UDP operation failed")]
    Datagram,
    #[error("RTSP track {track} sent {written} of {expected} UDP bytes")]
    ShortDatagram {
        track: usize,
        rtcp: bool,
        expected: usize,
        written: usize,
    },

    #[error("client utils error: {0}")]
    ClientUtils(#[from] ClientUtilsError),

    #[context(from = url::ParseError)]
    #[error("invalid RTSP URL syntax")]
    UrlSyntax,

    #[error("invalid rtsp url: {0}")]
    InvalidUrl(String),

    #[error("rtsp framing error: {0}")]
    RtspMessage(#[from] RtspMessageError),

    #[context]
    #[error("invalid RTSP session description")]
    ParseSdp,

    #[context]
    #[error("invalid RTSP track description")]
    SelectTrack,

    #[context]
    #[error("could not construct the RTSP session description")]
    BuildSdp,

    #[context]
    #[error("could not queue RTCP BYE")]
    Bye,

    #[context]
    #[error("RTSP teardown failed")]
    Teardown,

    #[error("rtp format error: {0}")]
    RtpFormat(#[from] RtpError),

    #[error("rtp session error: {0}")]
    RtpSession(#[from] RtpSessionError),

    #[context(from = rtp_session::srtp::SrtpError, diagnostic)]
    #[error("SRTP processing failed")]
    Srtp,

    #[error("rtp adapter error: {0}")]
    RtpAdapter(#[from] RtpAdapterError),

    #[error("RTSP outbound queue limit exceeded")]
    OutputLimit,

    #[error("drain pending RTSP TCP output before TEARDOWN")]
    PendingTcpOutput,

    #[error("rtsp protocol error: {0}")]
    Protocol(String),

    #[error("rtsp status error on {method}: {}", u16::from(*status))]
    UnexpectedStatus {
        method: &'static str,
        status: RtspStatus,
    },

    #[context]
    #[error("RTSP authentication challenge failed")]
    AuthChallenge,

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

    #[error("RTSP publication probe exceeded its budget at {frames} frames and {bytes} bytes")]
    PublicationProbeLimit { frames: usize, bytes: usize },
    #[error("missing configuration for the expected RTSP {media} track before ANNOUNCE")]
    MissingTrackConfig { media: &'static str },
    #[error("no announced RTSP track for {codec} (configuration={configuration})")]
    UnannouncedTrack {
        codec: &'static str,
        configuration: bool,
    },

    #[error("unexpected EOF during RTSP {0}")]
    UnexpectedEof(&'static str),

    #[error(
        "RTSP PLAY succeeded but no UDP RTP was accepted on {tracks} tracks ({datagrams} datagrams, {rtp} RTP, {rtcp} RTCP, {unexpected_pt} unexpected payload types)"
    )]
    NoUdpRtp {
        tracks: usize,
        datagrams: u64,
        rtp: u64,
        rtcp: u64,
        unexpected_pt: u64,
        #[source]
        source: Option<Box<RtspClientError>>,
    },

    #[error("rtsp read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),

    #[error("rtsp write stall timeout after {0:?}")]
    WriteStallTimeout(Duration),
}

impl From<client_utils::errors::NetworkError> for RtspClientError {
    #[track_caller]
    fn from(error: client_utils::errors::NetworkError) -> Self {
        Self::ClientUtils(error.into())
    }
}

impl Diagnostic for RtspClientError {
    fn diagnostic(&self) -> Option<Reason> {
        let millis = |duration: &Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        Some(match self {
            Self::Io(e) => return e.diagnostic(),
            Self::Datagram(_) => reason!("rtsp.udp"),
            Self::ShortDatagram {
                track,
                rtcp,
                expected,
                written,
            } => reason!(
                "rtsp.short_datagram",
                track = *track,
                rtcp = *rtcp,
                expected = *expected,
                written = *written
            ),
            Self::ClientUtils(e) => e.reason(),
            Self::InvalidUrl(_) | Self::UrlSyntax(_) => reason!("rtsp.url"),
            Self::RtspMessage(e) => return e.diagnostic(),
            Self::ParseSdp(_) => reason!("rtsp.invalid_sdp"),
            Self::SelectTrack(_) => reason!("rtsp.select_track"),
            Self::BuildSdp(_) => reason!("rtsp.build_sdp"),
            Self::Bye(_) => reason!("rtsp.bye_failed"),
            Self::Teardown(_) => reason!("rtsp.teardown"),
            Self::RtpFormat(e) => return e.diagnostic(),
            Self::RtpSession(e) => return e.diagnostic(),
            Self::Srtp(e) => e.diagnostic_or("rtsp.srtp"),
            Self::RtpAdapter(e) => return e.diagnostic(),
            Self::OutputLimit => reason!("rtsp.output_limit"),
            Self::PendingTcpOutput => reason!("rtsp.pending_tcp_output"),
            Self::Protocol(_) => reason!("rtsp.protocol"),
            Self::UnexpectedStatus { status, method } => {
                reason!("rtsp.status", status = u16::from(*status), method = *method)
            }
            Self::AuthChallenge(e) => e.diagnostic_or("rtsp.auth_challenge"),
            Self::AuthenticationFailed { method, .. } => {
                reason!("rtsp.authentication", method = *method)
            }
            Self::UnsupportedTransport { method, .. } => {
                reason!("rtsp.transport", method = *method)
            }
            Self::NoSupportedMediaTracks => reason!("rtsp.no_tracks"),
            Self::PublicationProbeLimit { frames, bytes } => {
                reason!("rtsp.probe_limit", frames = *frames, bytes = *bytes)
            }
            Self::MissingTrackConfig { media } => {
                reason!("rtsp.missing_track_config", media = *media)
            }
            Self::UnannouncedTrack {
                codec,
                configuration,
            } => reason!(
                "rtsp.unannounced_track",
                codec = *codec,
                configuration = *configuration
            ),
            Self::UnexpectedEof(stage) => reason!("rtsp.unexpected_eof", stage = *stage),
            Self::NoUdpRtp {
                tracks,
                datagrams,
                rtp,
                rtcp,
                unexpected_pt,
                ..
            } => reason!(
                "rtsp.udp_no_accepted_rtp",
                tracks = *tracks,
                datagrams = *datagrams,
                rtp = *rtp,
                rtcp = *rtcp,
                unexpected_pt = *unexpected_pt
            ),
            Self::ReadIdleTimeout(timeout) => {
                reason!("client.read_timeout", timeout_ms = millis(timeout))
            }
            Self::WriteStallTimeout(timeout) => {
                reason!("rtsp.write_stall", timeout_ms = millis(timeout))
            }
        })
    }
}

pub type RtspClientResult<T> = Result<T, RtspClientError>;

#[test]
fn errors_without_a_response_version_identify_the_numeric_status() {
    for code in [452, 463] {
        let status = RtspStatus::try_from(code).unwrap();
        let keepalive = KeepaliveRejection {
            method: "OPTIONS",
            cseq: 9,
            status,
            challenge: None,
        };
        let error = RtspClientError::UnexpectedStatus {
            method: "PLAY",
            status,
        };
        assert_eq!(
            keepalive.to_string(),
            format!("RTSP keepalive OPTIONS (CSeq 9) rejected with {code}")
        );
        assert_eq!(
            error.to_string(),
            format!("rtsp status error on PLAY: {code}")
        );
        for debug in [format!("{keepalive:?}"), format!("{error:?}")] {
            assert!(debug.contains(&format!("status: {code}")));
        }
    }
}
