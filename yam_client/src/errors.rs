use std::io;

use thiserror::Error;
use yams_diagnostics::{
    ContextError, Diagnostic, DiagnosticReport, Reason, find_source, frame, reason, typed_causes,
    with_context,
};

use client_utils::errors::ClientUtilsError;

#[derive(Debug, Error)]
pub enum RollbackFailure {
    #[error("prior recording retained at {backup:?}")]
    Retained {
        backup: std::path::PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to remove new recording during rollback")]
    Remove(#[source] io::Error),
}

#[with_context]
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("recording publication failed with {} rollback error(s)", .failures.len())]
    RecordingRollback {
        source: io::Error,
        failures: Vec<RollbackFailure>,
    },
    #[context]
    #[error("failed to resolve recording directory")]
    OutputDirectory,

    #[error("invalid URL: {0}")]
    InvalidUrl(#[from] url::ParseError),

    #[error("http-flv client error: {0}")]
    HttpFlv(#[from] httpflv_client::errors::HttpFlvClientError),

    #[error("http-fmp4 client error: {0}")]
    HttpFmp4(#[from] httpfmp4_client::errors::HttpFmp4ClientError),

    #[error("cmaf client error: {0}")]
    Cmaf(#[from] cmaf_client::errors::CmafClientError),

    #[error("hls client error: {0}")]
    Hls(#[from] hls_client::errors::HlsClientError),

    #[error("dash client error: {0}")]
    Dash(#[from] dash_client::errors::DashClientError),

    #[error("rtmp client error: {0}")]
    Rtmp(#[from] rtmp_client::errors::RtmpClientError),

    #[error("rtsp client error: {0}")]
    Rtsp(#[from] rtsp_client::errors::RtspClientError),

    #[error("webrtc client error: {0}")]
    WebRtc(#[from] webrtc_client::errors::WebRtcClientError),

    #[error("moq client error: {0}")]
    Moq(#[from] moq_client::errors::MoqClientError),

    #[context(from = turn_client::errors::TurnClientError)]
    #[error("TURN transaction failed")]
    Turn,
    #[context]
    #[error("TURN echo socket failed")]
    TurnEcho,
    #[context]
    #[error("TURN command deadline exceeded")]
    TurnDeadline,

    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),

    #[error("flv format error: {0}")]
    FlvFormat(#[from] flv_formats::errors::FLVError),

    #[error("flv adapter error: {0}")]
    FlvAdapter(#[from] flv_adapter::errors::FlvAdapterError),

    #[error("mp4 adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),

    #[error("h264 codec error: {0}")]
    H264(#[from] codec_h264::errors::H264CodecError),

    #[error("opus codec error: {0}")]
    OpusCodec(#[from] codec_opus::errors::OpusCodecError),

    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),

    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),

    #[error("sink closed during delivery")]
    SinkClosed,
    #[context]
    #[error("video encoder failed")]
    VideoEncoder,
    #[context]
    #[error("audio encoder failed")]
    AudioEncoder,
    #[context]
    #[error("client task failed")]
    Task,
    #[context]
    #[error("invalid TURN server address")]
    TurnAddress,
    #[context]
    #[error("invalid --ca-cert")]
    Certificate,
    #[error("server discovery returned HTTP {status}")]
    DiscoveryStatus { status: u16 },
    #[context]
    #[error("invalid discovery response")]
    DiscoveryJson,

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("pipeline timed out: {0}")]
    Timeout(&'static str),

    #[error("assertions failed: {}", .0.join("; "))]
    AssertionFailed(Vec<String>),

    #[error("matrix test had {0} failing case(s)")]
    MatrixFailed(usize),
}

pub type ClientResult<T> = Result<T, ClientError>;

impl ClientError {
    pub fn is_cancelled(&self) -> bool {
        typed_causes::<ClientUtilsError>(self)
            .any(|source| matches!(source, ClientUtilsError::Cancelled))
    }

    #[track_caller]
    pub(crate) fn task_failure(error: tokio::task::JoinError) -> Self {
        let frame = frame!(
            "client.join_task",
            panic = error.is_panic(),
            cancelled = error.is_cancelled()
        );
        Self::Task(ContextError::with_frame(error, frame))
    }

    /// The CLI and matrix share this projection. Never format a protocol
    /// error, an HTTP response reason, a join payload or a foreign source.
    pub fn public_message(&self) -> String {
        match self {
            // These messages are composed locally from validated options,
            // identifiers and counters, never from protocol error text.
            Self::InvalidArgument(_)
            | Self::InvalidUrl(_)
            | Self::Timeout(_)
            | Self::MatrixFailed(_)
            | Self::AssertionFailed(_)
            | Self::SinkClosed
            | Self::DiscoveryStatus { .. } => return self.to_string(),
            Self::RecordingRollback { source, failures } => {
                // The operator needs the retained backup locations to recover files.
                let mut message = format!("recording publication failed ({:?})", source.kind());
                for failure in failures {
                    use std::fmt::Write;
                    write!(message, ". {failure}").expect("write to String");
                }
                return message;
            }
            _ => {}
        }
        let reason = if let Some(utils) = find_source::<ClientUtilsError>(self) {
            utils.reason()
        } else if let Some(reason) =
            find_source::<wire_codec::WireCodecError>(self).and_then(Diagnostic::diagnostic)
        {
            reason
        } else if let Some(err) = find_source::<io::Error>(self) {
            return format!(
                "{} ({:?})",
                DiagnosticReport::capture(self).with_fallback(reason!("client.io")),
                err.kind()
            );
        } else {
            self.reason()
        };
        DiagnosticReport::capture(self)
            .with_fallback(reason)
            .to_string()
    }

    fn reason(&self) -> Reason {
        use cmaf_client::errors::CmafClientError;
        use dash_client::errors::DashClientError;
        use hls_client::errors::HlsClientError;
        use httpflv_client::errors::HttpFlvClientError;
        use httpfmp4_client::errors::HttpFmp4ClientError;
        use rtsp_client::errors::RtspClientError;

        match self {
            Self::HttpFlv(HttpFlvClientError::UnexpectedHttpStatus { status })
            | Self::HttpFmp4(HttpFmp4ClientError::UnexpectedHttpStatus { status })
            | Self::Cmaf(CmafClientError::UnexpectedHttpStatus { status })
            | Self::Hls(HlsClientError::UnexpectedHttpStatus { status })
            | Self::Dash(DashClientError::UnexpectedHttpStatus { status }) => {
                reason!("http.status", status = *status)
            }
            Self::Rtsp(RtspClientError::UnexpectedStatus { status, method }) => {
                reason!("rtsp.status", status = u16::from(*status), method = *method)
            }
            Self::Rtsp(RtspClientError::AuthenticationFailed { method, .. }) => {
                reason!("rtsp.authentication", method = *method)
            }
            Self::HttpFlv(HttpFlvClientError::ReadIdleTimeout(_))
            | Self::HttpFmp4(HttpFmp4ClientError::ReadIdleTimeout(_))
            | Self::Hls(HlsClientError::ReadIdleTimeout(_))
            | Self::Dash(DashClientError::ReadIdleTimeout(_))
            | Self::Rtsp(RtspClientError::ReadIdleTimeout(_))
            | Self::Rtmp(rtmp_client::errors::RtmpClientError::ReadIdleTimeout(_)) => {
                reason!("client.read_timeout")
            }
            Self::Moq(moq_client::errors::MoqClientError::Timeout(_)) => {
                reason!("client.timeout")
            }
            Self::HttpFlv(_) => reason!("client.httpflv"),
            Self::HttpFmp4(_) => reason!("client.httpfmp4"),
            Self::Cmaf(_) => reason!("client.cmaf"),
            Self::Hls(_) => reason!("client.hls"),
            Self::Dash(_) => reason!("client.dash"),
            Self::Rtsp(RtspClientError::RtpFormat(e)) => e.diagnostic_or("rtsp.rtp_format"),
            Self::Rtsp(RtspClientError::RtpSession(e)) => e.diagnostic_or("rtsp.rtp_session"),
            Self::Rtsp(_) => reason!("client.rtsp"),
            Self::Rtmp(error) => error.diagnostic_or("client.rtmp"),
            Self::WebRtc(error) => error.diagnostic_or("client.webrtc"),
            Self::Moq(_) => reason!("client.moq"),
            Self::Turn(_) => find_source::<turn_client::errors::TurnClientError>(self)
                .and_then(Diagnostic::diagnostic)
                .unwrap_or_else(|| reason!("client.turn")),
            Self::TurnEcho(_) => reason!("turn.echo"),
            Self::TurnDeadline(_) => reason!("turn.deadline"),
            Self::TurnAddress(_) => reason!("turn.invalid_server_address"),
            Self::OutputDirectory(_) => reason!("recording.output_directory"),
            Self::Task(_) => reason!("client.task"),
            Self::H264(_)
            | Self::OpusCodec(_)
            | Self::CodecCommon(_)
            | Self::VideoEncoder(_)
            | Self::AudioEncoder(_) => reason!("client.codec"),
            Self::FlvAdapter(_) | Self::FlvFormat(_) => reason!("client.flv"),
            Self::Mp4Adapter(_) => reason!("client.mp4"),
            Self::Certificate(_) => reason!("client.ca_certificate"),
            Self::DiscoveryJson(_) | Self::Json(_) => reason!("client.invalid_json"),
            _ => reason!("client.failure"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::errors::ClientUtilsError;

    #[test]
    fn public_output_keeps_status_codes_and_excludes_unreviewed_sources() {
        let err = ClientError::ClientUtils(ClientUtilsError::HttpStatus {
            status: 401,
            reason: "PRIVATE_CHALLENGE".into(),
        });
        assert_eq!(err.public_message(), "http.status status=401");
        let err = ClientError::Io(io::Error::other("PRIVATE_URL"));
        assert!(!err.public_message().contains("PRIVATE_"));
        let err = ClientError::Rtsp(rtsp_client::errors::RtspClientError::AuthenticationFailed {
            method: "DESCRIBE",
            detail: "PRIVATE_USER".into(),
        });
        assert_eq!(err.public_message(), "rtsp.authentication method=DESCRIBE");
    }

    #[test]
    fn cancellation_survives_an_io_payload_and_dial_wrapper() {
        let inner = ClientUtilsError::Dial {
            stage: client_utils::dial::DialStage::Connect,
            source: Box::new(ClientUtilsError::Cancelled),
        };
        assert!(ClientError::Io(io::Error::other(inner)).is_cancelled());
        assert!(!ClientError::Io(io::Error::other("cancelled")).is_cancelled());
    }
}
