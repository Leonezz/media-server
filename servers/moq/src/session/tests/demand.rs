use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use server_utils::playback::{Playback, SourceLease, SourceProvider, SourceReply};
use stream_center::{
    errors::StreamCenterResult,
    events::{Publication, PublicationTracks},
};
use stream_types::{PublicationKey, TrackSelection};
use tokio::sync::Semaphore;

use super::{
    admission::{RequireNativeToken, rejected},
    *,
};

#[derive(Clone)]
pub(super) struct Source {
    key: Arc<OnceLock<PublicationKey>>,
    owner: Arc<Semaphore>,
    acquired: Arc<OnceLock<TrackSelection>>,
    tracks: Arc<OnceLock<PublicationTracks>>,
    retentions: Arc<AtomicUsize>,
}

impl Source {
    pub(super) async fn session(auth: AdmissionService) -> (Self, Session) {
        let source = Self {
            key: Arc::default(),
            owner: Arc::new(Semaphore::new(1)),
            acquired: Arc::default(),
            tracks: Arc::default(),
            retentions: Arc::default(),
        };
        let session = Session::with_playback(auth, vec![], Playback::new(source.clone())).await;
        (source, session)
    }

    pub(super) async fn publish(&self, session: &Session) -> Publication {
        let stream = StreamIdentifier::new("live".into(), "a".into()).unwrap();
        let publisher = session
            .center
            .publish(CenterPublish::new(PublishProtocol::RTMP, stream))
            .await
            .unwrap();
        self.key.set(publisher.key().clone()).unwrap();
        publisher
    }

    pub(super) fn check(&self, starts: usize, retained: usize, active: bool) {
        assert_eq!(usize::from(self.acquired.get().is_some()), starts);
        assert_eq!(self.retentions.load(Ordering::SeqCst), retained);
        assert_eq!(self.owner.available_permits(), usize::from(!active));
    }

    fn lease(&self) -> SourceLease {
        let lease = SourceLease::new(
            self.key.get().unwrap().clone(),
            self.owner.clone().try_acquire_owned().unwrap(),
        );
        match self.tracks.get() {
            Some(tracks) => lease.with_tracks(tracks.clone()),
            None => lease,
        }
    }
}

impl SourceProvider for Source {
    fn retain(&self, key: &PublicationKey) -> StreamCenterResult<Option<SourceLease>> {
        self.retentions.fetch_add(1, Ordering::SeqCst);
        assert_eq!(key, self.key.get().unwrap());
        Ok(Some(self.lease()))
    }

    fn acquire<'a>(
        &'a self,
        stream: &'a StreamIdentifier,
        tracks: TrackSelection,
    ) -> SourceReply<'a> {
        Box::pin(async move {
            self.acquired.set(tracks).expect("a session acquires once");
            assert_eq!(stream, &self.key.get().unwrap().stream_id);
            if let Some(observer) = self.tracks.get() {
                observer
                    .wait_for(|state| state.ready_for(tracks))
                    .await
                    .unwrap();
            }
            Ok(Some(self.lease()))
        })
    }
}

fn bounded(id: u64) -> Message {
    let Message::Subscribe(mut request) = subscribe(id, "a", "video") else {
        unreachable!()
    };
    request.parameters = vec![MessageParameter::LocationFilter(
        LocationFilter::AbsoluteGroupRange {
            start: Location::ZERO,
            end_group: GroupId(3),
        },
    )];
    Message::Subscribe(request)
}

async fn cancel(session: &mut Session, id: u64) {
    let sid = request_stream(RequestId(id));
    session
        .engine
        .handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    for event in session.engine.poll().events {
        session
            .bindings
            .handle_event(&mut session.engine, Instant::now(), event)
            .await;
    }
    assert!(
        !session
            .bindings
            .egress()
            .unwrap()
            .is_subscribed(RequestId(id))
    );
}

#[tokio::test]
async fn denied_unknown_and_historical_requests_do_not_start_a_source() {
    let auth = AdmissionService::new(Arc::new(RequireNativeToken), Arc::new(RequireNativeToken));
    let (source, mut denied) = Source::session(auth).await;
    rejected(
        &mut denied,
        subscribe(0, "a", "video"),
        RequestErrorCode::Unauthorized,
    )
    .await;
    source.check(0, 0, false);
    denied.bindings.close().await;

    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    for request in [subscribe(0, "a", "unknown"), fetch(2, "a"), bounded(4)] {
        rejected(&mut session, request, RequestErrorCode::DoesNotExist).await;
    }
    assert!(session.bindings.egress().is_none());
    source.check(0, 0, false);
    session.bindings.close().await;
}

#[tokio::test]
async fn discovery_never_starts_or_retains_a_demand_source_for_an_absent_stream() {
    use moq_formats::transport::messages::{SubscribeNamespaceRequest, SubscribeTracksRequest};

    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    for (index, parts) in [
        &[][..],
        &[TrackNamespace::YAMS_PREFIX],
        &[TrackNamespace::YAMS_PREFIX, "live"],
        &[TrackNamespace::YAMS_PREFIX, "live", "a"],
    ]
    .into_iter()
    .enumerate()
    {
        let namespace_prefix = TrackNamespace::new(
            parts
                .iter()
                .map(|part| Bytes::copy_from_slice(part.as_bytes()))
                .collect(),
        )
        .unwrap();
        let id = index as u64 * 4;
        for request in [
            Message::SubscribeNamespace(SubscribeNamespaceRequest {
                request_id: RequestId(id),
                namespace_prefix: namespace_prefix.clone(),
                parameters: vec![],
            }),
            Message::SubscribeTracks(SubscribeTracksRequest {
                request_id: RequestId(id + 2),
                namespace_prefix,
                parameters: vec![],
            }),
        ] {
            let (reply, actions) = session.request(request).await;
            assert!(matches!(reply, Message::RequestOk(_)) && actions.is_empty());
            source.check(0, 0, false);
        }
    }
    session.bindings.close().await;
    source.check(0, 0, false);
}

#[tokio::test(start_paused = true)]
async fn first_live_alias_waits_for_its_own_track_without_narrowing_the_shared_subscription() {
    use codec_common::audio::AudioCodecCommon;
    use tokio::time::{Duration, timeout};

    for kind in [
        MoqStandardTrackKind::Audio,
        MoqStandardTrackKind::Video,
        MoqStandardTrackKind::Catalog,
    ] {
        let (source, mut session) = Source::session(AdmissionService::local_development()).await;
        let publisher = source.publish(&session).await;
        source.tracks.set(publisher.observe_tracks()).unwrap();
        let audio = super::audio::audio(AudioCodecCommon::OPUS);
        let video = vp8(0, b"key");
        let (first, second) = if kind == MoqStandardTrackKind::Video {
            (audio, video)
        } else {
            (video, audio)
        };
        publisher.send(first).await.unwrap();
        let mut pending = super::super::binding::Admissions::default();
        dispatch_alias(&mut session, &mut pending, 0, Some(kind.track_name()));
        if kind != MoqStandardTrackKind::Catalog {
            assert!(
                timeout(
                    Duration::from_secs(1),
                    next_reply(&mut session, &mut pending)
                )
                .await
                .is_err()
            );
            assert!(session.bindings.egress().is_none());
            publisher.send(second).await.unwrap();
        }
        let (response_id, reply) = timeout(
            Duration::from_secs(2),
            next_reply(&mut session, &mut pending),
        )
        .await
        .unwrap();
        assert!(matches!(reply, Message::SubscribeOk(_)));
        assert_eq!(response_id, RequestId(0));
        assert_eq!(source.acquired.get(), Some(&TrackSelection::Auto));
        let desc = session
            .center
            .describe(&publisher.key().stream_id)
            .await
            .unwrap();
        assert_eq!(desc.subscriber_count, 1);
        assert_eq!(
            desc.subscribers.values().next().unwrap().options.tracks(),
            TrackSelection::Auto
        );
        session.bindings.close().await;
        source.check(1, 0, false);
        publisher.close().await.unwrap();
    }
}

fn dispatch_alias(
    session: &mut Session,
    pending: &mut super::super::binding::Admissions,
    id: u64,
    name: Option<&str>,
) {
    let sid = request_stream(RequestId(id));
    if let Some(kind) = name {
        let bytes = subscribe(id, "a", kind).encode_to_bytes().unwrap();
        session.engine.handle_bi_stream_data(sid, &bytes, false);
    } else {
        session
            .engine
            .handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    }
    for event in session.engine.poll().events {
        pending.dispatch(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            event,
        );
    }
}

async fn next_reply(
    session: &mut Session,
    pending: &mut super::super::binding::Admissions,
) -> (RequestId, Message) {
    loop {
        let result = pending.next().await;
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            result,
        );
        for action in session.engine.poll().actions {
            if let Action::WriteStream {
                bytes, stream_id, ..
            } = action
                && stream_id.dir() == Dir::Bi
                && !bytes.is_empty()
            {
                return (
                    RequestId(stream_id.index() * 2),
                    Message::decode_exact(bytes).unwrap(),
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn missing_track_never_blocks_a_ready_alias_or_claims_a_second_source() {
    use codec_common::audio::AudioCodecCommon;
    use tokio::time::{Duration, timeout};

    for (missing, ready) in [("audio", "video"), ("video", "audio")] {
        let (source, mut session) = Source::session(AdmissionService::local_development()).await;
        let publisher = source.publish(&session).await;
        source.tracks.set(publisher.observe_tracks()).unwrap();
        let frame = |kind| {
            if kind == "video" {
                vp8(0, b"ready")
            } else {
                super::audio::audio(AudioCodecCommon::OPUS)
            }
        };
        publisher.send(frame(ready)).await.unwrap();
        let mut pending = super::super::binding::Admissions::default();
        dispatch_alias(&mut session, &mut pending, 0, Some(missing));
        let authorized = pending.next().await;
        pending.complete(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            authorized,
        );
        tokio::task::yield_now().await;
        dispatch_alias(&mut session, &mut pending, 2, Some(ready));
        let (response_id, reply) = timeout(
            Duration::from_secs(2),
            next_reply(&mut session, &mut pending),
        )
        .await
        .unwrap();
        assert!(matches!(reply, Message::SubscribeOk(_)));
        assert_eq!(response_id, RequestId(2));
        assert!(
            !session
                .bindings
                .egress()
                .unwrap()
                .is_subscribed(RequestId(0))
        );
        assert_eq!(
            session
                .center
                .describe(&publisher.key().stream_id)
                .await
                .unwrap()
                .subscriber_count,
            1
        );
        source.check(1, 0, true);
        if missing == "audio" {
            dispatch_alias(&mut session, &mut pending, 0, None);
            while !pending.is_idle() {
                let result = pending.next().await;
                pending.complete(
                    &mut session.bindings,
                    &mut session.engine,
                    Instant::now(),
                    result,
                );
            }
            assert!(session.engine.poll().actions.is_empty());
        } else {
            publisher.send(frame(missing)).await.unwrap();
            let (response_id, reply) = timeout(
                Duration::from_secs(2),
                next_reply(&mut session, &mut pending),
            )
            .await
            .unwrap();
            assert!(matches!(reply, Message::SubscribeOk(_)));
            assert_eq!(response_id, RequestId(0));
            assert_eq!(
                session
                    .center
                    .describe(&publisher.key().stream_id)
                    .await
                    .unwrap()
                    .subscriber_count,
                1
            );
            cancel(&mut session, 0).await;
        }
        source.check(1, 0, true);
        cancel(&mut session, 2).await;
        source.check(1, 0, false);
        session.bindings.close().await;
        publisher.close().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn live_waiter_keeps_the_same_lease_after_the_last_active_alias_exits() {
    use tokio::time::{Duration, Instant as Clock, timeout};

    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    let publisher = source.publish(&session).await;
    source.tracks.set(publisher.observe_tracks()).unwrap();
    publisher.send(vp8(0, b"key")).await.unwrap();
    let mut pending = super::super::binding::Admissions::default();
    dispatch_alias(&mut session, &mut pending, 0, Some("video"));
    assert!(matches!(
        next_reply(&mut session, &mut pending).await,
        (RequestId(0), Message::SubscribeOk(_))
    ));
    let start = Clock::now();
    dispatch_alias(&mut session, &mut pending, 2, Some("audio"));
    assert!(
        timeout(
            Duration::from_secs(1),
            next_reply(&mut session, &mut pending)
        )
        .await
        .is_err()
    );
    dispatch_alias(&mut session, &mut pending, 0, None);
    source.check(1, 0, true);

    dispatch_alias(&mut session, &mut pending, 4, Some("video"));
    let (response_id, ready) = next_reply(&mut session, &mut pending).await;
    assert!(matches!(ready, Message::SubscribeOk(_)));
    assert_eq!(response_id, RequestId(4));
    source.check(1, 0, true);
    let (response_id, Message::RequestError(error)) = next_reply(&mut session, &mut pending).await
    else {
        panic!("silent audio must time out");
    };
    assert_eq!(response_id, RequestId(2));
    assert_eq!(error.error_code, RequestErrorCode::Timeout);
    assert_eq!(Clock::now() - start, Duration::from_secs(5));
    assert!(
        session
            .bindings
            .egress()
            .unwrap()
            .is_subscribed(RequestId(4))
    );
    source.check(1, 0, true);
    dispatch_alias(&mut session, &mut pending, 4, None);
    source.check(1, 0, false);
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_pending_alias_cannot_claim_a_republished_track() {
    use tokio::time::{Duration, timeout};
    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    let first = source.publish(&session).await;
    let stream = first.key().stream_id.clone();
    source.tracks.set(first.observe_tracks()).unwrap();
    first.send(vp8(0, b"old")).await.unwrap();
    let mut pending = super::super::binding::Admissions::default();
    dispatch_alias(&mut session, &mut pending, 0, Some("audio"));
    assert!(
        timeout(
            Duration::from_secs(1),
            next_reply(&mut session, &mut pending)
        )
        .await
        .is_err()
    );
    source.check(1, 0, true);
    first.close().await.unwrap();
    let fresh = session
        .center
        .publish(CenterPublish::new(PublishProtocol::RTMP, stream.clone()))
        .await
        .unwrap();
    fresh
        .send(super::audio::audio(
            codec_common::audio::AudioCodecCommon::OPUS,
        ))
        .await
        .unwrap();
    let (RequestId(0), Message::RequestError(error)) = timeout(
        Duration::from_secs(1),
        next_reply(&mut session, &mut pending),
    )
    .await
    .unwrap() else {
        panic!("the original publication ended");
    };
    assert_eq!(error.error_code, RequestErrorCode::DoesNotExist);
    assert_eq!(
        session
            .center
            .describe(&stream)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    source.check(1, 0, false);
    session.bindings.close().await;
    fresh.close().await.unwrap();
}

#[tokio::test]
async fn live_aliases_share_one_lease_until_the_last_cancellation_even_with_a_bounded_reader() {
    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    let publisher = source.publish(&session).await;
    for request in [
        subscribe(0, "a", "video"),
        subscribe(2, "a", "audio"),
        bounded(4),
    ] {
        assert!(matches!(
            session.request(request).await.0,
            Message::SubscribeOk(_)
        ));
        source.check(1, 0, true);
    }
    cancel(&mut session, 0).await;
    source.check(1, 0, true);
    cancel(&mut session, 2).await;
    source.check(1, 0, false);
    session.inject(vp8(0, b"bounded"));
    session.engine.poll();
    assert!(matches!(
        session.request(fetch(6, "a")).await.0,
        Message::RequestOk(_)
    ));
    source.check(1, 0, false);
    assert!(matches!(
        session.request(subscribe(8, "a", "audio")).await.0,
        Message::SubscribeOk(_)
    ));
    source.check(1, 1, true);
    session
        .bindings
        .finish_egress(&mut session.engine, PublishDoneCode::TrackEnded);
    source.check(1, 1, false);
    assert!(matches!(
        session.request(subscribe(10, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    source.check(1, 1, false);
    session.bindings.close().await;
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn fetch_then_subscribe_retains_only_the_original_generation() {
    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    let publisher = source.publish(&session).await;
    publisher.send(vp8(0, b"initial")).await.unwrap();
    publisher
        .observe_tracks()
        .wait_for(|state| state.ready_for(TrackSelection::VideoOnly))
        .await
        .unwrap();
    assert!(matches!(
        session.request(fetch(0, "a")).await.0,
        Message::RequestOk(_)
    ));
    source.check(0, 0, false);
    assert!(matches!(
        session.request(subscribe(2, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    source.check(0, 1, true);
    assert_eq!(
        session.bindings.egress().unwrap().timeline.publication(),
        publisher.key()
    );
    session.bindings.close().await;
    source.check(0, 1, false);
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn replacement_while_acquiring_does_not_silently_rebind() {
    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    let first = source.publish(&session).await;
    let key = first.key().clone();
    first.close().await.unwrap();
    let other = session
        .center
        .publish(CenterPublish::new(
            PublishProtocol::RTMP,
            key.stream_id.clone(),
        ))
        .await
        .unwrap();
    assert_ne!(key, *other.key());
    rejected(
        &mut session,
        subscribe(0, "a", "video"),
        RequestErrorCode::DoesNotExist,
    )
    .await;
    source.check(1, 0, false);
    assert!(session.bindings.egress().is_none());
    assert_eq!(
        session
            .center
            .describe(&key.stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    session.bindings.close().await;
    other.close().await.unwrap();
}

#[tokio::test]
async fn reset_before_claim_releases_both_the_subscription_and_its_source() {
    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    let publisher = source.publish(&session).await;
    let mut pending = super::super::binding::Admissions::default();
    let sid = request_stream(RequestId(0));
    let bytes = subscribe(0, "a", "video").encode_to_bytes().unwrap();
    session.engine.handle_bi_stream_data(sid, &bytes, false);
    for event in session.engine.poll().events {
        pending.dispatch(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            event,
        );
    }
    let authorized = pending.next().await;
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        authorized,
    );
    let selected = pending.next().await;
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        selected,
    );
    let prepared = pending.next().await;
    assert_eq!(
        session
            .center
            .describe(&publisher.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        1
    );
    source.check(1, 0, true);
    session
        .engine
        .handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    for event in session.engine.poll().events {
        pending.dispatch(
            &mut session.bindings,
            &mut session.engine,
            Instant::now(),
            event,
        );
    }
    pending.complete(
        &mut session.bindings,
        &mut session.engine,
        Instant::now(),
        prepared,
    );
    source.check(1, 0, false);
    assert!(session.bindings.egress().is_none());
    assert_eq!(
        session
            .center
            .describe(&publisher.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    session.bindings.close().await;
    publisher.close().await.unwrap();
}
