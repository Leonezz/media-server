use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};

use moq_formats::transport::params::SubscriptionFilter;
use server_utils::playback::{Playback, SourceLease, SourceProvider, SourceReply};
use stream_center::{
    errors::StreamCenterResult,
    events::{Publication, PublicationKey},
};
use stream_types::TrackSelection;
use tokio::sync::Semaphore;

use super::{
    admission::{RequireNativeToken, rejected},
    *,
};

#[derive(Clone)]
struct Source {
    key: Arc<OnceLock<PublicationKey>>,
    owner: Arc<Semaphore>,
    acquired: Arc<OnceLock<TrackSelection>>,
    retentions: Arc<AtomicUsize>,
}

impl Source {
    async fn session(auth: AdmissionService) -> (Self, Session) {
        let source = Self {
            key: Arc::default(),
            owner: Arc::new(Semaphore::new(1)),
            acquired: Arc::default(),
            retentions: Arc::default(),
        };
        let session = Session::with_playback(auth, vec![], Playback::new(source.clone())).await;
        (source, session)
    }

    async fn publish(&self, session: &Session) -> Publication {
        let stream = StreamIdentifier::new("live".into(), "a".into()).unwrap();
        let publisher = session
            .center
            .publish(CenterPublish::new(PublishProtocol::RTMP, stream))
            .await
            .unwrap();
        self.key.set(publisher.key().clone()).unwrap();
        publisher
    }

    fn check(&self, starts: usize, retained: usize, active: bool) {
        assert_eq!(usize::from(self.acquired.get().is_some()), starts);
        assert_eq!(self.retentions.load(Ordering::SeqCst), retained);
        assert_eq!(self.owner.available_permits(), usize::from(!active));
    }

    fn lease(&self) -> SourceLease {
        SourceLease::new(
            self.key.get().unwrap().clone(),
            self.owner.clone().try_acquire_owned().unwrap(),
        )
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
            Ok(Some(self.lease()))
        })
    }
}

fn bounded(id: u64) -> Message {
    let Message::Subscribe(mut request) = subscribe(id, "a", "video") else {
        unreachable!()
    };
    request
        .parameters
        .push(MessageParameter::SubscriptionFilter(
            SubscriptionFilter::AbsoluteRange {
                start: Location::ZERO,
                end_group: GroupId(3),
            },
        ));
    Message::Subscribe(request)
}

async fn cancel(session: &mut Session, id: u64) {
    let sid = StreamId::new(Side::Client, Dir::Bi, id / 2 + 1);
    session.engine.handle_bi_stream_data(sid, &[], true);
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
        rejected(&mut session, request, RequestErrorCode::TrackDoesNotExist).await;
    }
    assert!(session.bindings.egress().is_none());
    source.check(0, 0, false);
    session.bindings.close().await;
}

#[tokio::test]
async fn first_live_alias_waits_for_its_own_track_without_narrowing_the_shared_subscription() {
    for (kind, expected) in [
        (MoqStandardTrackKind::Audio, TrackSelection::AudioOnly),
        (MoqStandardTrackKind::Video, TrackSelection::VideoOnly),
        (MoqStandardTrackKind::Catalog, TrackSelection::Auto),
    ] {
        let (source, mut session) = Source::session(AdmissionService::local_development()).await;
        let publisher = source.publish(&session).await;
        assert!(matches!(
            session
                .request(subscribe(0, "a", kind.track_name()))
                .await
                .0,
            Message::SubscribeOk(_)
        ));
        assert_eq!(source.acquired.get(), Some(&expected));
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

#[tokio::test]
async fn live_aliases_share_one_lease_until_the_last_fin_even_with_a_bounded_reader() {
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
    assert!(matches!(
        session.request(fetch(6, "a")).await.0,
        Message::FetchOk(_)
    ));
    source.check(1, 0, false);
    assert!(matches!(
        session.request(subscribe(8, "a", "audio")).await.0,
        Message::SubscribeOk(_)
    ));
    source.check(1, 1, true);
    session.bindings.mark_egress_ended(&mut session.engine);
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
    assert!(matches!(
        session.request(fetch(0, "a")).await.0,
        Message::FetchOk(_)
    ));
    source.check(0, 0, false);
    assert!(matches!(
        session.request(subscribe(2, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    source.check(0, 1, true);
    assert_eq!(
        session
            .bindings
            .egress()
            .unwrap()
            .subscription
            .publication(),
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
        RequestErrorCode::TrackDoesNotExist,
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
async fn fin_before_claim_releases_both_the_subscription_and_its_source() {
    let (source, mut session) = Source::session(AdmissionService::local_development()).await;
    let publisher = source.publish(&session).await;
    let mut pending = super::super::binding::Admissions::default();
    let sid = StreamId::new(Side::Client, Dir::Bi, 1);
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
    let prepared = pending.next().await;
    source.check(1, 0, true);
    session.engine.handle_bi_stream_data(sid, &[], true);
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
