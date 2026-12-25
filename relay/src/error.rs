use std::fmt;

use client_utils::errors::ClientUtilsError;
use cmaf_client::errors::CmafClientError;
use dash_client::errors::DashClientError;
use hls_client::errors::HlsClientError;
use httpflv_client::errors::HttpFlvClientError;
use httpfmp4_client::errors::HttpFmp4ClientError;
use moq_client::errors::MoqClientError;
use rtmp_client::errors::RtmpClientError;
use rtsp_client::errors::RtspClientError;
use stream_center::{errors::StreamCenterError, events::PublishError};
use webrtc_client::errors::WebRtcClientError;
use yams_diagnostics::{ContextError, Diagnostic, Reason, reason, with_context};

/// Keep original failures available for retry decisions without formatting
/// transport errors, URLs, userinfo or rejected frame contents.
#[with_context]
#[derive(thiserror::Error)]
pub enum RelayError {
    #[error("invalid relay endpoint")]
    InvalidEndpoint,
    #[context(from = url::ParseError)]
    #[error("invalid relay URL syntax")]
    UrlSyntax,
    #[error("local stream name exceeds the center limit")]
    LocalNameTooLong,
    #[error("protocol is not supported in this direction")]
    UnsupportedProtocol,
    #[error("endpoint options conflict with the URL or protocol")]
    InvalidOptions,
    #[error("relay endpoint policy rejected the URL")]
    Policy(#[from] ClientUtilsError),
    #[error("RTMP transfer failed")]
    Rtmp(#[from] RtmpClientError),
    #[error("RTSP transfer failed")]
    Rtsp(#[from] RtspClientError),
    #[error("HTTP-FLV transfer failed")]
    HttpFlv(#[from] HttpFlvClientError),
    #[error("HTTP-fMP4 transfer failed")]
    HttpFmp4(#[from] HttpFmp4ClientError),
    #[error("HLS transfer failed")]
    Hls(#[from] HlsClientError),
    #[error("DASH transfer failed")]
    Dash(#[from] DashClientError),
    #[error("CMAF upload failed")]
    Cmaf(#[from] CmafClientError),
    #[error("WebRTC transfer failed")]
    WebRtc(#[from] WebRtcClientError),
    #[error("invalid MoQ certificate fingerprint list")]
    InvalidMoqPins,
    #[error("MoQ transfer failed")]
    Moq(#[from] MoqClientError),
    #[error("SRT transfer failed")]
    Srt(#[from] srt_client::SrtClientError),
    #[error("SRT protocol error")]
    SrtProto(#[from] srt_proto::SrtProtoError),
    #[error("RIST transfer failed")]
    Rist(#[from] rist_client::RistClientError),
    #[error("RIST protocol error")]
    RistProto(#[from] rist_proto::RistProtoError),
    #[error("stream center operation failed")]
    Center(#[from] StreamCenterError),
    #[error("local publication rejected a frame")]
    Ingress(#[from] PublishError),
    #[error("relay did not receive a media sample before EOF")]
    EmptySource,
    #[context]
    #[error("relay media progress deadline elapsed")]
    MediaTimeout,
    #[context]
    #[error("relay output did not drain in time")]
    DrainTimeout,
    #[error("release of the local resource was not confirmed")]
    Close(#[source] StreamCenterError),
    #[context]
    #[error("release of the local resource timed out")]
    CloseTimeout,
    #[error("transfer failed and local release is unconfirmed")]
    Unconfirmed {
        source: ContextError,
        cleanup: Box<Self>,
    },
}

impl fmt::Debug for RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Diagnostic for RelayError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::InvalidEndpoint | Self::UrlSyntax(_) => reason!("relay.invalid_endpoint"),
            Self::LocalNameTooLong => reason!("relay.local_name_too_long"),
            Self::UnsupportedProtocol => reason!("relay.unsupported_protocol"),
            Self::InvalidOptions => reason!("relay.invalid_options"),
            Self::Policy(error) => error.reason(),
            Self::Rtmp(error) => return error.diagnostic(),
            Self::Rtsp(error) => return error.diagnostic(),
            Self::HttpFlv(error) => return error.diagnostic(),
            Self::HttpFmp4(error) => return error.diagnostic(),
            Self::Hls(error) => return error.diagnostic(),
            Self::Dash(error) => return error.diagnostic(),
            Self::Cmaf(error) => return error.diagnostic(),
            Self::WebRtc(error) => return error.diagnostic(),
            Self::InvalidMoqPins => reason!("relay.invalid_moq_pins"),
            Self::Moq(error) => return error.diagnostic(),
            Self::Srt(error) => return error.diagnostic(),
            Self::SrtProto(error) => return error.diagnostic(),
            Self::Rist(error) => return error.diagnostic(),
            Self::RistProto(error) => return error.diagnostic(),
            Self::Center(error) | Self::Close(error) => error.reason(),
            Self::Ingress(error) => error.reason(),
            Self::EmptySource => reason!("relay.empty_source"),
            Self::MediaTimeout(_) => reason!("relay.media_timeout"),
            Self::DrainTimeout(_) => reason!("relay.drain_timeout"),
            Self::CloseTimeout(_) => reason!("relay.close_timeout"),
            Self::Unconfirmed { source, .. } => source.diagnostic_or("relay.unconfirmed"),
        })
    }
}
