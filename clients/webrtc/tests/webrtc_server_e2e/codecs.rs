//! Media round trips, wire tap assertions and WHEP server-offer authorization.
use ice_formats::IceMode;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::{
    auth::ClientAuth,
    http::{HttpClientBackend, HttpClientConfig},
    sink::{ClientControl, SequencedMediaFrame, frame_channel},
    tap::{
        MemoryTap, NoopTap, TapDeliveryStep, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent,
        TapRtpCodec, TapSignalingEvent, TapTransportKind,
    },
};
use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use futures::StreamExt;
use media_core::MediaFrame;
use server_utils::auth::{AuthCredential, AuthError, AuthFuture, AuthRequest, Authenticator};
use tokio::{sync::mpsc, time::timeout};
use webrtc_client::{
    client::{WebRtcClient, WebRtcClientConfig, WhepSignalingMode},
    errors::WebRtcClientError,
};

use super::{
    environment::{Player, Publisher, TestWebRtcEnv},
    media::build_video_opus_generator,
};

fn assert_whep_bindings(events: &[(Instant, TapEvent)], remote_kind: &str) {
    let mut negotiation = None;
    let mut tracks = Vec::new();
    let mut received_video = false;
    for (_, event) in events {
        match event {
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind,
                direction: TapDir::Rx,
                negotiation: Some(id),
                ..
            }) if *kind == remote_kind => assert!(negotiation.replace(*id).is_none()),
            TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)) => {
                assert_eq!(Some(config.negotiation), negotiation);
                assert!(!tracks.iter().any(|(key, _)| *key == config.track_key));
                tracks.push((config.track_key, config.codec));
            }
            TapEvent::Qos(TapQosEvent::RtpAdmission { source, .. }) => {
                assert_eq!(source.negotiation, negotiation);
                let (_, codec) = tracks
                    .iter()
                    .find(|(key, _)| *key == source.track_key)
                    .expect("installed receiver must precede its first input");
                received_video |= matches!(codec, TapRtpCodec::Video(_));
            }
            _ => {}
        }
    }
    assert!(received_video);
}

pub(super) async fn run_multicodec_suite_on_backend<B: HttpClientBackend>(tag: &str) {
    let env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;

    for codec in [
        VideoCodecCommon::AVC,
        VideoCodecCommon::HEVC,
        VideoCodecCommon::AV1,
        VideoCodecCommon::VP9,
        VideoCodecCommon::VP8,
    ] {
        let stream_name = format!("{tag}_{codec:?}").to_ascii_lowercase();
        let whip_url = env.whip_url("live", &stream_name);
        let whep_url = env.whep_url("live", &stream_name);

        let pub_tap = MemoryTap::new().with_keylog(false);
        let play_tap = MemoryTap::new().with_keylog(true);

        let pub_client = WebRtcClient::<B, NoopTap>::with_backend(WebRtcClientConfig::default())
            .with_tap(pub_tap.clone());
        let play_client = WebRtcClient::<B, NoopTap>::with_backend(WebRtcClientConfig::default())
            .with_tap(play_tap.clone());

        let publisher = Publisher::start(pub_client, whip_url, codec, 64).await;

        let (play_sink, mut play_rx) = frame_channel(64);
        let player = Player::start(
            play_client,
            whep_url,
            play_sink,
            4,
            |client, url, sink, rx| Box::pin(client.pull_into_sink(url, sink, Some(rx))),
        );

        let mut got_video: Option<SequencedMediaFrame> = None;
        let mut got_opus = false;
        let mut next_ts_ms = 0u64;
        let mut opus_tag = 2u8;
        let mut tick = tokio::time::interval(Duration::from_millis(25));

        let collect_res = timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    maybe_item = play_rx.next() => {
                        let Some(item) = maybe_item else { break; };
                        match &item.frame {
                            MediaFrame::Video { frame_info, .. } if frame_info.codec_id == codec => {
                                if got_video.is_none() {
                                    got_video = Some(item);
                                }
                            }
                            MediaFrame::Audio { frame_info, .. }
                                if frame_info.codec_id == AudioCodecCommon::OPUS =>
                            {
                                got_opus = true;
                            }
                            _ => {}
                        }
                        if got_video.is_some() && got_opus {
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        next_ts_ms += 40;
                        publisher.tick(next_ts_ms, opus_tag);
                        opus_tag = opus_tag.wrapping_add(1);
                    }
                }
            }
        })
        .await;
        assert!(
            collect_res.is_ok() && got_video.is_some() && got_opus,
            "missing video/opus frames for codec {codec:?} on backend {tag}"
        );

        let _ = player.control().send(ClientControl::Stop).await;
        let pub_report = publisher.stop().await;
        let play_report = player.join().await;
        assert!(pub_report.frames_published > 0 && pub_report.bytes_sent > 0);
        assert!(play_report.frames_delivered > 0 && play_report.bytes_received > 0);

        let pub_events = pub_tap.snapshot();
        let play_events = play_tap.snapshot();

        // Verify HTTP raw head + SDP + DTLS keylog gating + plaintext RTP + multi-packet FrameLineage!
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(201),
                ..
            })
        )));
        assert_whep_bindings(&play_events, "whep-answer");
        assert!(
            !pub_events
                .iter()
                .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::RtpTrackConfigured(_))))
        );
        assert!(pub_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                srtp_keying_material: None,
                ..
            })
        )));
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                srtp_keying_material: Some(_),
                ..
            })
        )));
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind: TapTransportKind::Rtp { is_rtx: false, .. },
                ..
            }
        )));

        let vf = got_video.unwrap();
        let (lineage, rx_units) = play_events
            .iter()
            .enumerate()
            .find_map(|(index, (_, ev))| match ev {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    frame_seq, units, ..
                }) if *frame_seq == vf.frame_seq => Some((index, units.len())),
                _ => None,
            })
            .expect("lineage for the first received video frame");
        let receipts: Vec<_> = play_events[lineage + 1..]
            .iter()
            .filter_map(|(_, event)| match event {
                TapEvent::Qos(TapQosEvent::FrameDelivery {
                    frame_seq,
                    submission,
                    step,
                }) if *frame_seq == vf.frame_seq => Some((*step, *submission)),
                _ => None,
            })
            .collect();
        assert!(matches!(
            receipts.as_slice(),
            [
                (TapDeliveryStep::Offered, None),
                (TapDeliveryStep::Submitted, Some(id)),
                (TapDeliveryStep::Flushed, Some(done))
            ] if *id > 0 && id == done
        ));
        if codec == VideoCodecCommon::AVC {
            assert!(rx_units > 32, "WHEP lost a batch of the 48 KiB IDR");
            assert!(
                pub_events.iter().any(|(_, event)| matches!(
                    event, TapEvent::Qos(TapQosEvent::FrameLineage {
                        units, is_keyframe: true, missing_fragments: 0, ..
                    }) if units.len() > 32
                )),
                "WHIP emitted incomplete lineage for a multi-batch frame"
            );
            assert!(matches!(
                vf.frame,
                MediaFrame::Video {
                    payload: codec_common::video::VideoFrameUnit::H264 { nal_units }, ..
                } if nal_units.iter().any(|nal| nal.encoded_len() == 48 * 1024)
            ));
        }
    }
    env.tasks.shutdown().await;
}

pub(super) async fn server_offer_and_bearer_auth() {
    #[derive(Debug)]
    struct BearerTokenAuth;

    impl Authenticator for BearerTokenAuth {
        fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async move {
                match request.credential {
                    AuthCredential::Bearer(token) if token == "webrtc-secret-2026" => {
                        Ok(server_utils::auth::Identity::authenticated("test", "owner"))
                    }
                    _ => Err(AuthError::unauthorized("Bearer token required")),
                }
            })
        }
    }

    let env = TestWebRtcEnv::start(
        IceMode::Full,
        true,
        Vec::new(),
        Some(server_utils::auth::AdmissionService::new(
            Arc::new(BearerTokenAuth),
            std::sync::Arc::new(server_utils::auth::RequireIdentity),
        )),
    )
    .await;
    let whip_url = env.whip_url("live", "srv_offer_auth");
    let whep_url = env.whep_url("live", "srv_offer_auth");

    // 1. Unauthenticated WHIP push must fail with HTTP 401
    let (bad_tx, bad_rx) = mpsc::channel(8);
    let (init_bad, _) = build_video_opus_generator(VideoCodecCommon::VP8);
    for f in init_bad {
        let _ = bad_tx.try_send(f);
    }
    let unauth_err = WebRtcClient::new(WebRtcClientConfig::default())
        .push(&whip_url, bad_rx, None)
        .await
        .unwrap_err();
    assert!(matches!(
        unauth_err,
        WebRtcClientError::UnexpectedHttpStatus { status: 401, .. }
    ));

    // 2. Authenticated WHIP push + authenticated WHEP Server-Offer pull (`IceMode::Full`)
    let authed_http = HttpClientConfig {
        auth: Some(ClientAuth::Bearer {
            token: "webrtc-secret-2026".to_owned(),
        }),
        ..Default::default()
    };
    let pub_client = WebRtcClient::new(WebRtcClientConfig {
        http: authed_http.clone(),
        ..Default::default()
    });
    let play_tap = MemoryTap::new();
    let play_client = WebRtcClient::new(WebRtcClientConfig {
        http: authed_http,
        whep_mode: WhepSignalingMode::ServerOffer,
        ..Default::default()
    })
    .with_tap(play_tap.clone());

    let publisher = Publisher::start(pub_client, whip_url, VideoCodecCommon::VP8, 64).await;

    let (play_tx, mut play_rx) = mpsc::channel(64);
    let player = Player::start(
        play_client,
        whep_url,
        play_tx,
        4,
        |client, url, sink, rx| Box::pin(client.pull(url, sink.clone(), Some(rx))),
    );

    let mut next_ts_ms = 0u64;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let got_vp8 = timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                maybe_f = play_rx.recv() => {
                    let Some(f) = maybe_f else { return false; };
                    if matches!(f, MediaFrame::Video { .. }) {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    next_ts_ms += 40;
                    publisher.tick(next_ts_ms, 2);
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(got_vp8, "WHEP Server-Offer client must receive VP8 video");

    let _ = player.control().send(ClientControl::Stop).await;
    publisher.stop().await;
    player.join().await;

    let events = play_tap.snapshot();
    assert_whep_bindings(&events, "whep-server-offer");
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "whep-client-answer",
            direction: TapDir::Tx,
            negotiation: None,
            ..
        })
    )));
    env.tasks.shutdown().await;
}
