use std::sync::Arc;

use client_utils::{
    auth::ClientAuth,
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, TapDir, TapEvent, TapQosEvent, TapSignalingEvent, WireTap},
};
use codec_common::video::VideoCodecCommon;
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::RtspClientEngineConfig,
    errors::RtspClientError,
};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthError, AuthFuture, AuthRequest, Authenticator,
};

use tokio::sync::watch;

use super::TestRtspEnv;

/// A player Tx event only means queued. Wait for feedback at the publisher.
struct PublisherFeedback(watch::Sender<()>);

impl WireTap for PublisherFeedback {
    const ENABLED: bool = true;

    fn on_event(&mut self, _: std::time::Instant, event: TapEvent) {
        if matches!(
            event,
            TapEvent::Qos(TapQosEvent::Feedback {
                kind: "PLI",
                direction: TapDir::Rx,
                ..
            })
        ) {
            self.0.send_replace(());
        }
    }
}

#[derive(Debug)]
struct DigestChallengeAuthenticator;

impl Authenticator for DigestChallengeAuthenticator {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            let challenge = server_utils::auth::Challenge::DigestSha256 {
                realm: "yams-rtsp".into(),
                nonce: "nonce-e2e-74".into(),
            };
            match request.credential {
                AuthCredential::RawAuthorization(hdr)
                    if hdr.starts_with("Digest ")
                        && hdr.contains(r#"username="alice""#)
                        && hdr.contains(r#"realm="yams-rtsp""#)
                        && hdr.contains(r#"nonce="nonce-e2e-74""#)
                        && hdr.contains("algorithm=SHA-256") =>
                {
                    Ok(server_utils::auth::Identity::authenticated("test", "owner"))
                }
                _ => Err(AuthError::Unauthorized {
                    reason: "digest required".to_owned(),
                    challenge,
                }),
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rtsp_digest_auth_401_challenge_pli_and_teardown_e2e() {
    let auth_mw = AdmissionService::new(
        Arc::new(DigestChallengeAuthenticator),
        std::sync::Arc::new(server_utils::auth::RequireIdentity),
    );
    let env = TestRtspEnv::start_with_auth(Some(auth_mw)).await;

    let url = format!("rtsp://{}/live/protected", env.addr);
    for auth in [
        None,
        Some(ClientAuth::UsernamePassword {
            username: "mallory".to_owned(),
            password: "wrong".to_owned(),
        }),
    ] {
        let config = RtspClientConfig {
            engine: RtspClientEngineConfig {
                auth,
                ..Default::default()
            },
            ..Default::default()
        };
        let (mut sink, _rx) = frame_channel(4);
        let err = RtspClient::new(config)
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RtspClientError::AuthenticationFailed {
                method: "DESCRIBE",
                ..
            }
        ));
    }

    let authed_url = format!("rtsp://alice:s3cr3t@{}/live/protected_vp8", env.addr);
    let play_tap = MemoryTap::new();
    let (pli_tx, mut pli_rx) = watch::channel(());
    env.controlled_playback(
        &authed_url,
        "protected_vp8",
        VideoCodecCommon::VP8,
        RtspClient::default().with_tap(PublisherFeedback(pli_tx)),
        RtspClient::default().with_tap(play_tap.clone()),
        async |controls| {
            // Live playback may already have requested its initial keyframe.
            // Count only new feedback at both ends of the explicit request.
            let control_start = play_tap.len();
            pli_rx.borrow_and_update();
            controls.send(ClientControl::RequestKeyFrame).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(3), pli_rx.changed())
                .await
                .expect("PLI did not reach the publisher")
                .expect("publisher closed before PLI");
            assert!(
                play_tap.snapshot()[control_start..]
                    .iter()
                    .any(|(_, ev)| matches!(
                        ev,
                        TapEvent::Qos(TapQosEvent::Feedback {
                            kind: "PLI",
                            direction: TapDir::Tx,
                            ..
                        })
                    ))
            );
        },
    )
    .await;

    let events = play_tap.snapshot();
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::RtspControl {
            direction: TapDir::Tx,
            summary,
            ..
        }) if summary.starts_with("TEARDOWN ")
    )));
}
