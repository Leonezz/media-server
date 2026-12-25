use rtp_formats::errors::RtpError;
use rtsp_formats::consts::status::RtspStatus;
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
    #[error("invalid RTSP request parameters")]
    Parameters(#[from] server_utils::params::ParamError),
    #[error("RTSP authorization failed")]
    Authorization(#[from] server_utils::auth::AuthError),
    #[error("stream center error: {0}")]
    StreamCenterError(#[from] stream_center::errors::StreamCenterError),
    #[error("media publication failed: {0}")]
    Publish(#[from] stream_center::events::PublishError),
    #[context]
    #[error("invalid RTSP ANNOUNCE description")]
    InvalidAnnouncement,
    #[error("RTSP SETUP rejected ({0:?})")]
    SetupRejected(RtspStatus),
    #[context]
    #[error("ambiguous RTSP track attributes")]
    ConflictingPayloads,
    #[context]
    #[error("unusable RTSP track parameters")]
    SelectTrack,
    #[context]
    #[error("cannot construct the RTSP session description")]
    BuildDescription,
    #[error("sdp error: {0}")]
    SdpError(#[from] sdp_formats::errors::SDPError),
    #[error("rtp session error: {0}")]
    RtpSession(#[from] rtp_session::errors::RtpSessionError),
    #[context(from = rtp_session::srtp::SrtpError, diagnostic)]
    #[error("SRTP processing failed")]
    Srtp,
    #[error("rtp adapter error: {0}")]
    RtpAdapter(#[from] rtp_adapter::errors::RtpAdapterError),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid media description: {0}")]
    InvalidMediaDescription(String),
    #[error("invalid transport: {0}")]
    InvalidTransport(String),
    #[error("RTSP multicast policy denied: {0}")]
    MulticastPolicyDenied(&'static str),
    #[error("rtp packetize failed: {0}")]
    RtpPacketizeFailed(#[from] RtpError),
    #[error("RTSP control lookahead exceeded {limit_bytes} bytes")]
    PipelineLimit { limit_bytes: usize },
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
            Self::SetupRejected(status) => {
                reason!("rtsp.setup_rejected", status = u16::from(*status))
            }
            Self::ConflictingPayloads(e) => e.diagnostic_or("rtsp.payload_conflict"),
            Self::SelectTrack(e) => e.diagnostic_or("rtsp.select_track"),
            Self::BuildDescription(e) => e.diagnostic_or("rtsp.build_description"),
            Self::Parameters(e) => e.diagnostic_or("rtsp.invalid_parameters"),
            Self::Authorization(e) => e.reason(),
            Self::StreamCenterError(error) => error.reason(),
            Self::Publish(error) => error.reason(),
            Self::SdpError(e) => e.diagnostic_or("rtsp.invalid_sdp"),
            Self::InvalidMediaDescription(_) => reason!("rtsp.invalid_sdp"),
            Self::RtpSession(e) => e.diagnostic_or("rtsp.rtp_session"),
            Self::Srtp(e) => e.diagnostic_or("rtsp.srtp"),
            Self::RtpAdapter(e) => e.diagnostic_or("rtsp.rtp_adapter"),
            Self::InvalidRequest(_) => reason!("rtsp.invalid_request"),
            Self::InvalidTransport(_) => reason!("rtsp.invalid_transport"),
            Self::MulticastPolicyDenied(detail) => {
                reason!("rtsp.multicast_denied", detail = *detail)
            }
            Self::RtpPacketizeFailed(e) => e.diagnostic_or("rtsp.packetize"),
            Self::PipelineLimit { limit_bytes } => {
                reason!("rtsp.pipeline_limit", limit_bytes = *limit_bytes)
            }
        }
    }
}

impl Diagnostic for RtspServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(self.reason())
    }
}

pub type RtspServerResult<T> = Result<T, RtspServerError>;
