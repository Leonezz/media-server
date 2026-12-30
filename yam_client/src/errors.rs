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

#[derive(Debug, Error)]
pub enum TurnConfigError {
    #[error("only turn: and turns: schemes are supported")]
    Scheme,
    #[error("unsupported TURN transport parameter")]
    UnsupportedTransport,
    #[error("RFC 6062 TCP peer relay requires TCP or TLS TURN control transport")]
    TcpPeerRequiresTcpControl,
    #[error("missing TURN server host")]
    MissingHost,
    #[error("TURN --count must be positive")]
    EmptyProbe,
    #[error("TURN --payload-bytes must be in 8..=65535, got {0}")]
    PayloadBytes(usize),
    #[error("TURN --timeout must be positive")]
    ZeroTimeout,
    #[error("TURN --timeout exceeds representable clock range")]
    TimeoutTooLarge,
}

#[with_context]
#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("invalid --ice-server #{number}")]
    IceServer { number: usize, source: ContextError },

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[context]
    #[error("could not stage recording")]
    RecordingOpen,
    #[error("recording stopped before any media sample arrived")]
    EmptyRecording,
    #[error(
        "recording has no decodable video start for the current configuration (skipped {skipped} video samples)"
    )]
    MissingRandomAccess { skipped: u64 },
    #[context]
    #[error("could not flush recording")]
    RecordingFlush,
    #[context]
    #[error("could not sync recording")]
    RecordingSync,
    #[context]
    #[error("could not stage packet capture")]
    TapOpen,
    #[context]
    #[error("could not write packet capture")]
    TapWrite,
    #[error("packet capture queue full, recording abandoned")]
    TapOverflow,
    #[error("packet capture identity space exhausted, recording abandoned")]
    TapSequenceExhausted,
    #[error("packet capture queued unit limit exceeded, recording abandoned")]
    TapUnitOverflow {
        queued_limit: usize,
        requested: usize,
    },
    #[error("packet capture writer stopped unexpectedly")]
    TapWriterStopped,
    #[context]
    #[error("could not finalize packet capture")]
    TapFinish,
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

    #[context]
    #[error("local FLV input failed")]
    FlvInput,

    #[error("http-flv client error: {0}")]
    HttpFlv(#[from] httpflv_client::errors::HttpFlvClientError),

    #[error("http-fmp4 client error: {0}")]
    HttpFmp4(#[from] httpfmp4_client::errors::HttpFmp4ClientError),

    #[context]
    #[error("local MPEG-TS input failed")]
    TsInput,

    #[error("mpegts client error: {0}")]
    MpegTs(#[from] mpegts_client::errors::MpegTsClientError),

    #[error("mpegts adapter error: {0}")]
    MpegTsAdapter(#[from] mpegts_adapter::MpegTsAdapterError),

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

    #[error("srt client error: {0}")]
    Srt(#[from] srt_client::errors::SrtClientError),

    #[error("srt protocol error: {0}")]
    SrtProto(#[from] srt_proto::SrtProtoError),

    #[error("rist client error: {0}")]
    Rist(#[from] rist_client::errors::RistClientError),

    #[error("rist protocol error: {0}")]
    RistProto(#[from] rist_proto::RistProtoError),

    #[error("webrtc client error: {0}")]
    WebRtc(#[from] webrtc_client::errors::WebRtcClientError),

    #[error("moq client error: {0}")]
    Moq(#[from] moq_client::errors::MoqClientError),
    #[error("GB/T 28181 client error: {0}")]
    Gb28181(#[from] gb28181_client::errors::Gb28181ClientError),
    #[error("ONVIF client error: {0}")]
    Onvif(#[from] onvif_client::errors::OnvifClientError),
    #[context]
    #[error("standalone MoQ fetch failed")]
    MoqFetch,

    #[error("{0}")]
    TurnConfig(#[from] TurnConfigError),
    #[error("TURN echo lost packets: queued={queued}, received={received}")]
    TurnLoss { queued: usize, received: usize },
    #[context(from = turn_client::errors::TurnClientError, diagnostic)]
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

    #[context(from = flv_formats::errors::FLVError, diagnostic)]
    #[error("FLV format operation failed")]
    FlvFormat,

    #[context(from = flv_adapter::errors::FlvAdapterError, diagnostic)]
    #[error("FLV media conversion failed")]
    FlvAdapter,
    #[error(
        "FLV metadata and configuration need {required_bytes} bytes before media, limit {limit_bytes}"
    )]
    FlvPreMediaLimit {
        required_bytes: usize,
        limit_bytes: usize,
    },
    #[error("no compatible FLV media frames")]
    NoFlvMedia { filtered: u64 },
    #[error("no compatible MPEG-TS media frames")]
    NoTsMedia,

    #[context]
    #[error("local AV2 IVF input failed")]
    IvfInput,

    #[context]
    #[error("local elementary video input failed")]
    RawInput,

    #[context]
    #[error("local MP4 input failed")]
    Mp4Input,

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
    #[context]
    #[error("invalid discovery URL")]
    DiscoveryUrl,
    #[context]
    #[error("server discovery request failed")]
    DiscoveryRequest,
    #[context]
    #[error("could not read server discovery body")]
    DiscoveryBody,
    #[context]
    #[error("server discovery deadline exceeded")]
    DiscoveryTimeout,
    #[error("server discovery returned HTTP {status}")]
    DiscoveryStatus { status: u16 },
    #[context]
    #[error("invalid discovery response")]
    DiscoveryJson,

    #[context]
    #[error("could not encode command report")]
    ReportJson,
    #[context]
    #[error("could not write command report")]
    ReportWrite,
    #[context]
    #[error("could not flush command report")]
    ReportFlush,

    #[error("pipeline timed out: {0}")]
    Timeout(&'static str),

    #[error("pipeline timed out: {phase}")]
    TimeoutWithCleanup {
        phase: &'static str,
        #[source]
        cleanup: Box<ClientError>,
    },

    #[error("assertions failed: {}", .0.join("; "))]
    AssertionFailed(Vec<String>),

    #[context]
    #[error("matrix stream check failed")]
    MatrixProbe,

    #[error("matrix test had {0} failing case(s)")]
    MatrixFailed(usize),

    #[error("matrix test had {0} case(s) blocked by an upstream prerequisite")]
    MatrixBlocked(usize),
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
        if matches!(
            find_source::<httpflv_client::errors::HttpFlvClientError>(self),
            Some(httpflv_client::errors::HttpFlvClientError::UnexpectedHttpStatus { status: 406 })
        ) {
            // A foreign server may reject a different track or mode, so keep
            // the actual status and describe the standard-mode rule conditionally.
            let report = DiagnosticReport::capture(self).with_fallback(self.reason());
            return format!(
                "{report}. Check HTTP-FLV tracks. With flv=standard, incompatible audio rejects the request even with tracks=auto. Use flv=enhanced to keep Opus, AC-3 or E-AC-3, or flv=standard&tracks=video for AVC only."
            );
        }
        if let Some(flv_adapter::errors::FlvAdapterError::UnsupportedAudioCodec(codec)) =
            find_source::<flv_adapter::errors::FlvAdapterError>(self)
            && typed_causes::<Self>(self).any(|error| matches!(error, Self::FlvAdapter(_)))
            && !flv_adapter::FlvMuxOptions::STANDARD.supports_audio(*codec)
            && flv_adapter::FlvMuxOptions::enhanced(false).supports_audio(*codec)
        {
            let report = DiagnosticReport::capture(self).with_fallback(self.reason());
            return format!(
                "{report}. Use --flv-mode enhanced to preserve {} audio, or --audio-track none with MP4 input for video only.",
                codec.get_codec_name()
            );
        }
        if let Some(error @ mp4_adapter::errors::Mp4AdapterError::SeekRequired { .. }) =
            find_source::<mp4_adapter::errors::Mp4AdapterError>(self)
        {
            return format!(
                "{error} ({})",
                DiagnosticReport::capture(self).with_fallback(self.reason())
            );
        }
        match self {
            // These messages are composed locally from validated options,
            // identifiers and counters, never from protocol error text.
            Self::InvalidArgument(_)
            | Self::InvalidUrl(_)
            | Self::Timeout(_)
            | Self::MatrixFailed(_)
            | Self::MatrixBlocked(_)
            | Self::AssertionFailed(_)
            | Self::SinkClosed
            | Self::DiscoveryStatus { .. } => return self.to_string(),
            Self::IceServer { .. }
            | Self::TurnConfig(_)
            | Self::TurnLoss { .. }
            | Self::EmptyRecording
            | Self::MissingRandomAccess { .. } => {
                let report = DiagnosticReport::capture(self).with_fallback(self.reason());
                return format!("{self} ({report})");
            }
            Self::TimeoutWithCleanup { cleanup, .. } => {
                return format!("{self}. Cleanup failed: {}", cleanup.public_message());
            }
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
        DiagnosticReport::capture(self)
            .with_fallback(self.reason())
            .to_string()
    }

    /// Log projections never expose local backup paths or argument text.
    pub(crate) fn reason(&self) -> Reason {
        match self {
            Self::EmptyRecording => return reason!("recording.no_media"),
            Self::MissingRandomAccess { skipped } => {
                return reason!("recording.no_random_access", skipped = *skipped);
            }
            _ => {}
        }
        if let Self::RecordingRollback { failures, .. } = self {
            return reason!("recording.rollback", failures = failures.len());
        }
        if matches!(self, Self::Timeout(_) | Self::TimeoutWithCleanup { .. }) {
            return reason!("client.timeout");
        }
        if let Some(utils) = find_source::<ClientUtilsError>(self) {
            return utils.reason();
        }
        if let Some(reason) =
            find_source::<wire_codec::WireCodecError>(self).and_then(Diagnostic::diagnostic)
        {
            return reason;
        }
        if let Some(error) = find_source::<io::Error>(self) {
            return error.diagnostic_or("client.io");
        }
        match self {
            Self::TapOverflow => reason!("client.tap_overflow"),
            Self::TapSequenceExhausted => reason!("client.tap_sequence_exhausted"),
            Self::TapUnitOverflow {
                queued_limit,
                requested,
            } => reason!(
                "client.tap_unit_overflow",
                queued_limit = *queued_limit,
                requested = *requested
            ),
            Self::TapWriterStopped => reason!("client.tap_writer_stopped"),
            Self::Rtmp(rtmp_client::errors::RtmpClientError::ReadIdleTimeout(_)) => {
                reason!("client.read_timeout")
            }
            Self::HttpFlv(error) => error.diagnostic_or("client.httpflv"),
            Self::HttpFmp4(error) => error.diagnostic_or("client.httpfmp4"),
            Self::IvfInput(error) => error.diagnostic_or("ivf.input"),
            Self::RawInput(error) => error.diagnostic_or("raw.input"),
            Self::TsInput(error) => error.diagnostic_or("mpegts.input"),
            Self::MpegTs(error) => error.diagnostic_or("client.mpegts"),
            Self::MpegTsAdapter(error) => error.diagnostic_or("client.mpegts_adapter"),
            Self::Cmaf(error) => error.diagnostic_or("client.cmaf"),
            Self::Hls(error) => error.diagnostic_or("client.hls"),
            Self::Dash(error) => error.diagnostic_or("client.dash"),
            Self::Rtsp(error) => error.diagnostic_or("client.rtsp"),
            Self::Rtmp(error) => error.diagnostic_or("client.rtmp"),
            Self::Srt(error) => error.diagnostic_or("client.srt"),
            Self::SrtProto(error) => error.diagnostic_or("client.srt_proto"),
            Self::Rist(error) => error.diagnostic_or("client.rist"),
            Self::RistProto(error) => error.diagnostic_or("client.rist_proto"),
            Self::WebRtc(error) => error.diagnostic_or("client.webrtc"),
            Self::Moq(error) => error.diagnostic_or("client.moq"),
            Self::Gb28181(error) => error.diagnostic_or("client.gb28181"),
            Self::Onvif(error) => error.diagnostic_or("client.onvif"),
            Self::MoqFetch(error) => error.diagnostic_or("client.moq_fetch"),
            Self::TurnConfig(error) => match error {
                TurnConfigError::Scheme => reason!("turn.scheme"),
                TurnConfigError::UnsupportedTransport => reason!("turn.transport"),
                TurnConfigError::TcpPeerRequiresTcpControl => {
                    reason!("turn.tcp_peer_requires_tcp_control")
                }
                TurnConfigError::MissingHost => reason!("turn.missing_host"),
                TurnConfigError::EmptyProbe => reason!("turn.count"),
                TurnConfigError::PayloadBytes(bytes) => {
                    reason!("turn.payload_bytes", bytes = *bytes)
                }
                TurnConfigError::ZeroTimeout | TurnConfigError::TimeoutTooLarge => {
                    reason!("turn.timeout_value")
                }
            },
            Self::TurnLoss { queued, received } => {
                reason!("turn.echo_loss", queued = *queued, received = *received)
            }
            Self::Turn(e) => e.diagnostic_or("client.turn"),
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
            Self::FlvInput(error) | Self::FlvAdapter(error) | Self::FlvFormat(error) => {
                error.diagnostic_or("client.flv")
            }
            Self::FlvPreMediaLimit {
                required_bytes,
                limit_bytes,
            } => reason!(
                "recording.flv_pre_media_limit",
                required_bytes = *required_bytes,
                limit_bytes = *limit_bytes
            ),
            Self::NoTsMedia => reason!("recording.ts_no_media"),
            Self::NoFlvMedia { filtered } => {
                reason!("recording.flv_no_media", filtered = *filtered)
            }
            Self::Mp4Input(err) => err.diagnostic_or("mp4.input"),
            Self::Mp4Adapter(error) => error.diagnostic_or("client.mp4"),
            Self::Certificate(_) => reason!("client.ca_certificate"),
            Self::DiscoveryUrl(_) => reason!("client.invalid_url"),
            Self::DiscoveryTimeout(_) => reason!("client.timeout"),
            Self::DiscoveryJson(_) => reason!("client.invalid_json"),
            Self::ReportJson(_) => reason!("client.report_json"),
            Self::SinkClosed => reason!("client.sink_closed"),
            Self::IceServer { source, .. } => source.diagnostic_or("client.ice_server"),
            Self::InvalidArgument(_) => reason!("client.invalid_argument"),
            Self::InvalidUrl(_) => reason!("client.invalid_url"),
            Self::DiscoveryStatus { status } => reason!("http.status", status = *status),
            Self::MatrixProbe(_) => reason!("matrix.stream_probe"),
            Self::MatrixFailed(count) => reason!("client.matrix", cases = *count),
            Self::MatrixBlocked(count) => reason!("client.matrix_blocked", cases = *count),
            Self::AssertionFailed(items) => reason!("client.assertion", failures = items.len()),
            _ => reason!("client.failure"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::errors::ClientUtilsError;

    #[test]
    fn httpflv_406_suggests_explicit_video_without_claiming_the_reason() {
        let message = ClientError::HttpFlv(
            httpflv_client::errors::HttpFlvClientError::UnexpectedHttpStatus { status: 406 },
        )
        .public_message();
        for field in [
            "status=406",
            "tracks=auto",
            "flv=standard&tracks=video",
            "flv=enhanced",
        ] {
            assert!(message.contains(field), "{message}");
        }
    }

    #[test]
    fn public_output_keeps_status_codes_and_excludes_unreviewed_sources() {
        let err = ClientError::ClientUtils(ClientUtilsError::HttpStatus {
            status: 401,
            reason: "PRIVATE_CHALLENGE".into(),
        });
        assert_eq!(err.public_message(), "http.status status=401");
        let err = ClientError::Io(io::Error::other("PRIVATE_URL"));
        assert_eq!(err.public_message(), "io.failure");
        let err = ClientError::Io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PRIVATE_PATH",
        ));
        assert_eq!(err.public_message(), "io.permission_denied");
        let err = ClientError::Rtsp(rtsp_client::errors::RtspClientError::AuthenticationFailed {
            method: "DESCRIBE",
            detail: "PRIVATE_USER".into(),
        });
        assert_eq!(err.public_message(), "rtsp.authentication method=DESCRIBE");
        let err = ClientError::Moq(moq_client::errors::MoqClientError::Timeout(
            moq_client::errors::TimeoutStage::PublishDrain,
        ));
        assert_eq!(err.public_message(), "client.timeout stage=publish_drain");
    }

    #[test]
    fn segmented_manifest_failures_reach_the_cli_without_signed_urls_or_xml_tokens() {
        use dash_client::engine::{DashPullEngine, DashPullMode};
        use hls_client::engine::{HlsPullEngine, HlsPullMode, HlsTrackRole};

        let url = url::Url::parse("https://user:PRIVATE@example.org/play?sig=PRIVATE").unwrap();
        let mut hls = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default());
        let playlist =
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=999999999999999999999999\nseg?sig=PRIVATE\n";
        for (fetch, role) in [(1, HlsTrackRole::Primary), (2, HlsTrackRole::Audio)] {
            let error =
                ClientError::from(hls.schedule_playlist_for(role, &url, playlist).unwrap_err());
            assert!(find_source::<std::num::ParseIntError>(&error).is_some());
            let text = error.public_message();
            let role = if fetch == 1 { "primary" } else { "audio" };
            assert!(
                text.contains("hls.invalid_number field=BANDWIDTH"),
                "{text}"
            );
            assert!(text.contains(&format!("byte_offset={}", playlist.find("999").unwrap())));
            assert!(
                text.contains(&format!("role={role} fetch={fetch}")),
                "{text}"
            );
            assert!(text.contains("clients/hls/src/engine.rs:"));
            assert!(!text.contains("PRIVATE"));
        }
        let mut dash = DashPullEngine::new(DashPullMode::AutoLowLatency, None, Default::default());
        let mpd = "<MPD profiles='p' minBufferTime='PT1S'><Period></PRIVATE></MPD>";
        let error = ClientError::from(dash.schedule_manifest_at(&url, mpd, 0).unwrap_err());
        let text = error.public_message();
        assert!(text.contains("xml.mismatched_closing_tag"), "{text}");
        assert!(text.contains("dash.parse_mpd") && text.contains("fetch=1"));
        assert!(text.contains("xml.read") && text.contains("wire/src/xml.rs:"));
        assert!(!text.contains("PRIVATE"));
    }

    #[test]
    fn template_and_url_failures_keep_their_site_but_never_render_the_target() {
        use dash_client::engine::{DashPullEngine, DashPullMode};
        use hls_client::engine::resolve_hls_url;

        let url = url::Url::parse("https://example.org/manifest?sig=PRIVATE").unwrap();
        let error =
            ClientError::from(resolve_hls_url(&url, "https://PRIVATE:invalid/foo").unwrap_err());
        assert!(find_source::<url::ParseError>(&error).is_some());
        let text = error.public_message();
        assert!(
            text.contains("hls.invalid_url") && text.contains("yam_client/src/errors.rs:"),
            "{text}"
        );
        assert!(!text.contains("PRIVATE"));

        let mut engine =
            DashPullEngine::new(DashPullMode::AutoLowLatency, None, Default::default());
        let mpd = r#"<MPD profiles="p" minBufferTime="PT1S" mediaPresentationDuration="PT1S">
          <Period><AdaptationSet contentType="video">
            <SegmentTemplate initialization="init-$PRIVATE$.mp4?sig=PRIVATE" duration="1" media="$Number$.m4s"/>
            <Representation id="PRIVATE" bandwidth="2048"/>
          </AdaptationSet></Period>
        </MPD>"#;
        let error = ClientError::from(engine.schedule_manifest_at(&url, mpd, 0).unwrap_err());
        let text = error.public_message();
        assert!(text.contains("dash.template_identifier"), "{text}");
        assert!(text.contains("dash.initialization_url") && text.contains("bandwidth=2048"));
        assert!(text.contains("dash.expand_template") && text.contains("byte_offset=5"));
        assert!(!text.contains("PRIVATE"));
    }

    #[test]
    fn cmaf_progress_and_mp4_field_classifications_survive_the_protocol_boundary() {
        use cmaf_client::errors::CmafClientError;
        use httpfmp4_client::errors::HttpFmp4ClientError;
        use mp4_formats::{errors::Mp4FormatError, fourcc::FourCC};

        let error = ClientError::Cmaf(CmafClientError::EarlyServerResponse {
            status: 413,
            bytes_sent: 289,
        });
        assert_eq!(
            error.public_message(),
            "cmaf.early_response status=413 bytes_sent=289"
        );
        let mp4 = Mp4FormatError::InvalidField {
            box_type: FourCC::MDHD,
            field: "timescale",
            reason: "PRIVATE".into(),
        };
        let error = ClientError::HttpFmp4(HttpFmp4ClientError::Mp4Format(mp4));
        let text = error.public_message();
        assert!(
            text.contains("mp4.invalid_field") && text.contains("field=timescale"),
            "{text}"
        );
        assert!(!text.contains("PRIVATE"));
    }

    #[test]
    fn cancellation_survives_an_io_payload_and_dial_wrapper() {
        let inner = client_utils::errors::NetworkError::Dial {
            stage: client_utils::dial::DialStage::Connect,
            source: Box::new(client_utils::errors::NetworkError::Io(io::Error::other(
                ClientUtilsError::Cancelled,
            ))),
        };
        assert!(ClientError::Io(io::Error::other(inner)).is_cancelled());
        assert!(!ClientError::Io(io::Error::other("cancelled")).is_cancelled());
    }
}
