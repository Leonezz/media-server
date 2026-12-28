use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, find_source, log_failure, reason, with_context};

use mp4_adapter::errors::Mp4AdapterError;
use server_utils::{auth::AuthError, params::ParamError};
use stream_center::errors::StreamCenterError;
use webrtc_signaling::WebRtcSignalingError;

use crate::sessions::{
    cmaf::errors::CmafIngestSessionError, cmaf_packager::errors::CmafPackagerError,
    httpflv::errors::HttpFlvSessionError, httpfmp4::errors::HttpFmp4SessionError,
    lookahead::LookaheadLimit,
};

#[with_context]
#[derive(Error)]
pub enum HttpServerError {
    #[context(from = std::io::Error, diagnostic)]
    #[error("HTTP listener failed")]
    Serve,
    #[context]
    #[error("VOD file operation failed")]
    VodFile,
    #[error("HTTP-FLV session failed")]
    Flv(#[from] HttpFlvSessionError),
    #[error("HTTP-fMP4 session failed")]
    Fmp4(#[from] HttpFmp4SessionError),
    #[error("CMAF ingest failed")]
    Ingest(#[from] CmafIngestSessionError),
    #[context(from = tokio::sync::watch::error::RecvError)]
    #[error("HTTP discovery closed before publication")]
    DiscoveryClosed,
    #[context]
    #[error("DASH manifest encoding failed")]
    DashManifest,
    #[error("CMAF packaging failed")]
    Packager(#[from] CmafPackagerError),
    #[context]
    #[error("invalid relay control request")]
    RelayBody,
    #[context]
    #[error("WebRTC signaling request body failed")]
    SignalingBody,
    #[context]
    #[error("invalid WebRTC signaling response header")]
    SignalingHeader,
    #[error("WebRTC signaling failed")]
    Signaling(#[from] WebRtcSignalingError),
    #[error("HTTP request failed ({0})")]
    Request(StatusCode),
    #[error("HTTP authorization failed")]
    Authorization(#[from] AuthError),
    #[error("invalid HTTP request parameters")]
    Parameters(#[from] ParamError),
}

// Header values, signaling messages and origin errors are not public output.
impl std::fmt::Debug for HttpServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

pub type HttpServerResult<T> = Result<T, HttpServerError>;

impl From<StatusCode> for HttpServerError {
    fn from(status: StatusCode) -> Self {
        Self::Request(status)
    }
}

fn flv_status(value: &HttpFlvSessionError) -> StatusCode {
    use HttpFlvSessionError::{NoCompatibleTracks, StreamCenterError as Center};
    match value {
        HttpFlvSessionError::Forbidden => StatusCode::FORBIDDEN,
        Center(StreamCenterError::StreamNotFound(_)) => StatusCode::NOT_FOUND,
        Center(
            StreamCenterError::Busy
            | StreamCenterError::Closed
            | StreamCenterError::Delivery(_)
            | StreamCenterError::Source(_)
            | StreamCenterError::PublicationChanged,
        )
        | HttpFlvSessionError::ControlTimeout(_)
        | HttpFlvSessionError::LookaheadOverflow(_) => StatusCode::SERVICE_UNAVAILABLE,
        Center(StreamCenterError::InvalidLayer(_)) => StatusCode::BAD_REQUEST,
        NoCompatibleTracks
        | HttpFlvSessionError::UnsupportedStandardAudio(_)
        | Center(StreamCenterError::TrackUnavailable) => StatusCode::NOT_ACCEPTABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn mp4_playback_status(error: &Mp4AdapterError) -> StatusCode {
    if error.requires_new_init()
        || matches!(
            error,
            Mp4AdapterError::UnsupportedCodec(_) | Mp4AdapterError::NoSupportedTracks
        )
    {
        StatusCode::NOT_ACCEPTABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

fn fmp4_status(value: &HttpFmp4SessionError) -> StatusCode {
    use HttpFmp4SessionError as E;
    match value {
        E::Forbidden => StatusCode::FORBIDDEN,
        E::StreamCenterError(StreamCenterError::StreamNotFound(_)) => StatusCode::NOT_FOUND,
        E::StreamCenterError(
            StreamCenterError::Busy
            | StreamCenterError::Closed
            | StreamCenterError::Delivery(_)
            | StreamCenterError::Source(_)
            | StreamCenterError::PublicationChanged,
        )
        | E::ControlTimeout(_)
        | E::LookaheadOverflow(_)
        | E::InitTimeout => StatusCode::SERVICE_UNAVAILABLE,
        E::StreamCenterError(StreamCenterError::InvalidLayer(_)) => StatusCode::BAD_REQUEST,
        E::NoCompatibleTracks | E::StreamCenterError(StreamCenterError::TrackUnavailable) => {
            StatusCode::NOT_ACCEPTABLE
        }
        E::Mp4AdapterError(error) => mp4_playback_status(error),
        E::StreamCenterError(StreamCenterError::RequestTooLarge) => StatusCode::PAYLOAD_TOO_LARGE,
        E::Mux(_) | E::Io(_) | E::StreamCenterError(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn ingest_status(value: &CmafIngestSessionError) -> StatusCode {
    use CmafIngestSessionError as E;
    match value {
        E::Forbidden => StatusCode::FORBIDDEN,
        E::StreamCenterError(StreamCenterError::DuplicateStream(_)) => StatusCode::CONFLICT,
        E::StreamCenterError(
            StreamCenterError::Busy | StreamCenterError::Closed | StreamCenterError::Delivery(_),
        )
        | E::ControlTimeout(_)
        | E::PublishClosed
        | E::PublishFull => StatusCode::SERVICE_UNAVAILABLE,
        E::InvalidStream(_) | E::Mp4AdapterError(_) | E::BodyRead(_) => StatusCode::BAD_REQUEST,
        E::StreamCenterError(StreamCenterError::RequestTooLarge) | E::FrameTooLarge(_) => {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        E::InitTimeout | E::ReadIdleTimeout => StatusCode::REQUEST_TIMEOUT,
        E::Io(_) | E::StreamCenterError(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn packager_status(value: &CmafPackagerError) -> StatusCode {
    use CmafPackagerError as E;
    match value {
        E::Forbidden => StatusCode::FORBIDDEN,
        E::StreamCenterError(
            StreamCenterError::StreamNotFound(_) | StreamCenterError::InvalidLayer(_),
        )
        | E::NotFound => StatusCode::NOT_FOUND,
        E::StreamCenterError(
            StreamCenterError::Busy
            | StreamCenterError::Closed
            | StreamCenterError::Delivery(_)
            | StreamCenterError::PublicationChanged
            | StreamCenterError::Source(_),
        )
        | E::ControlTimeout(_)
        | E::SubscribeTimeout(_)
        | E::LookaheadOverflow(_)
        | E::WindowLimit(_)
        | E::InitTimeout
        | E::BlockTimeout => StatusCode::SERVICE_UNAVAILABLE,
        E::BadRequest(_) => StatusCode::BAD_REQUEST,
        E::NoCompatibleTracks
        | E::UnsupportedAudio(..)
        | E::ConfigurationChanged(_)
        | E::StreamCenterError(StreamCenterError::TrackUnavailable) => StatusCode::NOT_ACCEPTABLE,
        E::Mp4AdapterError(error) => mp4_playback_status(error),
        E::StreamCenterError(StreamCenterError::RequestTooLarge) => StatusCode::PAYLOAD_TOO_LARGE,
        E::Worker(_) | E::StreamCenterError(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn signaling_status(error: &WebRtcSignalingError) -> StatusCode {
    match error {
        WebRtcSignalingError::Forbidden => StatusCode::FORBIDDEN,
        WebRtcSignalingError::BadRequest(_) | WebRtcSignalingError::InvalidDescription(_) => {
            StatusCode::BAD_REQUEST
        }
        WebRtcSignalingError::NotFound(_) => StatusCode::NOT_FOUND,
        WebRtcSignalingError::Conflict(_) => StatusCode::CONFLICT,
        WebRtcSignalingError::PreconditionFailed(_) => StatusCode::PRECONDITION_FAILED,
        WebRtcSignalingError::PreconditionRequired(_) => StatusCode::PRECONDITION_REQUIRED,
        WebRtcSignalingError::Unavailable | WebRtcSignalingError::SourceUnavailable(_) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        WebRtcSignalingError::OutcomeUnknown => StatusCode::SERVICE_UNAVAILABLE,
        WebRtcSignalingError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

impl HttpServerError {
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::Authorization(AuthError::Unauthorized { .. }) => StatusCode::UNAUTHORIZED,
            Self::Authorization(AuthError::Forbidden { .. }) => StatusCode::FORBIDDEN,
            Self::Authorization(AuthError::Unavailable { .. }) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Parameters(_) => StatusCode::BAD_REQUEST,
            Self::DiscoveryClosed(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::Serve(_)
            | Self::VodFile(_)
            | Self::SignalingHeader(_)
            | Self::DashManifest(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Request(status) => *status,
            Self::Flv(error) => flv_status(error),
            Self::Fmp4(error) => fmp4_status(error),
            Self::Ingest(error) => ingest_status(error),
            Self::Packager(error) => packager_status(error),
            Self::SignalingBody(source) | Self::RelayBody(source) => {
                if find_source::<http_body_util::LengthLimitError>(source).is_some() {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else if find_source::<tokio::time::error::Elapsed>(source).is_some() {
                    StatusCode::REQUEST_TIMEOUT
                } else {
                    StatusCode::BAD_REQUEST
                }
            }
            Self::Signaling(error) => signaling_status(error),
        }
    }

    pub(crate) fn reason(&self) -> Reason {
        if let Some(error) = find_source::<StreamCenterError>(self) {
            return error.reason();
        }
        if let Some(limit) = find_source::<LookaheadLimit>(self) {
            return limit.diagnostic_or("http.lookahead");
        }
        if let Some(reason) = find_source::<Mp4AdapterError>(self).and_then(Diagnostic::diagnostic)
        {
            return reason;
        }
        match self {
            Self::DiscoveryClosed(_) => reason!("http.discovery_closed"),
            Self::Flv(HttpFlvSessionError::ControlTimeout(err)) => {
                err.diagnostic_or("http.flv.subscribe_timeout")
            }
            Self::Flv(HttpFlvSessionError::UnsupportedStandardAudio(codec)) => reason!(
                "http.flv.standard_audio_unsupported",
                codec = codec.get_codec_name()
            ),
            Self::Flv(HttpFlvSessionError::LateAudioTrack(codec)) => {
                reason!("http.flv.late_audio_track", codec = codec.get_codec_name())
            }
            Self::Flv(_) => reason!("http.flv"),
            Self::Fmp4(HttpFmp4SessionError::ControlTimeout(err)) => {
                err.diagnostic_or("http.fmp4.subscribe_timeout")
            }
            Self::Fmp4(_) => reason!("http.fmp4"),
            Self::Ingest(CmafIngestSessionError::ControlTimeout(err)) => {
                err.diagnostic_or("cmaf.publish_timeout")
            }
            Self::Ingest(CmafIngestSessionError::BodyRead(_)) => reason!("cmaf.read_body"),
            Self::Ingest(CmafIngestSessionError::PublishClosed) => reason!("publication.closed"),
            Self::Ingest(CmafIngestSessionError::PublishFull) => reason!("publication.full"),
            Self::Ingest(CmafIngestSessionError::FrameTooLarge(bytes)) => {
                reason!("publication.frame_too_large", bytes = *bytes)
            }
            Self::Ingest(_) => reason!("cmaf.ingest"),
            Self::DashManifest(error) => error.diagnostic_or("dash.manifest"),
            Self::Packager(CmafPackagerError::UnsupportedAudio(format, codec)) => reason!(
                "http.segmented.unsupported_audio",
                profile = format.name(),
                codec = codec.get_codec_name()
            ),
            Self::Packager(CmafPackagerError::ControlTimeout(err)) => {
                err.diagnostic_or("cmaf.describe_timeout")
            }
            Self::Packager(CmafPackagerError::SubscribeTimeout(err)) => {
                err.diagnostic_or("cmaf.subscribe_timeout")
            }
            Self::Packager(CmafPackagerError::WindowLimit(_)) => reason!("cmaf.window_limit"),
            Self::Packager(_) => reason!("cmaf.package"),
            Self::RelayBody(e) => e.diagnostic_or("relay.invalid_request"),
            Self::SignalingBody(_) => match self.status() {
                StatusCode::PAYLOAD_TOO_LARGE => reason!("http.body_limit"),
                StatusCode::REQUEST_TIMEOUT => reason!("http.body_timeout"),
                _ => find_source::<std::io::Error>(self)
                    .and_then(Diagnostic::diagnostic)
                    .unwrap_or_else(|| reason!("http.signaling_body")),
            },
            Self::SignalingHeader(_) => reason!("signaling.invalid_header"),
            Self::Signaling(error) => error.diagnostic_or("signaling.failure"),
            Self::Serve(e) => e.diagnostic_or("http.serve"),
            Self::VodFile(e) => e.diagnostic_or("http.vod_file"),
            Self::Request(status) => reason!("http.request", status = status.as_u16()),
            Self::Authorization(error) => error.reason(),
            Self::Parameters(error) => error.diagnostic_or("http.invalid_parameters"),
        }
    }
}

impl Diagnostic for HttpServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(self.reason())
    }
}

impl IntoResponse for HttpServerError {
    fn into_response(self) -> Response {
        let status = self.status();
        match self {
            Self::Authorization(AuthError::Unavailable { .. }) => {
                log_failure!(
                    WARN,
                    "http.authorize",
                    &self,
                    self.reason(),
                    "HTTP authorization unavailable",
                    status = status.as_u16()
                );
                status.into_response()
            }
            Self::Authorization(AuthError::Unauthorized { challenge, .. }) => {
                let mut challenge = HeaderValue::from_str(&challenge.to_string())
                    .unwrap_or_else(|_| HeaderValue::from_static("Bearer"));
                challenge.set_sensitive(true);
                (status, [(header::WWW_AUTHENTICATE, challenge)]).into_response()
            }
            Self::Signaling(WebRtcSignalingError::OutcomeUnknown) => {
                log_failure!(
                    WARN,
                    "http.signaling",
                    &self,
                    self.reason(),
                    "Signaling mutation outcome is unknown",
                    status = status.as_u16()
                );
                (
                    status,
                    axum::Json(serde_json::json!({"code": "outcome_unknown"})),
                )
                    .into_response()
            }
            // The worker already reported this instance. All its waiting readers wake together.
            Self::Packager(
                CmafPackagerError::Worker(_)
                | CmafPackagerError::ConfigurationChanged(_)
                | CmafPackagerError::LookaheadOverflow(_)
                | CmafPackagerError::WindowLimit(_)
                | CmafPackagerError::SubscribeTimeout(_),
            ) => status.into_response(),
            Self::Flv(HttpFlvSessionError::ControlTimeout(_))
            | Self::Fmp4(HttpFmp4SessionError::ControlTimeout(_))
            | Self::Ingest(CmafIngestSessionError::ControlTimeout(_))
            | Self::Packager(CmafPackagerError::ControlTimeout(_)) => {
                log_failure!(
                    WARN,
                    "http.respond",
                    &self,
                    self.reason(),
                    "HTTP stream center control request timed out",
                    status = status.as_u16()
                );
                status.into_response()
            }
            _ => {
                if status == StatusCode::INTERNAL_SERVER_ERROR {
                    log_failure!(
                        ERROR,
                        "http.respond",
                        &self,
                        self.reason(),
                        "HTTP request failed",
                        status = status.as_u16()
                    );
                } else if !matches!(self, Self::Request(_)) {
                    log_failure!(
                        DEBUG,
                        "http.respond",
                        &self,
                        self.reason(),
                        "HTTP request rejected",
                        status = status.as_u16()
                    );
                }
                if let Self::Packager(CmafPackagerError::UnsupportedAudio(format, codec)) = &self {
                    return (
                        status,
                        axum::Json(serde_json::json!({
                            "code": self.reason().code(),
                            "profile": format.name(),
                            "track": "audio",
                            "codec": codec.get_codec_name(),
                        })),
                    )
                        .into_response();
                }
                if let Self::Flv(HttpFlvSessionError::UnsupportedStandardAudio(codec)) = &self {
                    return (
                        status,
                        axum::Json(serde_json::json!({
                            "code": self.reason().code(),
                            "codec": codec.get_codec_name(),
                            "hint": "Standard FLV rejects incompatible audio even with tracks=auto. Use flv=enhanced to keep audio or tracks=video for AVC only."
                        })),
                    ).into_response();
                }
                status.into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_preserves_the_typed_policy_and_parameter_sources_only_in_process() {
        use server_utils::auth::Challenge;
        for (error, status, code) in [
            (
                AuthError::Unauthorized {
                    reason: "PRIVATE_REASON".into(),
                    challenge: Challenge::DigestSha256 {
                        realm: "test".into(),
                        nonce: "PRIVATE_NONCE".into(),
                    },
                },
                StatusCode::UNAUTHORIZED,
                "auth.unauthorized",
            ),
            (
                AuthError::forbidden("PRIVATE_REASON"),
                StatusCode::FORBIDDEN,
                "auth.forbidden",
            ),
            (
                AuthError::unavailable(),
                StatusCode::SERVICE_UNAVAILABLE,
                "auth.unavailable",
            ),
        ] {
            let http = HttpServerError::from(error.clone());
            assert_eq!(find_source::<AuthError>(&http), Some(&error));
            assert_eq!(http.reason().code(), code);
            assert!(!format!("{http:?} {http}").contains("PRIVATE"));
            let response = http.into_response();
            assert_eq!(response.status(), status);
            if status == StatusCode::UNAUTHORIZED {
                let challenge = &response.headers()[header::WWW_AUTHENTICATE];
                assert!(challenge.is_sensitive());
                assert!(challenge.to_str().unwrap().contains("PRIVATE_NONCE"));
                assert!(!format!("{response:?}").contains("PRIVATE"));
            } else {
                assert!(!response.headers().contains_key(header::WWW_AUTHENTICATE));
            }
        }
        let error = HttpServerError::from(ParamError::Duplicate("layer"));
        assert!(matches!(
            find_source::<ParamError>(&error),
            Some(ParamError::Duplicate("layer"))
        ));
        assert_eq!(error.reason().code(), "request.duplicate_parameter");
        assert_eq!(error.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_mutation_outcome_has_a_distinct_retry_signal() {
        let response = HttpServerError::from(WebRtcSignalingError::OutcomeUnknown).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["code"],
            "outcome_unknown"
        );
    }

    #[test]
    fn signaling_preserves_private_causes_and_public_statuses() {
        use yams_diagnostics::{DiagnosticReport, ResultExt};
        for (wrap, status) in [
            (
                WebRtcSignalingError::InvalidDescription as fn(_) -> _,
                StatusCode::BAD_REQUEST,
            ),
            (
                WebRtcSignalingError::SourceUnavailable as fn(_) -> _,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                WebRtcSignalingError::Internal as fn(_) -> _,
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let cause = std::io::Error::other("a=ice-pwd:private");
            let error = Err::<(), _>(cause).at(wrap).unwrap_err();
            let http = HttpServerError::from(error);
            assert!(find_source::<std::io::Error>(&http).is_some());
            let report = DiagnosticReport::capture(&http).with_fallback(http.reason());
            assert_eq!(report.frames().len(), 1);
            assert!(!format!("{report} {http:?} {http}").contains("private"));
            assert_eq!(http.into_response().status(), status);
        }
    }

    #[test]
    fn unavailable_center_is_not_reported_as_a_missing_stream() {
        for error in [StreamCenterError::Busy, StreamCenterError::Closed] {
            let error = HttpServerError::from(HttpFlvSessionError::from(error));
            assert_eq!(
                error.into_response().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }

    #[test]
    fn pull_and_push_status_mappings_distinguish_codec_budget_and_internal_errors() {
        for error in [
            HttpServerError::from(HttpFmp4SessionError::Mp4AdapterError(
                Mp4AdapterError::VideoConfigurationChanged,
            )),
            HttpServerError::from(CmafPackagerError::Mp4AdapterError(
                Mp4AdapterError::AudioConfigurationChanged,
            )),
        ] {
            assert_eq!(error.status(), StatusCode::NOT_ACCEPTABLE);
        }
        assert_eq!(
            HttpServerError::from(HttpFmp4SessionError::Mp4AdapterError(
                Mp4AdapterError::UnsupportedCodec("pcm".into())
            ))
            .into_response()
            .status(),
            StatusCode::NOT_ACCEPTABLE
        );
        assert_eq!(
            HttpServerError::from(HttpFmp4SessionError::Mp4AdapterError(
                Mp4AdapterError::InvalidFragment("internal".into())
            ))
            .into_response()
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            HttpServerError::from(CmafPackagerError::Mp4AdapterError(
                Mp4AdapterError::UnsupportedCodec("pcm".into())
            ))
            .into_response()
            .status(),
            StatusCode::NOT_ACCEPTABLE
        );
        assert_eq!(
            HttpServerError::from(CmafPackagerError::Mp4AdapterError(
                Mp4AdapterError::InvalidFragment("internal".into())
            ))
            .into_response()
            .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            HttpServerError::from(CmafIngestSessionError::FrameTooLarge(1_000_000))
                .into_response()
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }
}
