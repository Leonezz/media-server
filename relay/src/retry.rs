use std::time::Duration;

use client_utils::errors::ClientUtilsError;
use httpflv_client::errors::HttpFlvClientError;
use media_core::delivery::DeliveryError;
use moq_client::errors::{MoqClientError, PublishFailure};
use moq_formats::transport::error_codes::RequestErrorCode;
use moq_proto::{connection_driver::ConnectionClose, errors::MoqProtoError};
use rtmp_client::errors::RtmpClientError;
use rtsp_client::errors::RtspClientError;
use stream_center::{errors::StreamCenterError, events::PublishError};

use crate::RelayError;

const STABLE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Backoff {
    failures: u32,
}

impl Backoff {
    pub(super) fn next(&mut self, media_duration: Duration) -> Duration {
        if media_duration >= STABLE {
            self.failures = 0;
        }
        let ceiling_ms = (500_u64 << self.failures.min(6)).min(30_000);
        self.failures = self.failures.saturating_add(1);
        Duration::from_millis(rand::random_range(ceiling_ms / 2..=ceiling_ms))
    }
}

fn retry_status(status: u16) -> bool {
    matches!(status, 404 | 408 | 425 | 429 | 500..=599)
}

fn transport(error: &ClientUtilsError) -> bool {
    match error {
        ClientUtilsError::Dial { source, .. } => transport(source),
        ClientUtilsError::HttpStatus { status, .. } => retry_status(*status),
        ClientUtilsError::HttpProtocol(error) => error.is_transport_interruption(),
        ClientUtilsError::Io(_)
        | ClientUtilsError::DialTimeout(_)
        | ClientUtilsError::DeliveryTimeout
        | ClientUtilsError::Delivery(DeliveryError::Overloaded | DeliveryError::RecoveryTimeout) => {
            true
        }
        _ => false,
    }
}

fn retry_moq(error: &MoqClientError) -> bool {
    use ConnectionClose as Close;
    use MoqClientError as Moq;
    use RequestErrorCode as Request;

    match error {
        Moq::ClientUtils(error) => transport(error),
        Moq::Proto(error) => matches!(error.as_ref(),
            MoqProtoError::ConnectRejected(status) if retry_status(*status)),
        Moq::RequestRejected { code } => matches!(
            code,
            Request::TrackDoesNotExist
                | Request::GoingAway
                | Request::TooFarBehind
                | Request::Timeout
                | Request::InternalError
        ),
        // No generic retry on transport codes. They include rejected
        // certificates and pin mismatches, as well as protocol violations.
        Moq::ConnectionClosed(close) => matches!(
            close,
            Close::UpstreamEnded
                | Close::UpstreamFailed
                | Close::ServerShutdown
                | Close::Reset
                | Close::IdleTimeout
                | Close::SetupTimeout
                | Close::SendBudget
        ),
        Moq::DnsResolution(_)
        | Moq::NoAddresses
        | Moq::Socket(_)
        | Moq::Timeout(_)
        | Moq::PublishFailed(PublishFailure::QueueFull) => true,
        _ => false,
    }
}

impl RelayError {
    pub(super) fn retryable(&self) -> bool {
        use HttpFlvClientError as Flv;
        use RtmpClientError as Rtmp;
        use RtspClientError as Rtsp;
        use StreamCenterError as Center;
        use cmaf_client::errors::CmafClientError as Cmaf;
        use dash_client::errors::DashClientError as Dash;
        use hls_client::errors::HlsClientError as Hls;
        use httpfmp4_client::errors::HttpFmp4ClientError as Fmp4;
        use webrtc_client::errors::WebRtcClientError as Rtc;

        match self {
            Self::Moq(error) => retry_moq(error),
            Self::Rtmp(Rtmp::ClientUtils(e))
            | Self::Rtsp(Rtsp::ClientUtils(e))
            | Self::HttpFlv(Flv::ClientUtils(e))
            | Self::HttpFmp4(Fmp4::ClientUtils(e))
            | Self::Hls(Hls::ClientUtils(e))
            | Self::Dash(Dash::ClientUtils(e))
            | Self::Cmaf(Cmaf::ClientUtils(e))
            | Self::WebRtc(Rtc::ClientUtils(e)) => transport(e),
            Self::HttpFlv(Flv::UnexpectedHttpStatus { status })
            | Self::HttpFmp4(Fmp4::UnexpectedHttpStatus { status })
            | Self::Hls(Hls::UnexpectedHttpStatus { status })
            | Self::Dash(Dash::UnexpectedHttpStatus { status })
            | Self::Cmaf(Cmaf::UnexpectedHttpStatus { status })
            | Self::WebRtc(Rtc::UnexpectedHttpStatus { status }) => retry_status(*status),
            Self::Rtsp(Rtsp::UnexpectedStatus { status, .. }) => retry_status(u16::from(*status)),
            Self::Rtmp(
                Rtmp::Io(_)
                | Rtmp::UnexpectedEof(_)
                | Rtmp::ReadIdleTimeout(_)
                | Rtmp::WriteStallTimeout(_)
                | Rtmp::CommandRejected {
                    code: "NetStream.Play.StreamNotFound",
                    ..
                },
            )
            | Self::Rtsp(
                Rtsp::Io(_)
                | Rtsp::UnexpectedEof(_)
                | Rtsp::ReadIdleTimeout(_)
                | Rtsp::WriteStallTimeout(_),
            )
            | Self::HttpFlv(Flv::ReadIdleTimeout(_) | Flv::UnexpectedEof { .. })
            | Self::HttpFmp4(Fmp4::ReadIdleTimeout(_))
            | Self::Hls(
                Hls::ReadIdleTimeout(_) | Hls::MissingSegment { .. } | Hls::MissingPart { .. },
            )
            | Self::Dash(Dash::ReadIdleTimeout(_) | Dash::MissingSegment { .. })
            | Self::Cmaf(Cmaf::WriteStallTimeout(_))
            | Self::WebRtc(
                Rtc::Io(_)
                | Rtc::Write(_)
                | Rtc::Dial(_)
                | Rtc::Socket(_)
                | Rtc::Timeout(_)
                | Rtc::PeerClosed,
            )
            | Self::Center(
                Center::Busy
                | Center::StreamNotFound(_)
                | Center::DuplicateStream(_)
                | Center::PublicationChanged
                | Center::SourceFailed
                | Center::Delivery(DeliveryError::Overloaded | DeliveryError::RecoveryTimeout),
            )
            | Self::Ingress(PublishError::Closed(_) | PublishError::Full(_))
            | Self::EmptySource
            | Self::MediaTimeout
            | Self::DrainTimeout => true,
            // New failure modes require an explicit retry decision. In particular
            // never retry unconfirmed releases, denials or incompatible media.
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_and_reset_depend_on_media_progress() {
        let mut delay = Backoff::default();
        for ceiling in [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000] {
            let ms = delay.next(Duration::ZERO).as_millis();
            assert!((ceiling / 2..=ceiling).contains(&ms));
        }
        assert!(delay.next(STABLE) <= Duration::from_millis(500));
    }

    #[test]
    fn missing_upstream_can_appear_but_denial_or_unconfirmed_release_is_terminal() {
        for (status, retry) in [(401, false), (403, false), (404, true), (503, true)] {
            let error = RelayError::HttpFlv(HttpFlvClientError::UnexpectedHttpStatus { status });
            assert_eq!(error.retryable(), retry);
        }
        let rejected = |code| {
            RelayError::Rtmp(RtmpClientError::CommandRejected {
                stage: "play",
                code,
            })
        };
        assert!(rejected("NetStream.Play.StreamNotFound").retryable());
        assert!(!rejected("NetStream.Play.Rejected").retryable());
        assert!(!RelayError::CloseTimeout.retryable());
    }

    #[test]
    fn moq_retries_availability_but_never_credentials_or_tls_failures() {
        let rejected =
            |code| RelayError::from(MoqClientError::RequestRejected { code }).retryable();
        assert!(rejected(RequestErrorCode::TrackDoesNotExist));
        assert!(!rejected(RequestErrorCode::Unauthorized));
        assert!(!rejected(RequestErrorCode::ExpiredAuthToken));
        let closed =
            |reason| RelayError::from(MoqClientError::ConnectionClosed(reason)).retryable();
        assert!(closed(ConnectionClose::ServerShutdown));
        assert!(!closed(ConnectionClose::GrantExpired));
        assert!(!closed(ConnectionClose::Transport(0x12a)));
        let connect = |code| {
            RelayError::from(MoqClientError::from(MoqProtoError::ConnectRejected(code))).retryable()
        };
        assert!(connect(503));
        assert!(!connect(403));
    }

    #[test]
    fn webrtc_transport_loss_retries_but_denials_and_incompatible_tracks_stop() {
        use webrtc_client::errors::WebRtcClientError as Rtc;

        assert!(RelayError::from(Rtc::PeerClosed).retryable());
        assert!(RelayError::from(Rtc::Timeout("ICE consent expired")).retryable());
        assert!(RelayError::from(Rtc::UnexpectedHttpStatus { status: 404 }).retryable());
        assert!(!RelayError::from(Rtc::UnexpectedHttpStatus { status: 403 }).retryable());
        assert!(!RelayError::from(Rtc::NoSupportedMediaTracks).retryable());
    }
}
