use std::time::Duration;

use client_utils::{
    dial::DialStage,
    errors::{ClientUtilsError, interrupted_transport},
};
use httpflv_client::errors::HttpFlvClientError;
use media_core::delivery::DeliveryError;
use moq_client::errors::{MoqClientError, PublishFailure};
use moq_formats::transport::error_codes::{RequestErrorCode, StreamResetErrorCode};
use moq_proto::{connection_driver::ConnectionClose, errors::MoqProtoError};
use rtmp_client::errors::RtmpClientError;
use rtsp_client::errors::RtspClientError;
use stream_center::{errors::StreamCenterError, events::PublishError};

use crate::RelayError;

const STABLE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Backoff {
    failures: u64,
}

impl Backoff {
    // Clean local EOF also ends an attempt, without scheduling a retry.
    pub(super) fn record_progress(&mut self, media_duration: Duration) {
        if media_duration >= STABLE {
            self.failures = 0;
        }
    }

    // Report the first retry and powers of two in each unstable period.
    pub(super) fn log_count(&self) -> Option<u64> {
        self.failures.is_power_of_two().then_some(self.failures)
    }

    pub(super) fn next(&mut self) -> Duration {
        let ceiling_ms = (500_u64 << self.failures.min(6)).min(30_000);
        self.failures = self.failures.saturating_add(1);
        Duration::from_millis(rand::random_range(ceiling_ms / 2..=ceiling_ms))
    }
}

fn retry_status(status: u16) -> bool {
    matches!(status, 404 | 408 | 425 | 429 | 500 | 502..=504)
}

fn retry_resolve(error: &(dyn std::error::Error + 'static)) -> bool {
    // lookup_host uses ErrorKind::Other for resolver failures on some platforms.
    interrupted_transport(error)
        || yams_diagnostics::find_source::<std::io::Error>(error)
            .is_some_and(|e| e.kind() == std::io::ErrorKind::Other)
}

fn transport(error: &ClientUtilsError) -> bool {
    match error {
        ClientUtilsError::Dial {
            stage: DialStage::Resolve,
            source,
        } => retry_resolve(source.as_ref()),
        ClientUtilsError::Dial { source, .. } => transport(source),
        ClientUtilsError::HttpStatus { status, .. } => retry_status(*status),
        ClientUtilsError::TlsHandshake(error) => interrupted_transport(error),
        ClientUtilsError::HttpProtocol(error) => error.is_transport_interruption(),
        ClientUtilsError::Io(error) => interrupted_transport(error),
        ClientUtilsError::DialTimeout(_)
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
        // §9.4.1. Wire zero is a no-retry signal. Even an explicit
        // interval never makes a permanent denial or redirect retryable.
        Moq::RequestRejected { code, retry_after } => {
            retry_after.is_some()
                && matches!(
                    code,
                    Request::DoesNotExist
                        | Request::GoingAway
                        | Request::Unavailable
                        | Request::ExcessiveLoad
                        | Request::Timeout
                        | Request::InternalError
                )
        }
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
        Moq::DnsResolution(error) => retry_resolve(error),
        Moq::Socket(error) => interrupted_transport(error),
        // A stopped subgroup is not an acknowledged FIN. Open a fresh
        // publication only for explicit delivery or lag signals.
        Moq::PublishFailed(PublishFailure::StreamStopped { code, .. }) => matches!(
            code,
            StreamResetErrorCode::DeliveryTimeout | StreamResetErrorCode::TooFarBehind
        ),
        Moq::NoAddresses | Moq::Timeout(_) | Moq::PublishFailed(PublishFailure::QueueFull) => true,
        _ => false,
    }
}

impl RelayError {
    pub(super) fn minimum_backoff(&self) -> Duration {
        match self {
            Self::Moq(MoqClientError::RequestRejected {
                retry_after: Some(minimum),
                ..
            }) => *minimum,
            _ => Duration::ZERO,
        }
    }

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
            | Self::WebRtc(Rtc::ClientUtils(e)) => transport(e),
            Self::Cmaf(error) => match error.upload_failure() {
                Cmaf::ClientUtils(error) => transport(error),
                Cmaf::UnexpectedHttpStatus { status } => *status == 409 || retry_status(*status),
                Cmaf::Mp4Adapter(error) => error.requires_new_init(),
                Cmaf::WriteStallTimeout(_) => true,
                _ => false,
            },
            Self::HttpFlv(Flv::UnexpectedHttpStatus { status })
            | Self::HttpFmp4(Fmp4::UnexpectedHttpStatus { status })
            | Self::Hls(Hls::UnexpectedHttpStatus { status })
            | Self::Dash(Dash::UnexpectedHttpStatus { status }) => retry_status(*status),
            // WHIP may still be relinquishing the previous publisher. WHEP
            // returns a conflict when the source changed during negotiation.
            Self::WebRtc(Rtc::UnexpectedHttpStatus { status }) => {
                *status == 409 || retry_status(*status)
            }
            Self::WebRtc(error) if error.is_transport_interruption() => true,
            Self::HttpFmp4(Fmp4::Mp4Adapter(error))
            | Self::Dash(Dash::Mp4Adapter(error)) => error.is_truncated_fragment(),
            Self::Hls(error) if error.is_truncated_segment() => true,
            Self::Rtsp(Rtsp::Datagram(error)) => interrupted_transport(error),
            Self::Rtsp(Rtsp::UnexpectedStatus { status, .. }) => retry_status(u16::from(*status)),
            Self::Rtmp(Rtmp::Io(error)) | Self::Rtsp(Rtsp::Io(error)) => {
                interrupted_transport(error)
            }
            Self::Rtmp(
                Rtmp::PlayBusy { .. }
                | Rtmp::PlayNotFound { .. }
                | Rtmp::PublishBusy { .. }
                | Rtmp::UnexpectedEof(_)
                | Rtmp::ReadIdleTimeout(_)
                | Rtmp::WriteStallTimeout(_),
            )
            | Self::Rtsp(
                Rtsp::UnexpectedEof(_) | Rtsp::ReadIdleTimeout(_) | Rtsp::WriteStallTimeout(_)
                // A new ANNOUNCE can use the current publication's fresh track snapshot.
                | Rtsp::UnannouncedTrack { .. }
                | Rtsp::MissingTrackConfig { .. }
                | Rtsp::PublicationProbeLimit { .. },
            )
            | Self::HttpFlv(Flv::ReadIdleTimeout(_) | Flv::UnexpectedEof { .. })
            | Self::HttpFmp4(Fmp4::ReadIdleTimeout(_))
            | Self::Hls(
                Hls::ReadIdleTimeout(_) | Hls::MissingSegment { .. } | Hls::MissingPart { .. },
            )
            | Self::Dash(Dash::ReadIdleTimeout(_) | Dash::MissingSegment { .. })
            | Self::WebRtc(
                Rtc::Timeout(_)
                | Rtc::WhipTracksChanged(_)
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
            | Self::MediaTimeout(_)
            | Self::DrainTimeout(_) => true,
            // New failure modes require an explicit retry decision. In particular
            // never retry unconfirmed releases, denials or incompatible media.
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use rtmp_client::errors::{RtmpCommandStage, RtmpStatusCode};

    use super::*;

    #[test]
    fn udp_and_tls_interruption_retain_the_io_cause_and_permanent_errors_stop() {
        use std::io::{Error, ErrorKind};
        use yams_diagnostics::{ResultExt, find_source};
        for (kind, retry) in [
            (ErrorKind::ConnectionRefused, true),
            (ErrorKind::NetworkUnreachable, true),
            (ErrorKind::InvalidData, false),
            (ErrorKind::PermissionDenied, false),
        ] {
            let tls = Err::<(), _>(Error::from(kind))
                .at(ClientUtilsError::TlsHandshake)
                .unwrap_err();
            assert_eq!(transport(&tls), retry);
            let source = Err::<(), _>(Error::from(kind))
                .at(RtspClientError::Datagram)
                .unwrap_err();
            let error = RelayError::Rtsp(source);
            assert_eq!(find_source::<Error>(&error).unwrap().kind(), kind);
            assert_eq!(error.retryable(), retry);
        }
    }

    #[test]
    fn cap_and_reset_depend_on_media_progress() {
        let mut delay = Backoff::default();
        for ceiling in [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000] {
            delay.record_progress(Duration::ZERO);
            let ms = delay.next().as_millis();
            assert!((ceiling / 2..=ceiling).contains(&ms));
            assert_eq!(
                delay.log_count().is_some(),
                matches!(delay.failures, 1 | 2 | 4 | 8)
            );
        }
        // A stable generation ends normally, then its replacement fails immediately.
        delay.record_progress(STABLE);
        delay.record_progress(Duration::ZERO);
        assert!(delay.next() <= Duration::from_millis(500));
        assert_eq!(delay.log_count(), Some(1));
    }

    #[test]
    fn a_publish_conflict_is_retryable_only_for_ingest() {
        let cmaf = |status| {
            RelayError::Cmaf(cmaf_client::errors::CmafClientError::UnexpectedHttpStatus { status })
        };
        assert!(cmaf(409).retryable());
        assert!(!cmaf(403).retryable());
        assert!(
            !RelayError::HttpFlv(HttpFlvClientError::UnexpectedHttpStatus { status: 409 })
                .retryable()
        );
    }

    #[test]
    fn permanent_io_errors_do_not_loop() {
        use std::io::ErrorKind;
        for (kind, retry) in [
            (ErrorKind::ConnectionRefused, true),
            (ErrorKind::BrokenPipe, true),
            (ErrorKind::InvalidData, false),
            (ErrorKind::PermissionDenied, false),
            (ErrorKind::InvalidInput, false),
        ] {
            assert_eq!(
                RelayError::Rtmp(RtmpClientError::Io(kind.into())).retryable(),
                retry
            );
            assert_eq!(
                RelayError::Rtsp(RtspClientError::Io(kind.into())).retryable(),
                retry
            );
            assert_eq!(transport(&ClientUtilsError::Io(kind.into())), retry);
        }
        let dns = |kind: ErrorKind| ClientUtilsError::Dial {
            stage: DialStage::Resolve,
            source: Box::new(ClientUtilsError::Io(kind.into())),
        };
        assert!(transport(&dns(ErrorKind::Other)));
        assert!(!transport(&dns(ErrorKind::PermissionDenied)));
    }

    #[test]
    fn missing_upstream_can_appear_but_denial_or_unconfirmed_release_is_terminal() {
        for (status, retry) in [
            (401, false),
            (403, false),
            (404, true),
            (500, true),
            (501, false),
            (503, true),
            (505, false),
            (551, false),
        ] {
            let error = RelayError::HttpFlv(HttpFlvClientError::UnexpectedHttpStatus { status });
            assert_eq!(error.retryable(), retry);
        }
        let stage = RtmpCommandStage::Play;
        assert!(RelayError::Rtmp(RtmpClientError::PlayNotFound { stage }).retryable());
        assert!(RelayError::Rtmp(RtmpClientError::PlayBusy { stage }).retryable());
        assert!(
            !RelayError::Rtmp(RtmpClientError::CommandRejected {
                stage,
                code: RtmpStatusCode::PlayRejected,
            })
            .retryable()
        );
        assert!(!RelayError::Close(StreamCenterError::Closed).retryable());
    }

    #[test]
    fn moq_stream_stops_and_socket_errors_preserve_retry_semantics() {
        use moq_formats::{
            primitives::{GroupId, SubgroupId, TrackAlias},
            transport::error_codes::StreamResetErrorCode as Reset,
        };
        use moq_proto::moqt_engine::OutboundSubgroupKey;
        use yams_diagnostics::ContextError;
        let key = OutboundSubgroupKey {
            track_alias: TrackAlias(1),
            group_id: GroupId(2),
            subgroup_id: SubgroupId(0),
        };
        for (code, retry) in [
            (Reset::DeliveryTimeout, true),
            (Reset::TooFarBehind, true),
            (Reset::Cancelled, false),
            (Reset::Extension(91), false),
        ] {
            let failure = PublishFailure::StreamStopped { code, key };
            assert_eq!(
                RelayError::from(MoqClientError::PublishFailed(failure)).retryable(),
                retry
            );
        }
        for (kind, retry) in [
            (std::io::ErrorKind::HostUnreachable, true),
            (std::io::ErrorKind::PermissionDenied, false),
        ] {
            let cause = || ContextError::new(std::io::Error::from(kind));
            assert_eq!(
                RelayError::from(MoqClientError::Socket(cause())).retryable(),
                retry
            );
            assert_eq!(
                RelayError::from(MoqClientError::DnsResolution(cause())).retryable(),
                retry
            );
        }
    }

    #[test]
    fn moq_retries_availability_but_never_credentials_or_tls_failures() {
        let rejected = |code| {
            RelayError::from(MoqClientError::RequestRejected {
                code,
                retry_after: Some(Duration::ZERO),
            })
            .retryable()
        };
        assert!(rejected(RequestErrorCode::DoesNotExist));
        assert!(rejected(RequestErrorCode::Unavailable));
        assert!(rejected(RequestErrorCode::ExcessiveLoad));
        assert!(!rejected(RequestErrorCode::InvalidRange));
        assert!(!rejected(RequestErrorCode::Redirect));
        let unavailable = |retry_after| {
            RelayError::from(MoqClientError::RequestRejected {
                code: RequestErrorCode::Unavailable,
                retry_after,
            })
        };
        assert!(!unavailable(None).retryable());
        let delayed = unavailable(Some(Duration::from_secs(90)));
        assert!(delayed.retryable());
        assert_eq!(delayed.minimum_backoff(), Duration::from_secs(90));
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
        assert!(
            RelayError::from(Rtc::Timeout(
                webrtc_client::errors::WebRtcTimeout::IceConsent
            ))
            .retryable()
        );
        assert!(RelayError::from(Rtc::UnexpectedHttpStatus { status: 404 }).retryable());
        assert!(RelayError::from(Rtc::UnexpectedHttpStatus { status: 409 }).retryable());
        assert!(!RelayError::from(Rtc::UnexpectedHttpStatus { status: 403 }).retryable());
        assert!(!RelayError::from(Rtc::NoSupportedMediaTracks).retryable());
        assert!(RelayError::from(Rtc::Io(std::io::ErrorKind::ConnectionReset.into())).retryable());
        assert!(!RelayError::from(Rtc::Io(std::io::ErrorKind::InvalidData.into())).retryable());
    }
}
