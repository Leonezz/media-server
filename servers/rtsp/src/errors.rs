use rtp_formats::errors::RtpError;
use thiserror::Error;
use yams_diagnostics::{ContextError, ContextFrame, Diagnostic, Reason, reason, with_context};

#[with_context]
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
    #[context]
    #[error("invalid RTSP ANNOUNCE description")]
    InvalidAnnouncement,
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

#[derive(Debug, Error)]
#[error("RTSP deadline elapsed")]
pub(crate) struct Deadline;

impl RtspServerError {
    // Preserve ErrorKind for the I/O boundary and retain the actual timer source.
    #[track_caller]
    pub(crate) fn timeout(
        source: impl std::error::Error + Send + Sync + 'static,
        frame: ContextFrame,
    ) -> Self {
        Self::IoError(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            ContextError::with_frame(source, frame),
        ))
    }

    pub(crate) fn reason(&self) -> Reason {
        match self {
            Self::OutputLimit => reason!("rtsp.output_limit"),
            Self::IoError(err) => match err.kind() {
                std::io::ErrorKind::TimedOut => reason!("rtsp.timeout"),
                std::io::ErrorKind::UnexpectedEof => reason!("rtsp.truncated"),
                std::io::ErrorKind::WriteZero => reason!("rtsp.write_zero"),
                _ => err.diagnostic_or("rtsp.io"),
            },
            Self::RtspMessageError(e) => e.diagnostic_or("rtsp.invalid_message"),
            Self::InvalidAnnouncement(_) => reason!("rtsp.invalid_announcement"),
            Self::Parameters(_) => reason!("rtsp.invalid_parameters"),
            Self::Authorization(_) => reason!("rtsp.authorization"),
            Self::StreamCenterError(error) => error.reason(),
            Self::Publish(error) => error.reason(),
            Self::SdpError(e) => e.diagnostic_or("rtsp.invalid_sdp"),
            Self::InvalidMediaDescription(_) => reason!("rtsp.invalid_sdp"),
            Self::RtpSession(e) => e.diagnostic_or("rtsp.rtp_session"),
            Self::RtpAdapter(e) => e.diagnostic_or("rtsp.rtp_adapter"),
            Self::InvalidRequest(_) => reason!("rtsp.invalid_request"),
            Self::InvalidTransport(_) => reason!("rtsp.invalid_transport"),
            Self::RtpPacketizeFailed(e) => e.diagnostic_or("rtsp.packetize"),
            Self::GracefulExit => reason!("rtsp.graceful_exit"),
        }
    }
}

impl Diagnostic for RtspServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(self.reason())
    }
}

pub type RtspServerResult<T> = Result<T, RtspServerError>;
