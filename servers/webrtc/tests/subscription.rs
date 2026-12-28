//! WHIP and WHEP signaling, subscription ownership, and negotiation races on quiet streams.

use std::{sync::Arc, time::Duration};
use webrtc_signaling::{
    WebRtcDeleteSessionRequest, WebRtcPatchPayload, WebRtcPatchSessionRequest,
    WebRtcPatchSessionResponse, WebRtcSelectLayerRequest, WebRtcSignaling, WebRtcSignalingError,
    WhepPlayRequest, WhepPlayResponse, WhipPublishRequest, WhipPublishResponse,
};

use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::{VideoCodecCommon, Vp8VideoConfig, Vp9VideoConfig},
};
use futures::FutureExt;
use rtp_formats::payload_types::RtpAudioCodec;
use server_utils::{
    auth::{
        AccessPolicy, AdmissionService, Approval, AuthCredential, AuthFuture, AuthProtocol,
        AuthRequest, Authenticator, AuthorizedRequest, Decision, Identity, Intent, PlayIntent,
        PolicyInput, PublishIntent, RequestMeta, ResourceAction, ResourceIntent, authorize,
    },
    params::parse_playback,
    playback::{Playback, SourceLease, SourceProvider, SourceReply},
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
    StreamIdentifier::new("live".into(), "quiet".into()).unwrap()
}

#[derive(Debug)]
struct TestAuth;
impl Authenticator for TestAuth {
    fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async { Ok(Identity::authenticated("test", "viewer")) })
    }
}

fn authorized<T: Intent>(protocol: AuthProtocol, intent: T) -> AuthorizedRequest<T> {
    let policy = AdmissionService::new(Arc::new(TestAuth), Arc::new(TestAuth));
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
        decision: Default::default(),
        authorization: resource(id, ResourceAction::Delete),
    }
}

fn play_request(offer_sdp: Option<String>, params: Option<&str>) -> WhepPlayRequest {
    WhepPlayRequest {
        follow_tracks: false,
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

/// A zero port can also indicate a bundle-only offer. Conversely, a
/// nonzero inactive section in an answer can carry ICE without a sender.
fn assert_whep_tracks(sdp: &str, video: bool, audio: bool) {
    use sdp_formats::{
        attributes::{
            SDPAttribute, extension::SdpAttributeExtension, media_direction::MediaDirection,
        },
        session::{SDPMediaType, Sdp},
    };
    use webrtc_formats::sdp_extension::rfc8843::{BundleOnly, Group, Mid};
    let description = Sdp::parse(sdp).unwrap();
    let group = description
        .attributes
        .iter()
        .find_map(|a| Group::try_from_attr(a).ok().filter(Group::is_bundle))
        .expect("WHEP BUNDLE group");
    for (kind, expected) in [(SDPMediaType::Video, video), (SDPMediaType::Audio, audio)] {
        let mut sections = description
            .media_description
            .iter()
            .filter(|m| m.media_line.media_type == kind);
        let Some(section) = sections.next() else {
            assert!(!expected, "missing {kind:?} track");
            continue;
        };
        assert!(sections.next().is_none(), "duplicate {kind:?} track");
        let attrs = &section.attributes;
        let mid = attrs
            .iter()
            .find_map(|a| Mid::try_from_attr(a).ok())
            .unwrap()
            .0;
        let bundled = group.mids.contains(&mid);
        let only = attrs.iter().any(|a| BundleOnly::try_from_attr(a).is_ok());
        let port = section.media_line.port.port;
        let mut directions = attrs.iter().filter_map(|a| match a {
            SDPAttribute::MediaDirection(d) => Some(*d),
            _ => None,
        });
        let direction = directions.next().expect("WHEP direction");
        assert!(directions.next().is_none());
        if expected {
            assert!(bundled);
            assert_eq!(port, if only { 0 } else { 9 });
            assert_eq!(direction, MediaDirection::SendOnly);
            assert!(attrs.iter().any(|a| a.name() == "ssrc"));
        } else {
            assert!(!only);
            assert_eq!(direction, MediaDirection::Inactive);
            assert!(!attrs.iter().any(|a| matches!(a.name(), "ssrc" | "msid")));
            if bundled {
                assert_eq!(group.mids.first(), Some(&mid));
                assert_eq!(port, 9);
                assert!(attrs.iter().any(|a| a.name() == "ice-ufrag"));
            } else {
                assert_eq!(port, 0);
            }
        }
    }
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
        decision: Default::default(),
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

async fn start_server(tx: StreamCenterHandle) -> (WebRtcSignaling, AbortOnDropHandle<()>) {
    start_server_until(tx, CancellationToken::new()).await
}

async fn start_server_until(
    tx: StreamCenterHandle,
    shutdown: CancellationToken,
) -> (WebRtcSignaling, AbortOnDropHandle<()>) {
    start_with_playback(tx, shutdown, Playback::default()).await
}

async fn start_with_playback(
    tx: StreamCenterHandle,
    shutdown: CancellationToken,
    playback: Playback,
) -> (WebRtcSignaling, AbortOnDropHandle<()>) {
    let server = WebRtcServer::new(
        WebRtcServerConfig {
            address: "127.0.0.1".parse().unwrap(),
            port: 0,
            candidate_ips: "127.0.0.1".parse().unwrap(),
            ice_tcp: webrtc_server::config::IceTcp::Disabled,
            ..Default::default()
        },
        tx,
    )
    .prepare()
    .await
    .unwrap();
    let server = server.with_playback(playback);
    let bus = server.signaling();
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
        let mut stalled = Box::pin(open_play(&bus, request(None)));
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

        let (opened, ()) = tokio::join!(open_play(&bus, request(None)), async {
            for _ in 0..2 {
                forward_request(&tx, proxy_rx.recv().await.unwrap()).unwrap();
            }
        });
        let session = opened.unwrap();
        assert!(matches!(
            bus.patch(WebRtcPatchSessionRequest {
                decision: Default::default(),
                authorization: resource(&session.session_id, ResourceAction::Patch),
                if_match: Some(format!("\"{}\"", session.etag)),
                payload: WebRtcPatchPayload::TrickleIceSdpFrag("a=end-of-candidates\r\n".into()),
            })
            .await,
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        assert!(
            bus.delete(delete(&session.session_id))
                .await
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
            let mut call = Box::pin(open_play(&bus, request(None)));
            tokio::select! {
                event = proxy_rx.recv() => {
                    let Some(StreamCenterEvent::Describe { result_sender, .. }) = event else {
                        panic!("expected Describe");
                    };
                    held.push((call, result_sender));
                    assert!(held.len() < 1024, "setup requests were not bounded");
                }
                result = &mut call => {
                    assert!(matches!(result, Err(WebRtcSignalingError::Unavailable)));
                    break;
                }
            }
        }
        let (call, mut responder) = held.pop().expect("at least one admitted request");
        drop(call);
        responder.closed().await;
        let mut replacement = Box::pin(open_play(&bus, request(None)));
        tokio::select! {
            event = proxy_rx.recv() => assert!(matches!(event, Some(StreamCenterEvent::Describe { .. }))),
            result = &mut replacement => panic!("cancelled slot was not released: {result:?}"),
        }
    }).await.expect("cancelled setup retained its StreamCenter request");
}

struct ReservedSource(
    stream_types::PublicationKey,
    Arc<tokio::sync::Semaphore>,
    Arc<std::sync::atomic::AtomicUsize>,
);
impl SourceProvider for ReservedSource {
    fn retain(
        &self,
        _: &stream_types::PublicationKey,
    ) -> stream_center::errors::StreamCenterResult<Option<server_utils::playback::SourceLease>>
    {
        panic!("initial playback must acquire by authorized stream")
    }

    fn acquire<'a>(
        &'a self,
        stream: &'a StreamIdentifier,
        _: stream_types::TrackSelection,
    ) -> SourceReply<'a> {
        assert_eq!(stream, &self.0.stream_id);
        self.2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            let permit = self.1.clone().try_acquire_owned().unwrap();
            Ok(Some(SourceLease::new(self.0.clone(), permit)))
        })
    }
}

#[tokio::test]
async fn whep_waits_for_the_receivable_tracks_and_answers_only_those_sections() {
    use stream_types::TrackSelection::{self, AudioOnly, Auto, VideoOnly};

    struct Observe(tokio::sync::mpsc::Sender<TrackSelection>);
    impl SourceProvider for Observe {
        fn retain(
            &self,
            _: &stream_types::PublicationKey,
        ) -> stream_center::errors::StreamCenterResult<Option<server_utils::playback::SourceLease>>
        {
            panic!("initial playback must acquire by authorized stream")
        }

        fn acquire<'a>(
            &'a self,
            _: &'a StreamIdentifier,
            tracks: TrackSelection,
        ) -> SourceReply<'a> {
            self.0.try_send(tracks).unwrap();
            Box::pin(async { Ok(None) })
        }
    }

    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let publisher = publish_declared(
            &tx,
            Some(VideoCodecCommon::VP8),
            Some(AudioCodecCommon::OPUS),
            true,
        )
        .await;
        let (send, mut received) = tokio::sync::mpsc::channel(1);
        let (bus, _server) =
            start_with_playback(tx, CancellationToken::new(), Playback::new(Observe(send))).await;
        let both = client_offer(true, true);
        let audio_only = both.replacen("a=recvonly", "a=sendonly", 1);
        let video_override = both
            .replace("t=0 0\r\n", "t=0 0\r\na=sendonly\r\n")
            .replacen("a=recvonly\r\n", "a=sendrecv\r\n", 1)
            .replace("a=recvonly\r\n", "");
        for (offer, query, tracks) in [
            (client_offer(true, false), None, VideoOnly),
            (client_offer(false, true), None, AudioOnly),
            (audio_only.clone(), None, AudioOnly),
            (video_override, None, VideoOnly),
            (both.clone(), Some("tracks=audio"), AudioOnly),
            (both.replace("a=recvonly\r\n", ""), None, Auto),
        ] {
            let response = open_play(&bus, play_request(Some(offer), query))
                .await
                .unwrap();
            assert_eq!(received.try_recv().unwrap(), tracks);
            assert_whep_tracks(&response.sdp, tracks.video(), tracks.audio());
            assert!(
                bus.delete(delete(&response.session_id))
                    .await
                    .unwrap()
                    .deleted
            );
        }
        for query in ["tracks=video", "layer=low"] {
            assert!(matches!(
                open_play(&bus, play_request(Some(audio_only.clone()), Some(query))).await,
                Err(WebRtcSignalingError::BadRequest(_))
            ));
            assert!(received.try_recv().is_err());
        }
        publisher.close().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn quiet_source_survives_failed_cancelled_and_deleted_whep_sessions() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let publisher = publish(&tx).await;
        let slot = Arc::new(tokio::sync::Semaphore::new(1));
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let playback = Playback::new(ReservedSource(
            publisher.key().clone(),
            slot.clone(),
            starts.clone(),
        ));
        let (bus, _server) =
            start_with_playback(tx.clone(), CancellationToken::new(), playback).await;
        for malformed in [
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n".into(),
            client_offer(true, true) + "a=rtpmap:111 PRIVATE/48000/2\r\n",
            client_offer(true, true).replace("a=recvonly", "a=sendonly"),
            client_offer(true, true)
                .replace("a=recvonly\r\n", "")
                .replace("t=0 0\r\n", "t=0 0\r\na=sendonly\r\n"),
        ] {
            assert!(matches!(
                open_play(&bus, request(Some(malformed))).await,
                Err(WebRtcSignalingError::InvalidDescription(_))
            ));
            assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert_eq!(slot.available_permits(), 1);
            assert!(
                tx.describe(&stream_id())
                    .await
                    .unwrap()
                    .subscribers
                    .is_empty()
            );
        }

        let incompatible = play_request(Some(client_offer(false, true)), Some("tracks=video"));
        assert!(matches!(
            open_play(&bus, incompatible).await,
            Err(WebRtcSignalingError::BadRequest(_))
        ));
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Drop the response before the dispatcher starts the abandoned call.
        assert!(open_play(&bus, request(None)).now_or_never().is_none());
        let mut abandoned = bus.play(request(None)).await.unwrap();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        let (_reply, lease) = abandoned.take_reply().unwrap();
        wait_for_subscribers(&tx, 1).await;
        assert_eq!(slot.available_permits(), 0);
        drop((abandoned, lease));
        wait_for_subscribers(&tx, 0).await;
        while slot.available_permits() == 0 {
            yield_now().await;
        }
        for client_offer in [None, Some(client_offer(true, true))] {
            let is_answer = client_offer.is_some();
            let response = open_play(&bus, request(client_offer)).await.unwrap();
            assert_whep_tracks(&response.sdp, true, !is_answer);
            assert!(response.sdp.contains("VP8/90000"));
            assert!(!response.sdp.contains("opus/48000"));
            if is_answer {
                assert!(response.sdp.contains("m=audio 0 "));
            } else {
                assert!(response.sdp.contains("m=audio 0 "));
                assert!(response.sdp.contains("a=bundle-only\r\n"));
                assert!(response.sdp.contains("mpeg4-generic/48000/2"));
                assert!(response.sdp.contains("config=1190"));
            }

            wait_for_subscribers(&tx, 1).await;
            let desc = tx.describe(&stream_id()).await.unwrap();
            let sub = desc.subscribers.values().next().unwrap();
            assert_eq!(
                sub.endpoint.session_id.as_deref(),
                Some(response.session_id.as_str())
            );
            assert_eq!(sub.attributes.label(), Some("retained"));
            assert_eq!(slot.available_permits(), 0);
            let deleted = bus.delete(delete(&response.session_id)).await.unwrap();
            assert!(deleted.deleted);
            assert_eq!(slot.available_permits(), 1);
            assert!(
                tx.describe(&stream_id())
                    .await
                    .unwrap()
                    .subscribers
                    .is_empty()
            );
        }
    })
    .await
    .expect("WHEP cleanup must not wait for another frame or the ICE timeout");
}

#[tokio::test]
async fn replay_budget_rejection_preserves_the_cause_and_releases_admission() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoFrameInfo, VideoFrameUnit},
    };
    use stream_center::{
        errors::StreamCenterError, events::SubscribeRequest, stream_source::PlayProtocol,
    };
    use yams_diagnostics::{DiagnosticReport, find_source};

    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let publisher = publish(&tx).await;
        let (bus, _server) = start_server(tx.clone()).await;
        // Each unread cursor is charged for this keyframe, but all share
        // its backing allocation. No peer starts ICE or transmits its bytes.
        publisher
            .send(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: vec![0; 4 * 1024 * 1024].into(),
                },
            })
            .await
            .unwrap();
        publisher
            .observe_tracks()
            .wait_for(|tracks| tracks.video_key.is_some())
            .await
            .unwrap();
        let query = Some("tracks=video&replayGops=100");
        let options = parse_playback(query).unwrap();
        let mut held = Vec::new();
        loop {
            let request =
                SubscribeRequest::current(PlayProtocol::WebRTC, stream_id(), options.clone());
            match tx.subscribe(request).await {
                Ok(subscription) => held.push(subscription),
                Err(StreamCenterError::ReplayTooLarge) => break,
                Err(error) => panic!("unexpected subscription failure: {error}"),
            }
        }
        for offer in [None, Some(client_offer(true, false))] {
            let error = open_play(&bus, play_request(offer, query))
                .await
                .unwrap_err();
            assert!(matches!(error, WebRtcSignalingError::SourceUnavailable(_)));
            assert!(matches!(
                find_source::<StreamCenterError>(&error),
                Some(StreamCenterError::ReplayTooLarge)
            ));
            assert_eq!(
                DiagnosticReport::capture(&error).code(),
                "stream.replay_too_large"
            );
            assert_eq!(
                tx.describe(&stream_id()).await.unwrap().subscribers.len(),
                held.len()
            );
        }
        held.pop().unwrap().close().await.unwrap();
        let replay = open_play(&bus, play_request(None, query)).await.unwrap();
        assert!(
            bus.delete(delete(&replay.session_id))
                .await
                .unwrap()
                .deleted
        );
        drop(held);
        wait_for_subscribers(&tx, 0).await;
        publisher.close().await.unwrap();
    })
    .await
    .expect("WHEP replay budget was not released");
}

/// Hold the Subscribe event until the source has changed, after WHEP has built its SDP.
async fn play_during_change<T>(
    tx: &StreamCenterHandle,
    bus: &WebRtcSignaling,
    proxy: &mut mpsc::Receiver<StreamCenterEvent>,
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
    let (response, result) = tokio::join!(open_play(bus, request(None)), forward);
    (response, result)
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
                    bus.delete(delete(&response.session_id))
                        .await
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
async fn conflicting_payloads_reject_whep_post_and_leave_patch_retryable() {
    fn assert_conflict(error: &WebRtcSignalingError, operation: &str) {
        use sdp_formats::errors::SDPError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        assert!(matches!(error, WebRtcSignalingError::InvalidDescription(_)));
        assert!(matches!(
            find_source::<SDPError>(error),
            Some(SDPError::ConflictingPayload {
                attribute: "rtpmap",
                payload_type: 111,
            })
        ));
        let report = DiagnosticReport::capture(error);
        assert_eq!(report.code(), "sdp.payload_conflict");
        assert_eq!(report.frames()[0].operation(), operation);
        assert_eq!(report.frames()[1].operation(), "webrtc.rtp_payloads");
        let text = format!("{report} {error} {error:?}");
        assert!(!text.contains("PRIVATE"));
        assert!(!text.contains("Password"));
    }

    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let _publisher = publish_declared(
            &tx,
            Some(VideoCodecCommon::VP8),
            Some(AudioCodecCommon::OPUS),
            true,
        )
        .await;
        let (bus, _server) = start_server(tx.clone()).await;
        // The final section is audio. Video alone would otherwise be usable.
        let conflict = "a=rtpmap:111 PRIVATE/48000/2\r\n";
        let offer = client_offer(true, true) + conflict;
        let Err(error) = open_play(&bus, request(Some(offer))).await else {
            panic!("conflicting offer accepted");
        };
        assert_conflict(&error, "webrtc.negotiate");
        assert!(
            tx.describe(&stream_id())
                .await
                .unwrap()
                .subscribers
                .is_empty()
        );

        let offer = open_play(&bus, request(None)).await.unwrap();
        let before = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(before.len(), 1);
        let mut bad = answer_request(&offer, true);
        let WebRtcPatchPayload::AnswerSdp(answer) = &mut bad.payload else {
            unreachable!()
        };
        answer.push_str(conflict);
        let Err(error) = bus.patch(bad).await else {
            panic!("conflicting answer accepted");
        };
        assert_conflict(&error, "whep.answer");
        assert!(matches!(
            bus.patch(answer_request(&offer, true)).await,
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        let after = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(after.len(), 1);
        assert_eq!(before.keys().next(), after.keys().next());
        assert!(bus.delete(delete(&offer.session_id)).await.unwrap().deleted);
        wait_for_subscribers(&tx, 0).await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn incompatible_whep_answer_direction_rejects_patch_and_keeps_the_same_offer() {
    use sdp_formats::attributes::media_direction::MediaDirection;
    use webrtc_proto::errors::WebRtcProtoError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let _publisher = publish_declared(&tx, None, Some(AudioCodecCommon::OPUS), true).await;
        let (bus, _server) = start_server(tx.clone()).await;
        let offer = open_play(&bus, request(None)).await.unwrap();
        let before = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(before.len(), 1);
        let mut bad = answer_request(&offer, false);
        let WebRtcPatchPayload::AnswerSdp(answer) = &mut bad.payload else {
            unreachable!()
        };
        *answer = answer.replace("a=recvonly", "a=sendonly");
        let Err(error) = bus.patch(bad).await else {
            panic!("sendonly answer accepted for a sendonly offer");
        };
        assert!(matches!(error, WebRtcSignalingError::InvalidDescription(_)));
        assert!(matches!(
            find_source::<WebRtcProtoError>(&error),
            Some(WebRtcProtoError::AnswerDirection {
                media_index: 0,
                expected: MediaDirection::RecvOnly,
                actual: MediaDirection::SendOnly,
                ..
            })
        ));
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "webrtc.answer_direction");
        assert_eq!(report.frames()[0].operation(), "whep.answer");
        let origin = report.reason().unwrap().origin().unwrap();
        assert!(origin.file().ends_with("answer.rs"));
        let text = format!("{report} {error} {error:?}");
        assert!(text.contains("media_index=0"));
        assert!(text.contains("expected=recvonly"));
        assert!(text.contains("actual=sendonly"));
        assert!(!text.contains("playerPassword"));
        assert!(!text.contains("playerUfrag"));
        assert!(matches!(
            bus.patch(answer_request(&offer, false)).await,
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        let after = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(after.len(), 1);
        assert_eq!(before.keys().next(), after.keys().next());
        assert!(bus.delete(delete(&offer.session_id)).await.unwrap().deleted);
        wait_for_subscribers(&tx, 0).await;
    })
    .await
    .expect("corrected WHEP answer was not accepted");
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
        let offer = open_play(&bus, request(None)).await.unwrap();
        let before = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(before.len(), 1);
        configure_video(640).await;

        assert!(matches!(
            bus.patch(answer_request(&offer, true)).await,
            Err(WebRtcSignalingError::Conflict(_))
        ));
        // The failed validation must leave the same offer and subscriber usable.
        assert!(matches!(
            bus.patch(answer_request(&offer, false)).await,
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        let after = tx.describe(&stream_id()).await.unwrap().subscribers;
        assert_eq!(after.len(), 1);
        assert_eq!(before.keys().next(), after.keys().next());
        assert!(bus.delete(delete(&offer.session_id)).await.unwrap().deleted);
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
            stream_id: id.stream_name(),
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
        let mut call = Box::pin(open_publish(&bus, publish.clone()));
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
            open_publish(
                &bus,
                WhipPublishRequest {
                    offer_sdp: String::new(),
                    ..publish.clone()
                }
            )
            .await
            .is_err()
        );
        while tx.describe(&stream_id()).await.is_ok() {
            yield_now().await;
        }
        let (replacement, ()) = tokio::join!(open_publish(&bus, publish), async {
            forward_request(&tx, proxy_rx.recv().await.unwrap()).unwrap();
        });
        let replacement = replacement.unwrap();
        assert!(
            bus.delete(delete(&replacement.session_id))
                .await
                .unwrap()
                .deleted
        );
    })
    .await
    .expect("a cancelled WHIP response must release the name before ICE times out");
}

#[tokio::test]
async fn explicit_whep_audio_needs_a_matching_asc_before_registering() {
    let (tx, _center) = start_center();
    let (bus, _server) = start_server(tx.clone()).await;
    let publisher = publish(&tx).await;
    let browser = client_offer(true, true);
    assert!(matches!(
        open_play(&bus, play_request(Some(browser), Some("tracks=audio"))).await,
        Err(WebRtcSignalingError::BadRequest(_))
    ));
    assert_eq!(tx.describe(&stream_id()).await.unwrap().subscriber_count, 0);
    let offer = open_play(&bus, play_request(None, Some("tracks=audio")))
        .await
        .unwrap();
    assert!(offer.sdp.contains("mpeg4-generic/48000/2"));
    assert!(!offer.sdp.contains("m=video"));
    assert!(bus.delete(delete(&offer.session_id)).await.unwrap().deleted);
    wait_for_subscribers(&tx, 0).await;
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn whep_rejects_requested_mpeg_or_ac3_audio_before_subscribing() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let (bus, _server) = start_server(tx.clone()).await;
        for codec in [AudioCodecCommon::MP3, AudioCodecCommon::AC3] {
            let publisher =
                publish_declared(&tx, Some(VideoCodecCommon::VP8), Some(codec), true).await;
            for offer in [None, Some(client_offer(true, true))] {
                assert!(matches!(
                    open_play(&bus, request(offer.clone())).await,
                    Err(WebRtcSignalingError::InvalidDescription(_))
                ));
                wait_for_subscribers(&tx, 0).await;
                let response = open_play(&bus, play_request(offer, Some("tracks=video")))
                    .await
                    .unwrap();
                assert_whep_tracks(&response.sdp, true, false);
                assert!(
                    bus.delete(delete(&response.session_id))
                        .await
                        .unwrap()
                        .deleted
                );
                wait_for_subscribers(&tx, 0).await;
            }
            publisher.close().await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn single_track_and_unknown_sources_do_not_advertise_unusable_media() {
    timeout(Duration::from_secs(5), async {
        let (tx, _center) = start_center();
        let (bus, _server) = start_server(tx.clone()).await;
        let offer = client_offer(true, true);
        for (video, audio, complete) in [
            (Some(VideoCodecCommon::VP8), None, true),
            (Some(VideoCodecCommon::VP8), None, false),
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
                let res = open_play(&bus, request(sdp)).await;
                if playable_audio || playable_video {
                    let res = res.unwrap();
                    assert_whep_tracks(&res.sdp, playable_video, playable_audio);
                    // Answers keep both offered m-lines. A server offer
                    // includes only the tracks the source can actually send.
                    assert_eq!(res.sdp.contains("m=video "), is_answer || playable_video);
                    assert_eq!(res.sdp.contains("m=audio "), is_answer || playable_audio);
                    assert!(bus.delete(delete(&res.session_id)).await.unwrap().deleted);
                } else if !complete {
                    assert!(matches!(res, Err(WebRtcSignalingError::Unavailable)));
                    let malformed = open_play(&bus, request(Some("invalid offer".into()))).await;
                    assert!(matches!(
                        malformed,
                        Err(WebRtcSignalingError::InvalidDescription(_))
                    ));
                } else {
                    assert!(matches!(res, Err(WebRtcSignalingError::BadRequest(_))));
                }
                wait_for_subscribers(&tx, 0).await;
            }
            if playable_audio || playable_video {
                // The peer requested only the other media kind.
                let opposite = client_offer(!playable_video, !playable_audio);
                let result = open_play(&bus, request(Some(opposite))).await;
                if complete {
                    assert!(matches!(result, Err(WebRtcSignalingError::BadRequest(_))));
                } else {
                    assert!(matches!(result, Err(WebRtcSignalingError::Unavailable)));
                }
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
            open_play(&bus, missing).await,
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
            open_play(&bus, only_audio).await,
            Err(WebRtcSignalingError::BadRequest(_))
        ));
        let play = play_request(None, Some("layer=low"));
        let response = open_play(&bus, play).await.unwrap();
        assert!(response.sdp.contains("VP8/90000"));
        assert!(!response.sdp.contains("VP9/90000"));
        let select = |rid: &str| WebRtcSelectLayerRequest {
            decision: Default::default(),
            authorization: resource(&response.session_id, ResourceAction::SelectLayer),
            layer: LayerSelection::Fixed(LayerId::new(rid.into()).unwrap()),
        };
        // Dropping video in a server-offer answer would invalidate the
        // explicitly requested RID. A corrected answer can still commit.
        assert!(matches!(
            bus.patch(answer_request(&response, false)).await,
            Err(WebRtcSignalingError::Conflict(_))
        ));
        // Both low and mid use VP8. Before the first keyframe a premature
        // switch would replace low as the pending RID and invalidate PATCH.
        assert!(matches!(
            bus.select_layer(select("mid")).await,
            Err(WebRtcSignalingError::Conflict(_))
        ));
        assert!(matches!(
            bus.patch(answer_request(&response, true)).await,
            Ok(WebRtcPatchSessionResponse::NoContent)
        ));
        assert!(matches!(
            bus.select_layer(select("high")).await,
            Err(WebRtcSignalingError::BadRequest(_))
        ));
        let switched = bus.select_layer(select("mid")).await.unwrap();
        assert_eq!(switched.target_layer.as_deref(), Some("mid"));
        assert!(
            bus.delete(delete(&response.session_id))
                .await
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
                let reply = open_play(&bus, play_request(sdp, Some(params)))
                    .await
                    .unwrap();
                assert_whep_tracks(&reply.sdp, video, !video);
                let desc = tx.describe(&stream_id()).await.unwrap();
                let sub = desc.subscribers.values().next().unwrap();
                assert_eq!(sub.options, parse_playback(Some(params)).unwrap());
                assert_eq!(sub.attributes.label(), Some("retained"));
                let id = &reply.session_id;
                let anonymous = authorize(
                    &server_utils::auth::AdmissionService::local_development(),
                    RequestMeta::new(
                        AuthProtocol::WebRtcResource,
                        Some("127.0.0.1:1234".parse().unwrap()),
                        None,
                    ),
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
                        .delete(WebRtcDeleteSessionRequest {
                            decision: Default::default(),
                            authorization,
                        })
                        .await
                        .unwrap_err();
                    assert!(matches!(err, WebRtcSignalingError::Forbidden));
                }
                let wrong_action = WebRtcSelectLayerRequest {
                    decision: Default::default(),
                    authorization: resource(id, ResourceAction::SelectLayer),
                    layer: LayerSelection::Auto,
                };
                assert!(matches!(
                    bus.select_layer(wrong_action).await,
                    Err(WebRtcSignalingError::Forbidden)
                ));
                assert!(bus.delete(delete(id)).await.unwrap().deleted);
                wait_for_subscribers(&tx, 0).await;
            }
            let opposite = client_offer(!video, video);
            assert!(
                open_play(&bus, play_request(Some(opposite), Some(params)))
                    .await
                    .is_err()
            );
            wait_for_subscribers(&tx, 0).await;
        }
    })
    .await
    .unwrap();
}

async fn open_play(
    handle: &WebRtcSignaling,
    req: WhepPlayRequest,
) -> Result<WhepPlayResponse, WebRtcSignalingError> {
    let mut handoff = handle.play(req).await?;
    let (reply, _) = handoff.take_reply()?;
    handoff.claim()?;
    Ok(reply)
}

async fn open_publish(
    handle: &WebRtcSignaling,
    req: WhipPublishRequest,
) -> Result<WhipPublishResponse, WebRtcSignalingError> {
    let mut handoff = handle.publish(req).await?;
    let (reply, _) = handoff.take_reply()?;
    handoff.claim()?;
    Ok(reply)
}

impl AccessPolicy for TestAuth {
    fn evaluate(&self, _: PolicyInput<'_>) -> Result<Decision, server_utils::auth::AuthError> {
        Ok(Decision::Allow(Approval {
            attributes: PublicAttributes::new("retained".into()).unwrap(),
            ..Default::default()
        }))
    }
}
