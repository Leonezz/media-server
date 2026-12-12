//! WHIP and WHEP signaling, subscription ownership, and negotiation races on quiet streams.

use std::{sync::Arc, time::Duration};

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::{VideoCodecCommon, Vp8VideoConfig, Vp9VideoConfig},
};
use futures::FutureExt;
use rtp_formats::payload_types::RtpAudioCodec;
use server_utils::{
    auth::{
        AuthCredential, AuthFuture, AuthMiddleware, AuthProtocol, AuthRequest, AuthorizedRequest,
        Grant, Intent, PlayIntent, PublishIntent, RequestMeta, ResourceAction, ResourceIntent,
        SharedAuthMiddleware, authorize, noop_auth_middleware,
    },
    contracts::webrtc::{
        WebRtcDeleteSessionRequest, WebRtcPatchPayload, WebRtcPatchSessionRequest,
        WebRtcPatchSessionResponse, WebRtcSelectLayerRequest, WebRtcSignalingError,
        WhepPlayRequest, WhepPlayResponse, WhipPublishRequest,
    },
    params::parse_playback,
    service_bus::ServiceBus,
};
use stream_center::{
    events::{Publication, PublishRequest, StreamTrackIds},
    gop::MediaFrame,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
    test_support::{StreamCenterEvent, channel, forward as forward_request},
};
use stream_types::{LayerId, LayerSelection, PublicAttributes, StreamIdentifier};
use tokio::{
    sync::{mpsc, oneshot},
    task::yield_now,
    time::timeout,
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use webrtc_server::{
    cert::WebRtcCertificate,
    config::WebRtcServerConfig,
    negotiate::{
        WhepClientAnswerParams, WhepClientOfferParams, WhipClientOfferParams,
        build_whep_client_offer, build_whip_client_offer, negotiate_whep_server_offer_as_client,
    },
    server::WebRtcServer,
};

fn stream_id() -> StreamIdentifier {
    StreamIdentifier {
        app: "live".into(),
        stream_name: "quiet".into(),
    }
}

#[derive(Debug)]
struct TestAuth;
impl AuthMiddleware for TestAuth {
    fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async {
            Ok(Grant {
                attributes: PublicAttributes::new("retained".into()).unwrap(),
                subject: Some("viewer".into()),
                ..Default::default()
            })
        })
    }
}

fn authorized<T: Intent>(protocol: AuthProtocol, intent: T) -> AuthorizedRequest<T> {
    let policy: SharedAuthMiddleware = Arc::new(TestAuth);
    authorize(
        &policy,
        RequestMeta::new(protocol, None, None),
        intent,
        &AuthCredential::None,
    )
    .now_or_never()
    .unwrap()
    .unwrap()
}

fn resource(id: &str, action: ResourceAction) -> AuthorizedRequest<ResourceIntent> {
    authorized(
        AuthProtocol::WebRtcResource,
        ResourceIntent {
            session_id: id.to_owned(),
            action,
        },
    )
}

fn delete(id: &str) -> WebRtcDeleteSessionRequest {
    WebRtcDeleteSessionRequest {
        authorization: resource(id, ResourceAction::Delete),
    }
}

fn play_request(offer_sdp: Option<String>, params: Option<&str>) -> WhepPlayRequest {
    WhepPlayRequest {
        authorization: authorized(
            AuthProtocol::Whep,
            PlayIntent {
                stream: stream_id(),
                options: parse_playback(params).unwrap(),
            },
        ),
        offer_sdp,
    }
}

fn request(offer_sdp: Option<String>) -> WhepPlayRequest {
    play_request(offer_sdp, None)
}

fn client_offer(want_video: bool, want_audio: bool) -> String {
    build_whep_client_offer(WhepClientOfferParams {
        local_ufrag: "testUfrag",
        local_pwd: "testPassword1234567890123",
        cert_fingerprint: &WebRtcCertificate::generate().unwrap().sha256_fingerprint,
        local_candidates: &[],
        want_video,
        want_audio,
        preferred_video_codec: None,
        enable_trickle: true,
    })
    .unwrap()
    .local_sdp
}

fn answer_request(offer: &WhepPlayResponse, want_video: bool) -> WebRtcPatchSessionRequest {
    let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: &offer.sdp,
        local_ufrag: "playerUfrag",
        local_pwd: "playerPassword123456789012",
        cert_fingerprint: &WebRtcCertificate::generate().unwrap().sha256_fingerprint,
        local_candidates: &[],
        want_audio: true,
        want_video,
    })
    .unwrap();
    WebRtcPatchSessionRequest {
        authorization: resource(&offer.session_id, ResourceAction::Patch),
        if_match: Some(offer.etag.clone()),
        payload: WebRtcPatchPayload::AnswerSdp(answer.local_sdp),
    }
}

fn start_center() -> (StreamCenterHandle, AbortOnDropHandle<()>) {
    let mut center = StreamCenter::new();
    let tx = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    (tx, AbortOnDropHandle::new(task))
}

async fn publish_declared(
    tx: &StreamCenterHandle,
    video: Option<VideoCodecCommon>,
    audio: Option<AudioCodecCommon>,
    complete: bool,
) -> Publication {
    tx.publish(PublishRequest {
        stream_id: stream_id(),
        protocol: if complete {
            PublishProtocol::WebRTC
        } else {
            PublishProtocol::RTMP
        },
        endpoint: Default::default(),
        attributes: Default::default(),
        track_ids: StreamTrackIds {
            announced_video_codec: video,
            announced_audio_codec: audio,
            complete,
            ..Default::default()
        },
    })
    .await
    .unwrap()
}

async fn publish(tx: &StreamCenterHandle) -> Publication {
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, stream_id()))
        .await
        .unwrap();
    let aac = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    for frame in [
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(Vp8VideoConfig::default().into()),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: aac.audio_format().unwrap(),
            config: Box::new(aac),
        },
    ] {
        publisher.send(frame).await.unwrap();
    }
    loop {
        let desc = tx.describe(&stream_id()).await.unwrap();
        if desc.video_config.is_some() && desc.audio_config.is_some() {
            return publisher;
        }
        yield_now().await;
    }
}

async fn start_server(tx: StreamCenterHandle) -> (ServiceBus, AbortOnDropHandle<()>) {
    start_server_until(tx, CancellationToken::new()).await
}

async fn start_server_until(
    tx: StreamCenterHandle,
    shutdown: CancellationToken,
) -> (ServiceBus, AbortOnDropHandle<()>) {
    let bus = ServiceBus::new();
    let server = WebRtcServer::new(
        WebRtcServerConfig {
            address: "127.0.0.1".into(),
            port: 0,
            candidate_ips: vec!["127.0.0.1".parse().unwrap()],
            enable_tcp: false,
            ..Default::default()
        },
        tx,
        bus.clone(),
    )
    .unwrap()
    .prepare()
    .await
    .unwrap();
    let task = tokio::spawn(async move {
        server.run_until(shutdown).await.unwrap();
    });
    (bus, AbortOnDropHandle::new(task))
}

async fn wait_for_subscribers(tx: &StreamCenterHandle, expected: usize) {
    loop {
        let desc = tx.describe(&stream_id()).await.unwrap();
        if desc.subscribers.len() == expected {
            return;
        }
        yield_now().await;
    }
}

#[tokio::test]
async fn stalled_describe_does_not_block_other_sessions_or_shutdown() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let _publisher = publish(&tx).await;
        let (proxy_tx, mut proxy_rx) = channel();
        let shutdown = CancellationToken::new();
        let (bus, server) = start_server_until(proxy_tx, shutdown.clone()).await;

        // Keep the first request open without forwarding its Describe to StreamCenter.
        let mut stalled = Box::pin(bus.request(request(None)));
        let held = tokio::select! {
            event = proxy_rx.recv() => event.unwrap(),
            result = &mut stalled => panic!("unexpected result: {result:?}"),
        };
        let StreamCenterEvent::Describe {
            mut result_sender, ..
        } = held
        else {
            panic!("expected Describe");
        };

        let (opened, ()) = tokio::join!(bus.request(request(None)), async {
            for _ in 0..2 {
                forward_request(&tx, proxy_rx.recv().await.unwrap()).unwrap();
            }
        });
        let session = opened.unwrap().unwrap();
        assert!(matches!(
            bus.request(WebRtcPatchSessionRequest {
                authorization: resource(&session.session_id, ResourceAction::Patch),
                if_match: Some(session.etag),
                payload: WebRtcPatchPayload::TrickleIceSdpFrag("a=end-of-candidates\r\n".into()),
            })
            .await
            .unwrap(),
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        assert!(
            bus.request(delete(&session.session_id))
                .await
                .unwrap()
                .unwrap()
                .deleted
        );
        wait_for_subscribers(&tx, 0).await;
        assert!(!result_sender.is_closed());
        shutdown.cancel();
        server.await.unwrap();
        result_sender.closed().await;
        assert!(
            stalled.await.is_err(),
            "shutdown must cancel unfinished calls"
        );
    })
    .await
    .expect("a slow Describe blocked WebRTC signaling or shutdown");
}

#[tokio::test]
async fn cancelled_setup_releases_a_pending_slot_without_waiting_for_the_source() {
    timeout(Duration::from_secs(5), async {
        let (proxy_tx, mut proxy_rx) = channel();
        let (bus, _server) = start_server(proxy_tx).await;
        // Reach the admission limit with deliberately unanswered calls. Each
        // Describe establishes that this request was actually admitted.
        let mut held = Vec::new();
        loop {
            let mut call = Box::pin(bus.request(request(None)));
            tokio::select! {
                event = proxy_rx.recv() => {
                    let Some(StreamCenterEvent::Describe { result_sender, .. }) = event else {
                        panic!("expected Describe");
                    };
                    held.push((call, result_sender));
                    assert!(held.len() < 1024, "setup requests were not bounded");
                }
                result = &mut call => {
                    assert!(matches!(result.unwrap(), Err(WebRtcSignalingError::Internal(_))));
                    break;
                }
            }
        }
        let (call, mut responder) = held.pop().expect("at least one admitted request");
        drop(call);
        responder.closed().await;
        let mut replacement = Box::pin(bus.request(request(None)));
        tokio::select! {
            event = proxy_rx.recv() => assert!(matches!(event, Some(StreamCenterEvent::Describe { .. }))),
            result = &mut replacement => panic!("cancelled slot was not released: {result:?}"),
        }
    }).await.expect("cancelled setup retained its StreamCenter request");
}

#[tokio::test]
async fn quiet_source_survives_failed_cancelled_and_deleted_whep_sessions() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let _publisher = publish(&tx).await;
        let (bus, _server) = start_server(tx.clone()).await;
        for _ in 0..3 {
            let malformed = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
            assert!(
                bus.request(request(Some(malformed.into())))
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(
                tx.describe(&stream_id())
                    .await
                    .unwrap()
                    .subscribers
                    .is_empty()
            );
        }

        // Drop the response before the dispatcher starts the abandoned call.
        assert!(bus.request(request(None)).now_or_never().is_none());
        for client_offer in [None, Some(client_offer(true, true))] {
            let is_answer = client_offer.is_some();
            let response = bus.request(request(client_offer)).await.unwrap().unwrap();
            assert!(response.sdp.contains("m=video 9 "));
            assert!(response.sdp.contains("VP8/90000"));
            assert!(!response.sdp.contains("opus/48000"));
            if is_answer {
                assert!(response.sdp.contains("m=audio 0 "));
            } else {
                assert!(!response.sdp.contains("m=audio "));
            }

            wait_for_subscribers(&tx, 1).await;
            let desc = tx.describe(&stream_id()).await.unwrap();
            let sub = desc.subscribers.values().next().unwrap();
            assert_eq!(
                sub.endpoint.session_id.as_deref(),
                Some(response.session_id.as_str())
            );
            assert_eq!(sub.attributes.label(), Some("retained"));
            let deleted = bus
                .request(delete(&response.session_id))
                .await
                .unwrap()
                .unwrap();
            assert!(deleted.deleted);
            wait_for_subscribers(&tx, 0).await;
        }
    })
    .await
    .expect("WHEP cleanup must not wait for another frame or the ICE timeout");
}

/// Hold the Subscribe event until the source has changed, after WHEP has built its SDP.
async fn play_during_change<T>(
    tx: &StreamCenterHandle,
    bus: &ServiceBus,
    proxy: &mut mpsc::UnboundedReceiver<StreamCenterEvent>,
    change: impl Future<Output = T>,
) -> (Result<WhepPlayResponse, WebRtcSignalingError>, T) {
    let forward = async {
        let describe = proxy.recv().await.unwrap();
        assert!(matches!(describe, StreamCenterEvent::Describe { .. }));
        forward_request(tx, describe).unwrap();
        let subscribe = proxy.recv().await.unwrap();
        assert!(matches!(subscribe, StreamCenterEvent::Subscribe { .. }));
        let result = change.await;
        forward_request(tx, subscribe).unwrap();
        result
    };
    let (response, result) = tokio::join!(bus.request(request(None)), forward);
    (response.unwrap(), result)
}

#[tokio::test]
async fn republish_between_describe_and_subscribe_invalidates_the_sdp() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let first = publish(&tx).await;
        let (proxy_tx, mut proxy_rx) = channel();
        let (bus, _server) = start_server(proxy_tx).await;
        let (response, _replacement) = play_during_change(&tx, &bus, &mut proxy_rx, async {
            first.close().await.unwrap();
            // Republish identical codecs. Only the publication identity changes.
            publish(&tx).await
        })
        .await;
        assert!(matches!(response, Err(WebRtcSignalingError::Conflict(_))));
        wait_for_subscribers(&tx, 0).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn first_headers_confirm_the_offer_but_replacing_the_decoder_invalidates_it() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let publisher = publish_declared(
            &tx,
            Some(VideoCodecCommon::VP8),
            Some(AudioCodecCommon::OPUS),
            true,
        )
        .await;
        let (proxy_tx, mut proxy_rx) = channel();
        let (bus, _server) = start_server(proxy_tx).await;

        for width in [320, 640] {
            let (response, ()) = play_during_change(&tx, &bus, &mut proxy_rx, async {
                let audio = AudioConfig::Opus(Default::default());
                let video = Vp8VideoConfig { width: Some(width), ..Default::default() };
                for frame in [
                    MediaFrame::AudioConfig {
                        timestamp_nano: 0,
                        audio_format: audio.audio_format().unwrap(),
                        config: Box::new(audio),
                    },
                    MediaFrame::VideoConfig {
                        timestamp_nano: 0,
                        config: Box::new(video.into()),
                        layer_id: None,
                    },
                ] {
                    publisher.send(frame).await.unwrap();
                }
                loop {
                    let desc = tx.describe(&stream_id()).await.unwrap();
                    if desc.audio_config.is_some() && matches!(desc.video_config,
                        Some(codec_common::video::VideoConfig::Vp8(cfg)) if cfg.width == Some(width)
                    ) {
                        break;
                    }
                    yield_now().await;
                }
            }).await;
            if width == 320 {
                let response = response.unwrap();
                assert!(response.sdp.contains("VP8/90000"));
                assert!(response.sdp.contains("opus/48000"));
                assert!(
                    bus.request(delete(&response.session_id))
                        .await
                        .unwrap()
                        .unwrap()
                        .deleted
                );
            } else {
                assert!(matches!(response, Err(WebRtcSignalingError::Conflict(_))));
            }
            wait_for_subscribers(&tx, 0).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn whep_answer_validates_only_accepted_tracks_before_committing_remote_state() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let publisher = publish_declared(
            &tx,
            Some(VideoCodecCommon::VP8),
            Some(AudioCodecCommon::OPUS),
            true,
        )
        .await;
        let configure_video = async |width| {
            let video = Vp8VideoConfig {
                width: Some(width),
                ..Default::default()
            };
            publisher
                .send(MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(video.into()),
                    layer_id: None,
                })
                .await
                .unwrap();
            loop {
                let desc = tx.describe(&stream_id()).await.unwrap();
                if matches!(desc.video_config,
                    Some(codec_common::video::VideoConfig::Vp8(cfg)) if cfg.width == Some(width)
                ) {
                    break;
                }
                yield_now().await;
            }
        };
        configure_video(320).await;
        let (bus, _server) = start_server(tx.clone()).await;
        let offer = bus.request(request(None)).await.unwrap().unwrap();
        let before = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(before.len(), 1);
        configure_video(640).await;

        assert!(matches!(
            bus.request(answer_request(&offer, true)).await.unwrap(),
            Err(WebRtcSignalingError::Conflict(_))
        ));
        // The failed validation must leave the same offer and subscriber usable.
        assert!(matches!(
            bus.request(answer_request(&offer, false)).await.unwrap(),
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        let after = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(after.len(), 1);
        assert_eq!(before.keys().next(), after.keys().next());
        assert!(
            bus.request(delete(&offer.session_id))
                .await
                .unwrap()
                .unwrap()
                .deleted
        );
        wait_for_subscribers(&tx, 0).await;
    })
    .await
    .expect("answer revalidation did not complete");
}

#[tokio::test]
async fn cancelled_whip_response_releases_the_publisher_name() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let (proxy_tx, mut proxy_rx) = channel();
        let (bus, _server) = start_server(proxy_tx).await;
        let id = stream_id();
        let offer_sdp = build_whip_client_offer(WhipClientOfferParams {
            local_ufrag: "testUfrag",
            local_pwd: "testPassword1234567890123",
            cert_fingerprint: &WebRtcCertificate::generate().unwrap().sha256_fingerprint,
            local_candidates: &[],
            stream_id: &id.stream_name,
            video_codec: None,
            video_fmtp: None,
            enable_video_rtx: false,
            simulcast_layers: &[],
            audio_codec: Some(RtpAudioCodec::Opus),
            enable_trickle: true,
        })
        .unwrap()
        .local_sdp;
        let publish = WhipPublishRequest {
            authorization: authorized(AuthProtocol::Whip, PublishIntent { stream: id }),
            offer_sdp,
        };
        // Cancel after the source has acquired the name but before the session
        // receives its publisher handle. The abandoned reply must release it.
        let mut call = Box::pin(bus.request(publish.clone()));
        let mut event = tokio::select! {
            event = proxy_rx.recv() => event.unwrap(),
            result = &mut call => panic!("unexpected publish result: {result:?}"),
        };
        let StreamCenterEvent::Publish { result_sender, .. } = &mut event else {
            panic!("expected Publish");
        };
        let (sender, reply) = oneshot::channel();
        let to_server = std::mem::replace(result_sender, sender);
        forward_request(&tx, event).unwrap();
        let publisher = reply.await.unwrap().unwrap();
        let desc = tx.describe(&stream_id()).await.unwrap();
        assert_eq!(desc.publisher_attributes.label(), Some("retained"));
        drop(call);
        let _ = to_server.send(Ok(publisher));
        assert!(
            bus.request(WhipPublishRequest {
                offer_sdp: String::new(),
                ..publish.clone()
            })
            .await
            .unwrap()
            .is_err()
        );
        while tx.describe(&stream_id()).await.is_ok() {
            yield_now().await;
        }
        let (replacement, ()) = tokio::join!(bus.request(publish), async {
            forward_request(&tx, proxy_rx.recv().await.unwrap()).unwrap();
        });
        let replacement = replacement.unwrap().unwrap();
        assert!(
            bus.request(delete(&replacement.session_id))
                .await
                .unwrap()
                .unwrap()
                .deleted
        );
    })
    .await
    .expect("a cancelled WHIP response must release the name before ICE times out");
}

#[tokio::test]
async fn single_track_and_unknown_sources_do_not_advertise_unusable_media() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let (bus, _server) = start_server(tx.clone()).await;
        let offer = client_offer(true, true);
        for (video, audio, complete) in [
            (Some(VideoCodecCommon::VP8), None, true),
            (None, Some(AudioCodecCommon::OPUS), true),
            (None, Some(AudioCodecCommon::AAC), true),
            (None, None, true),
            // RTMP may have supplied audio before the first video header arrives.
            (None, Some(AudioCodecCommon::AAC), false),
            (None, Some(AudioCodecCommon::OPUS), false),
            (None, None, false),
        ] {
            let publisher = publish_declared(&tx, video, audio, complete).await;
            let playable_video = video.is_some();
            let playable_audio = audio == Some(AudioCodecCommon::OPUS);
            for sdp in [None, Some(offer.clone())] {
                let is_answer = sdp.is_some();
                let res = bus.request(request(sdp)).await.unwrap();
                if playable_audio || playable_video {
                    let res = res.unwrap();
                    for (kind, playable) in [("video", playable_video), ("audio", playable_audio)] {
                        assert_eq!(res.sdp.contains(&format!("m={kind} 9 ")), playable);
                        assert_eq!(
                            res.sdp.contains(&format!("m={kind} 0 ")),
                            is_answer && !playable
                        );
                    }
                    assert!(
                        bus.request(delete(&res.session_id))
                            .await
                            .unwrap()
                            .unwrap()
                            .deleted
                    );
                } else {
                    assert!(res.is_err(), "an unusable track list must fail negotiation");
                }
                wait_for_subscribers(&tx, 0).await;
            }
            if playable_audio || playable_video {
                // The peer requested only the other media kind.
                let opposite = client_offer(!playable_video, !playable_audio);
                assert!(bus.request(request(Some(opposite))).await.unwrap().is_err());
                wait_for_subscribers(&tx, 0).await;
            }
            publisher.close().await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn pinned_layer_uses_its_own_codec_and_cannot_switch_to_another_codec() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let (bus, _server) = start_server(tx.clone()).await;
        let publisher = tx
            .publish(PublishRequest {
                stream_id: stream_id(),
                protocol: PublishProtocol::WebRTC,
                endpoint: Default::default(),
                attributes: Default::default(),
                track_ids: StreamTrackIds {
                    simulcast_rids: vec!["high".into(), "mid".into(), "low".into()],
                    announced_audio_codec: Some(AudioCodecCommon::OPUS),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        for (rid, config) in [
            ("high", Vp9VideoConfig::default().into()),
            ("mid", Vp8VideoConfig::default().into()),
            ("low", Vp8VideoConfig::default().into()),
        ] {
            publisher
                .send(MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    layer_id: Some(rid.into()),
                    config: Box::new(config),
                })
                .await
                .unwrap();
        }
        loop {
            let snapshot = tx.describe(&stream_id()).await.unwrap().snapshot;
            if snapshot.for_layer(Some("low")).codec() == Some(VideoCodecCommon::VP8) {
                assert_eq!(snapshot.video.codec(), Some(VideoCodecCommon::VP9));
                break;
            }
            yield_now().await;
        }
        // An available audio track cannot silently turn an unknown RID into an
        // audio-only subscription.
        let missing = play_request(None, Some("layer=missing"));
        assert!(matches!(
            bus.request(missing).await.unwrap(),
            Err(WebRtcSignalingError::BadRequest(_))
        ));
        assert!(
            tx.describe(&stream_id())
                .await
                .unwrap()
                .subscribers
                .is_empty()
        );
        let only_audio = play_request(Some(client_offer(false, true)), Some("layer=low"));
        assert!(matches!(
            bus.request(only_audio).await.unwrap(),
            Err(WebRtcSignalingError::BadRequest(_))
        ));
        let play = play_request(None, Some("layer=low"));
        let response = bus.request(play).await.unwrap().unwrap();
        assert!(response.sdp.contains("VP8/90000"));
        assert!(!response.sdp.contains("VP9/90000"));
        let select = |rid: &str| WebRtcSelectLayerRequest {
            authorization: resource(&response.session_id, ResourceAction::SelectLayer),
            layer: LayerSelection::Fixed(LayerId::new(rid.into()).unwrap()),
        };
        // Dropping video in a server-offer answer would invalidate the
        // explicitly requested RID. A corrected answer can still commit.
        assert!(matches!(
            bus.request(answer_request(&response, false)).await.unwrap(),
            Err(WebRtcSignalingError::Conflict(_))
        ));
        // Both low and mid use VP8. Before the first keyframe a premature
        // switch would replace low as the pending RID and invalidate PATCH.
        assert!(matches!(
            bus.request(select("mid")).await.unwrap(),
            Err(WebRtcSignalingError::Conflict(_))
        ));
        assert!(matches!(
            bus.request(answer_request(&response, true)).await.unwrap(),
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        assert!(matches!(
            bus.request(select("high")).await.unwrap(),
            Err(WebRtcSignalingError::BadRequest(_))
        ));
        let switched = bus.request(select("mid")).await.unwrap().unwrap();
        assert_eq!(switched.target_layer.as_deref(), Some("mid"));
        assert!(
            bus.request(delete(&response.session_id))
                .await
                .unwrap()
                .unwrap()
                .deleted
        );
        wait_for_subscribers(&tx, 0).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn playback_options_bind_the_sdp_and_only_the_owner_can_control_the_session() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let (bus, _server) = start_server(tx.clone()).await;
        let _publication = publish_declared(
            &tx,
            Some(VideoCodecCommon::VP8),
            Some(AudioCodecCommon::OPUS),
            true,
        )
        .await;
        for (params, video) in [("tracks=audio", false), ("tracks=video", true)] {
            for sdp in [None, Some(client_offer(true, true))] {
                let reply = bus
                    .request(play_request(sdp, Some(params)))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(reply.sdp.contains("m=video 9 "), video);
                assert_eq!(reply.sdp.contains("m=audio 9 "), !video);
                let desc = tx.describe(&stream_id()).await.unwrap();
                let sub = desc.subscribers.values().next().unwrap();
                assert_eq!(sub.options, parse_playback(Some(params)).unwrap());
                assert_eq!(sub.attributes.label(), Some("retained"));
                let id = &reply.session_id;
                let anonymous = authorize(
                    &noop_auth_middleware(),
                    RequestMeta::new(AuthProtocol::WebRtcResource, None, None),
                    ResourceIntent {
                        session_id: id.clone(),
                        action: ResourceAction::Delete,
                    },
                    &AuthCredential::None,
                )
                .await
                .unwrap();
                for authorization in [anonymous, resource(id, ResourceAction::Patch)] {
                    let err = bus
                        .request(WebRtcDeleteSessionRequest { authorization })
                        .await
                        .unwrap()
                        .unwrap_err();
                    assert_eq!(err, WebRtcSignalingError::Forbidden);
                }
                let wrong_action = WebRtcSelectLayerRequest {
                    authorization: resource(id, ResourceAction::SelectLayer),
                    layer: LayerSelection::Auto,
                };
                assert_eq!(
                    bus.request(wrong_action).await.unwrap().unwrap_err(),
                    WebRtcSignalingError::Forbidden
                );
                assert!(bus.request(delete(id)).await.unwrap().unwrap().deleted);
                wait_for_subscribers(&tx, 0).await;
            }
            let opposite = client_offer(!video, video);
            assert!(
                bus.request(play_request(Some(opposite), Some(params)))
                    .await
                    .unwrap()
                    .is_err()
            );
            wait_for_subscribers(&tx, 0).await;
        }
    })
    .await
    .unwrap();
}
