use std::time::Duration;

use client_utils::{
    dial::DialStage,
    errors::{ClientUtilsError, interrupted_transport},
};
use httpflv_client::errors::HttpFlvClientError;
use media_core::delivery::DeliveryError;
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

fn transport(error: &ClientUtilsError) -> bool {
    match error {
        // lookup_host uses ErrorKind::Other for resolver failures on some platforms.
        ClientUtilsError::Dial {
            stage: DialStage::Resolve,
            source,
        } if matches!(source.as_ref(), ClientUtilsError::Io(e) if e.kind() == std::io::ErrorKind::Other) => {
            true
        }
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
            | Self::Dash(Dash::Mp4Adapter(error))
            | Self::Hls(Hls::Mp4Adapter(error)) => error.is_truncated_fragment(),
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
        let rejected = |code| {
            RelayError::Rtmp(RtmpClientError::CommandRejected {
                stage: "play",
                code,
            })
        };
        assert!(RelayError::Rtmp(RtmpClientError::PlayNotFound { stage: "play" }).retryable());
        assert!(RelayError::Rtmp(RtmpClientError::PlayBusy { stage: "play" }).retryable());
        assert!(!rejected("NetStream.Play.Rejected").retryable());
        assert!(!RelayError::Close(StreamCenterError::Closed).retryable());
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
