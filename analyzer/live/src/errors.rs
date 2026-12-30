use std::{io, sync::Arc};

use analyzer_core::LiveProtocol;
use client_utils::{dial::DialStage, errors::NetworkError};
use thiserror::Error;
use yams_diagnostics::{
    Diagnostic, DiagnosticReport, Field, Reason, Value, find_source, reason, typed_causes,
    with_context,
};

/// Safe capture hints shared by the headless and graphical clients.
pub const MISSING_INIT: &str = "No MP4 initialization (moov). Open the HLS/DASH manifest, or open the local fragment with its matching initialization file (--init).";
pub const MISSING_FRAGMENT: &str = "Media data (mdat) without a fragment header (moof). Open regular MP4 locally, or use a fragmented MP4 stream.";

/// Small, localizable terminal state. No client error or network input survives
/// in a tab after the collector and its inspector buffers are released.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum CaptureIssue {
    #[error("The latest records could not be indexed")]
    Indexing,
    #[error(
        "Capture limit reached ({max_bytes} bytes / {max_records} records). Retained the captured prefix."
    )]
    Limit {
        max_bytes: usize,
        max_records: usize,
    },
    #[error("{MISSING_INIT}")]
    MissingInit,
    #[error("{MISSING_FRAGMENT}")]
    MissingFragment,
    #[error("Server returned HTTP {0}")]
    HttpStatus(u16),
    #[error("Capture timed out")]
    Timeout,
    #[error("Connection refused")]
    Refused,
    #[error("Authentication failed")]
    Authentication,
    #[error("TLS setup failed")]
    Tls,
    #[error("QUIC DATAGRAM not negotiated")]
    MoqDatagramRequired,
    #[error("QUIC RESET_STREAM_AT not negotiated")]
    MoqResetStreamAtRequired,
    #[error("Required HTTP/3 setting for WebTransport not enabled")]
    MoqWebTransportSettingRequired,
    #[error("Could not resolve stream host")]
    Resolve,
    #[error("Stream capture failed")]
    Other,
}

#[with_context]
#[derive(Debug, Error)]
pub enum LiveCaptureError {
    #[context(from = analyzer_core::AnalyzerError, diagnostic)]
    #[error("could not index the capture")]
    Indexing,
    #[context(from = url::ParseError)]
    #[error("invalid stream URL")]
    InvalidUrl,
    #[context]
    #[error("could not start the capture runtime")]
    Runtime,
    #[error("missing stream host")]
    MissingHost,
    #[error("Strip transport requires HTTP-FLV, HTTP-fMP4, HTTP-TS, HLS or DASH")]
    StripTransportUnsupported,
    #[error("Live delivery is not supported for {} capture", .protocol.label())]
    LiveDeliveryUnsupported { protocol: LiveProtocol },
    #[error("Certificate pins are supported only for MoQ capture")]
    CertificatePinsUnsupported,
    #[error("Certificate pin #{index} must contain exactly 64 hexadecimal digits")]
    InvalidCertificatePin { index: usize },
    #[error("ICE servers are supported only for WHEP capture")]
    IceServersUnsupported,
    #[context]
    #[error("ICE server URI is invalid")]
    InvalidIceServer,
    #[context]
    #[error("capture control queue full")]
    ControlFull,
    #[context]
    #[error("capture control queue closed")]
    ControlClosed,
    #[error("initial capture snapshot unavailable")]
    InitialSnapshot,
    #[error("capture header needs {required} bytes, exceeding the {limit} byte budget")]
    HeaderTooLarge { required: usize, limit: usize },
    #[error("timed out waiting for capture to stop")]
    StopTimeout,
    #[error(
        "HTTP/HTTPS URLs require an explicit protocol (HTTP-FLV, HTTP-fMP4, HTTP-TS, HLS, DASH, WHEP, or MoQ for HTTPS)"
    )]
    ProtocolRequired,
    #[error("{} does not match the URL scheme", .protocol.label())]
    ProtocolSchemeMismatch { protocol: LiveProtocol },
    #[error(
        "unsupported protocol scheme (supported: HTTP-FLV, HTTP-fMP4, HTTP-TS, HLS, DASH, WHEP, RTMP, RTSP, MoQ, SRT, RIST)"
    )]
    UnsupportedScheme,
    #[error("{}", .0.issue())]
    Session(#[from] Arc<CaptureFailure>),
}

pub type LiveCaptureResult<T> = Result<T, LiveCaptureError>;

impl Diagnostic for LiveCaptureError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::InvalidUrl(_) => reason!("capture.invalid_url"),
            Self::Runtime(_) => reason!("capture.runtime"),
            Self::MissingHost => reason!("capture.missing_host"),
            Self::StripTransportUnsupported => reason!("capture.strip_unsupported"),
            Self::LiveDeliveryUnsupported { .. } => reason!("capture.live_delivery_unsupported"),
            Self::CertificatePinsUnsupported => reason!("capture.certificate_pins_unsupported"),
            Self::InvalidCertificatePin { index } => {
                reason!("capture.invalid_certificate_pin", index = *index)
            }
            Self::IceServersUnsupported => reason!("capture.ice_unsupported"),
            Self::InvalidIceServer(source) => source.diagnostic_or("capture.invalid_ice_server"),
            Self::ControlFull(_) => reason!("capture.control_full"),
            Self::ControlClosed(_) => reason!("capture.control_closed"),
            Self::Indexing(error) => error.diagnostic_or("capture.indexing"),
            Self::InitialSnapshot => reason!("capture.initial_snapshot"),
            Self::HeaderTooLarge { required, limit } => {
                reason!(
                    "capture.header_too_large",
                    required = *required,
                    limit = *limit
                )
            }
            Self::StopTimeout => reason!("capture.stop_timeout"),
            Self::ProtocolRequired => reason!("capture.protocol_required"),
            Self::ProtocolSchemeMismatch { protocol } => {
                reason!("capture.protocol_mismatch", protocol = protocol.label())
            }
            Self::UnsupportedScheme => reason!("capture.unsupported_protocol"),
            Self::Session(error) => return error.diagnostic(),
        })
    }
}

impl LiveCaptureError {
    pub fn public_message(&self) -> String {
        let report =
            DiagnosticReport::capture(self).with_fallback(self.diagnostic_or("capture.failed"));
        format!("{self} ({report})")
    }
}

/// A completed pull retains its original source for all stop waiters.
#[with_context]
#[derive(Debug, Error)]
pub enum CaptureFailure {
    #[context]
    #[error("capture worker failed")]
    Worker,
    #[error("capture limit reached")]
    Limit {
        max_bytes: usize,
        max_records: usize,
        bytes: usize,
        records: usize,
    },
    #[context]
    #[error("HTTP-FLV capture failed")]
    HttpFlv,
    #[context]
    #[error("HTTP-fMP4 capture failed")]
    HttpFmp4,
    #[context]
    #[error("HTTP-TS capture failed")]
    HttpTs,
    #[context]
    #[error("HLS capture failed")]
    Hls,
    #[context]
    #[error("DASH capture failed")]
    Dash,
    #[context]
    #[error("RTMP capture failed")]
    Rtmp,
    #[context]
    #[error("RTSP capture failed")]
    Rtsp,
    #[context]
    #[error("MoQ capture failed")]
    Moq,
    #[context]
    #[error("SRT capture failed")]
    Srt,
    #[context]
    #[error("RIST capture failed")]
    Rist,
    #[context]
    #[error("WHEP capture failed")]
    Whep,
}

impl Diagnostic for CaptureFailure {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Limit {
                max_bytes,
                max_records,
                bytes,
                records,
            } => {
                reason!(
                    "capture.limit",
                    max_bytes = *max_bytes,
                    max_records = *max_records,
                    bytes = *bytes,
                    records = *records
                )
            }
            Self::Worker(source)
            | Self::HttpFlv(source)
            | Self::HttpFmp4(source)
            | Self::HttpTs(source)
            | Self::Hls(source)
            | Self::Dash(source)
            | Self::Rtmp(source)
            | Self::Rtsp(source)
            | Self::Moq(source)
            | Self::Srt(source)
            | Self::Rist(source)
            | Self::Whep(source) => source.diagnostic_or("capture.pull"),
        })
    }
}

impl CaptureFailure {
    pub fn issue(&self) -> CaptureIssue {
        use CaptureIssue as Issue;
        if let Self::Limit {
            max_bytes,
            max_records,
            ..
        } = *self
        {
            return Issue::Limit {
                max_bytes,
                max_records,
            };
        }
        // Stable diagnostic fields select a display hint only. Retry, stop and
        // protocol behavior always use the original typed error.
        let reason = self.diagnostic_or("capture.pull");
        match reason.code() {
            "mp4.missing_moov" => Issue::MissingInit,
            "mp4.missing_moof" => Issue::MissingFragment,
            "http.status" | "moq.connect_rejected" => reason
                .fields()
                .iter()
                .find_map(|field| match *field {
                    Field {
                        key: "status",
                        value: Value::Unsigned(code @ 100..=599),
                    } => Some(Issue::HttpStatus(code as u16)),
                    _ => None,
                })
                .unwrap_or(Issue::Other),
            "io.timeout"
            | "client.dial_timeout"
            | "client.delivery_timeout"
            | "client.read_timeout"
            | "client.timeout"
            | "rtmp.read_idle"
            | "rtmp.write_stall"
            | "rtsp.write_stall"
            | "webrtc.timeout"
            | "webrtc.ice_timeout" => Issue::Timeout,
            "io.connection_refused" => Issue::Refused,
            "http.auth_challenge" | "rtsp.authentication" => Issue::Authentication,
            "client.tls"
            | "client.system_roots_empty"
            | "moq.tls"
            | "moq.quic_config"
            | "webrtc.dtls" => Issue::Tls,
            "moq.quic_datagram_required" => Issue::MoqDatagramRequired,
            "moq.reset_stream_at_required" => Issue::MoqResetStreamAtRequired,
            "moq.webtransport_setting_required" => Issue::MoqWebTransportSettingRequired,
            "moq.transport" | "moq.peer_transport" => reason
                .fields()
                .iter()
                .find_map(|field| match *field {
                    Field {
                        key: "status",
                        value: Value::Unsigned(0x0100..=0x01ff),
                    } => Some(Issue::Tls),
                    _ => None,
                })
                .unwrap_or(Issue::Other),
            "moq.dns" | "moq.no_addresses" => Issue::Resolve,
            "client.dial" => {
                for error in typed_causes::<NetworkError>(self) {
                    match error {
                        NetworkError::Dial {
                            stage: DialStage::Resolve,
                            ..
                        } => return Issue::Resolve,
                        NetworkError::ServerName(_)
                        | NetworkError::TlsInit(_)
                        | NetworkError::EmptySystemRootStore { .. }
                        | NetworkError::TlsHandshake(_) => return Issue::Tls,
                        _ => {}
                    }
                }
                match find_source::<io::Error>(self).map(io::Error::kind) {
                    Some(io::ErrorKind::ConnectionRefused) => Issue::Refused,
                    Some(io::ErrorKind::TimedOut) => Issue::Timeout,
                    _ => Issue::Other,
                }
            }
            _ => Issue::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use moq_client::errors::MoqClientError;
    use moq_proto::connection_driver::ConnectionClose;
    use yams_diagnostics::{ResultExt, frame};

    use super::*;

    #[test]
    fn empty_system_roots_and_quic_crypto_alerts_classify_as_tls_issues() {
        let empty_roots = Err::<(), _>(MoqClientError::ClientUtils(
            client_utils::errors::ClientUtilsError::Network(NetworkError::EmptySystemRootStore {
                load_errors: 1,
                rejected: 0,
            }),
        ))
        .ctx(CaptureFailure::Moq, |e| {
            frame!("capture.moq").with_reason(e.diagnostic())
        })
        .unwrap_err();
        assert_eq!(empty_roots.issue(), CaptureIssue::Tls);

        for close in [
            ConnectionClose::Transport(0x012a),
            ConnectionClose::PeerTransport(0x0130),
        ] {
            let crypto_err = Err::<(), _>(MoqClientError::ConnectionClosed(close))
                .ctx(CaptureFailure::Moq, |e| {
                    frame!("capture.moq").with_reason(e.diagnostic())
                })
                .unwrap_err();
            assert_eq!(crypto_err.issue(), CaptureIssue::Tls);
        }

        let non_crypto = Err::<(), _>(MoqClientError::ConnectionClosed(
            ConnectionClose::Transport(0x000a),
        ))
        .ctx(CaptureFailure::Moq, |e| {
            frame!("capture.moq").with_reason(e.diagnostic())
        })
        .unwrap_err();
        assert_eq!(non_crypto.issue(), CaptureIssue::Other);
    }
}
