use super::*;
use moq_formats::transport::{
    messages::{
        PublishRequest, RequestUpdateMessage, SubscribeNamespaceRequest, SubscribeRequest,
        SubscribeTracksRequest,
    },
    params::AuthToken,
};
use moq_quinn_proto::{Dir, Side, StreamId};
use server_utils::auth::{
    AccessPolicy, Approval, AuthError, AuthFuture, AuthRequest, Authenticator, Decision, Identity,
    MoqObjectOperation, PolicyInput,
};
use tokio_util::bytes::Bytes;

#[derive(Debug)]
struct Policy;

impl Authenticator for Policy {
    fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async { Ok(Identity::authenticated("issuer", "viewer")) })
    }
}

impl AccessPolicy for Policy {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        let server_utils::auth::Action::MoqObject(intent) = input.action else {
            panic!("unexpected media operation");
        };
        let mut approval = Approval::default();
        if intent
            .namespace()
            .last()
            .is_some_and(|field| field == b"hidden")
            || matches!(intent.operation(), MoqObjectOperation::Fill {track, ..} if track == b"no-fill")
        {
            return Ok(Decision::Deny);
        }
        if intent
            .namespace()
            .last()
            .is_some_and(|field| field == b"short")
        {
            approval.expires_at = Some(Deadline::now() + Duration::from_secs(1));
        }
        Ok(Decision::Allow(approval))
    }
}

fn peer() -> SocketAddr {
    "127.0.0.1:443".parse().unwrap()
}

fn namespace(tail: &'static [u8]) -> TrackNamespace {
    TrackNamespace(vec![Bytes::from_static(b"\xff/"), Bytes::from_static(tail)])
}

fn key(session: &Session, id: u64) -> Key {
    Key {
        peer: session.id,
        id: RequestId(id),
    }
}

fn next(session: &mut Session) -> Action {
    session.actions.try_recv().expect("expected action").value
}

fn quiet(session: &mut Session) {
    assert!(matches!(
        session.actions.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

fn discovery(id: RequestId, tracks: bool, params: Vec<Param>) -> DiscoveryEvent {
    let stream_id = StreamId::new(Side::Client, Dir::Bi, 0);
    let namespace_prefix = TrackNamespace(vec![Bytes::from_static(b"\xff/")]);
    if tracks {
        DiscoveryEvent::SubscribeTracksRequested {
            stream_id,
            request: SubscribeTracksRequest {
                request_id: id,
                namespace_prefix,
                parameters: params,
            },
        }
    } else {
        DiscoveryEvent::SubscribeNamespaceRequested {
            stream_id,
            request: SubscribeNamespaceRequest {
                request_id: id,
                namespace_prefix,
                parameters: params,
            },
        }
    }
}

async fn fixture() -> (Router, Session, Session, Grant) {
    let auth = AdmissionService::new(Arc::new(Policy), Arc::new(Policy));
    let mut router = Router::new(auth, NonZeroUsize::new(8).unwrap());
    let viewer = router.register(peer());
    let publisher = router.register(peer());
    let mut event = Event::Discovery(discovery(RequestId(0), false, vec![]));
    let grant = Admission::prepare(&mut event, peer(), &viewer.session_id, None)
        .unwrap()
        .authorize(&router.auth)
        .await
        .unwrap();
    (router, viewer, publisher, grant)
}

fn update(
    router: &mut Router,
    viewer: &mut Session,
    id: u64,
    parameters: Vec<Param>,
    grant: &Grant,
) {
    let request_id = RequestId(0);
    let change = DiscoveryEvent::DiscoveryUpdated {
        request_id,
        update: RequestUpdateMessage {
            request_id: RequestId(id),
            parameters,
        },
    };
    router.discovery(key(viewer, id), change, grant.clone());
    assert!(
        matches!(next(viewer),Action::Discovery(RequestId(0),Some(update)) if update==RequestId(id))
    );
}

fn publish(
    router: &mut Router,
    publisher: &mut Session,
    id: u64,
    track: &FullTrackName,
    grant: &Grant,
) -> Key {
    let source = key(publisher, id);
    let request = PublishRequest {
        request_id: source.id,
        track: track.clone(),
        track_alias: TrackAlias(id),
        parameters: vec![Param::LargestObject(Location::ZERO)],
        track_properties: vec![
            RawKeyValuePair::even(
                TrackPropertySummary::DEFAULT_PUBLISHER_GROUP_ORDER,
                GroupOrder::Descending as u64,
            )
            .unwrap(),
        ],
    };
    router.publish(source, request, grant.clone());
    assert!(matches!(next(publisher), Action::Publish(sent,..) if sent==source.id));
    source
}

#[tokio::test(start_paused = true)]
async fn namespaces_use_exact_binary_fields_last_withdrawal_and_individual_expiry() {
    let (mut router, mut viewer, publisher, grant) = fixture().await;
    let second = router.register(peer());
    let (first, last) = (key(&publisher, 0), key(&second, 0));
    let visible = namespace(b"kept");
    let short = namespace(b"short");
    let partial = TrackNamespace(vec![Bytes::from_static(b"\xff/more")]);
    for (owner, name) in [
        (first, visible.clone()),
        (last, visible.clone()),
        (key(&publisher, 2), short.clone()),
        (key(&publisher, 4), namespace(b"hidden")),
        (key(&viewer, 6), namespace(b"own")),
        (key(&publisher, 8), partial.clone()),
    ] {
        router.namespaces.insert(
            owner,
            Publication {
                namespace: name,
                grant: grant.clone(),
            },
        );
    }
    let watch = key(&viewer, 0);
    router.discovery(watch, discovery(watch.id, false, vec![]), grant.clone());
    assert!(matches!(
        next(&mut viewer),
        Action::Discovery(RequestId(0), None)
    ));
    let until = Deadline::now() + Duration::from_secs(1);
    for (expected, expiry) in [(&visible, None), (&short, Some(until))] {
        let announcement = viewer.actions.try_recv().unwrap();
        assert_eq!(announcement.expiry, expiry);
        assert!(
            matches!(announcement.value, Action::Announce(RequestId(0), name, true) if name == *expected)
        );
    }
    quiet(&mut viewer);
    assert_eq!(
        router.watches[&watch].deadline(),
        Some(Deadline::now() + Duration::from_secs(1))
    );
    time::advance(Duration::from_millis(800)).await;
    router.refresh_discovery();
    quiet(&mut viewer);
    time::advance(Duration::from_millis(200)).await;
    router.expire(Deadline::now());
    assert!(matches!(next(&mut viewer),Action::Announce(_,name,false) if name==short));
    assert_eq!(router.watches[&watch].deadline(), None);
    router.refresh_discovery();
    quiet(&mut viewer);
    // The first change implicitly withdraws the old visible name. The
    // second changes to a broader prefix and keeps the intersection.
    update(
        &mut router,
        &mut viewer,
        2,
        vec![Param::TrackNamespacePrefix(partial.clone())],
        &grant,
    );
    assert!(matches!(next(&mut viewer),Action::Announce(_,name,true) if name==partial));
    update(
        &mut router,
        &mut viewer,
        4,
        vec![Param::TrackNamespacePrefix(TrackNamespace(vec![]))],
        &grant,
    );
    assert!(matches!(next(&mut viewer),Action::Announce(_,name,true) if name==visible));
    router.retire(first, Done::GoingAway);
    quiet(&mut viewer);
    router.retire(last, Done::GoingAway);
    assert!(matches!(next(&mut viewer),Action::Announce(_,name,false) if name==visible));
    quiet(&mut viewer);
    assert!(router.opening.is_empty());
}

#[tokio::test(start_paused = true)]
async fn track_offers_wait_for_confirmation_obey_policy_and_only_repeat_on_republication() {
    let (mut router, mut viewer, mut publisher, grant) = fixture().await;
    let watch = key(&viewer, 0);
    let fill = Param::FillParameters(vec![Param::LocationFilter(LocationFilter::NextObject)]);
    let parameters = vec![
        Param::AuthorizationToken(AuthToken::UseValue {
            token_type: 1,
            token_value: Bytes::from_static(b"private"),
        }),
        Param::IncludeProperties(false),
        fill.clone(),
        Param::SubscriberPriority(SubscriberPriority(3)),
    ];
    router.discovery(watch, discovery(watch.id, true, parameters), grant.clone());
    assert!(matches!(
        next(&mut viewer),
        Action::Discovery(RequestId(0), None)
    ));
    for (id, name) in [
        (0, FullTrackName::new(namespace(b"hidden"), b"secret")),
        (2, FullTrackName::new(namespace(b"public"), b"no-fill")),
    ] {
        let source = publish(&mut router, &mut publisher, id, &name, &grant);
        router.confirmed(source);
    }
    let real = FullTrackName::new(namespace(b"short"), b"\xfe\0");
    let source = publish(&mut router, &mut publisher, 4, &real, &grant);
    quiet(&mut viewer);
    router.confirmed(source);
    let offer = viewer.actions.try_recv().unwrap();
    assert_eq!(offer.expiry, Some(Deadline::now() + Duration::from_secs(1)));
    let Action::Start(ticket, Start::Offer(name, params, properties)) = offer.value else {
        panic!("expected offer")
    };
    assert_eq!(name, real);
    assert!(properties.is_empty());
    assert!(params.contains(&fill));
    assert!(params.contains(&Param::SubscribeTracksId(watch.id)));
    assert!(params.contains(&Param::LargestObject(Location::ZERO)));
    assert!(params.contains(&Param::SubscriberPriority(SubscriberPriority(3))));
    assert!(params.contains(&Param::GroupOrder(GroupOrder::Descending)));
    assert!(!params.iter().any(|p| matches!(
        p,
        Param::AuthorizationToken(_) | Param::IncludeProperties(_)
    )));
    let Purpose::Offer { reader, .. } = &router.opening[&ticket].purpose else {
        unreachable!()
    };
    assert_eq!(
        reader.grant.expires_at,
        Some(Deadline::now() + Duration::from_secs(1))
    );
    let pending = key(&viewer, 1);
    router.started(viewer.id, ticket, Some(pending.id));
    router.retire(pending, Done::GoingAway);
    router.refresh_discovery();
    quiet(&mut viewer);
    // A rejected offer stays consumed when the prefix changes away and back.
    for (id, prefix) in [(2, namespace(b"elsewhere")), (4, real.namespace.clone())] {
        update(
            &mut router,
            &mut viewer,
            id,
            vec![Param::TrackNamespacePrefix(prefix)],
            &grant,
        );
        quiet(&mut viewer);
    }
    router.retire(source, Done::TrackEnded);
    let fresh = publish(&mut router, &mut publisher, 6, &real, &grant);
    router.confirmed(fresh);
    let Action::Start(ticket, Start::Offer(name, ..)) = next(&mut viewer) else {
        panic!("expected new generation")
    };
    assert_eq!(name, real);
    let active = key(&viewer, 3);
    router.started(viewer.id, ticket, Some(active.id));
    router.offer_accepted(active);
    router.remove_watch(watch);
    assert!(router.readers[&active].established());
    assert_eq!(router.readers[&active].watch, None);
    quiet(&mut viewer);
    time::advance(Duration::from_secs(1)).await;
    router.expire(Deadline::now());
    assert!(matches!(next(&mut viewer),Action::Done(id,Done::ExpiredAuthToken) if id==active.id));
}

#[tokio::test]
async fn removal_revokes_pending_children_and_late_callbacks_but_never_reflects_a_publish() {
    let (mut router, mut viewer, mut publisher, grant) = fixture().await;
    let watch = key(&viewer, 0);
    let name = FullTrackName::new(namespace(b"own"), b"own");
    let source = publish(&mut router, &mut viewer, 2, &name, &grant);
    router.confirmed(source);
    router.discovery(watch, discovery(watch.id, true, vec![]), grant.clone());
    assert!(matches!(next(&mut viewer), Action::Discovery(_, None)));
    quiet(&mut viewer);
    let mut tickets = Vec::new();
    for id in [0, 2] {
        let track = FullTrackName::new(namespace(b"public"), [id]);
        let source = publish(&mut router, &mut publisher, u64::from(id), &track, &grant);
        router.confirmed(source);
        let Action::Start(ticket, Start::Offer(..)) = next(&mut viewer) else {
            panic!("expected offer")
        };
        tickets.push(ticket);
    }
    router.started(viewer.id, tickets[0], Some(RequestId(1)));
    router.remove_watch(watch);
    assert!(router.opening.is_empty());
    assert!(router.readers.is_empty());
    assert!(matches!(
        next(&mut viewer),
        Action::Cancel(RequestId(1), Reset::Cancelled)
    ));
    router.started(viewer.id, tickets[1], Some(RequestId(3)));
    assert!(matches!(
        next(&mut viewer),
        Action::Cancel(RequestId(3), Reset::Cancelled)
    ));
    quiet(&mut viewer);
}

#[tokio::test]
async fn waiting_subscribe_consumes_the_matching_arrival_once() {
    let (mut router, mut viewer, mut publisher, grant) = fixture().await;
    let watch = key(&viewer, 0);
    router.discovery(watch, discovery(watch.id, true, vec![]), grant.clone());
    assert!(matches!(next(&mut viewer), Action::Discovery(_, None)));
    let track = FullTrackName::new(namespace(b"waiting"), b"track");
    let request = key(&viewer, 2);
    router.subscribe(
        request,
        SubscribeRequest {
            request_id: request.id,
            track: track.clone(),
            parameters: vec![Param::RendezvousTimeout(Duration::from_secs(1))],
        },
        grant.clone(),
    );
    quiet(&mut viewer);
    let source = publish(&mut router, &mut publisher, 0, &track, &grant);
    router.confirmed(source);
    assert!(
        matches!(next(&mut viewer),Action::Subscribe(id,name,..) if id==request.id && name==track)
    );
    assert!(router.readers[&request].established());
    router.refresh_discovery();
    quiet(&mut viewer);
    router.retire(request, Done::GoingAway);
    router.refresh_discovery();
    quiet(&mut viewer);
    assert!(router.opening.is_empty());
}

#[tokio::test]
async fn excessive_namespace_snapshot_is_rejected_before_any_name_is_disclosed() {
    let (mut router, mut viewer, publisher, grant) = fixture().await;
    let second = router.register(peer());
    for index in 0..=MAX_NAMES {
        let mut name = namespace(b"batch");
        name.0.push(Bytes::copy_from_slice(&index.to_be_bytes()));
        let owner = if index == MAX_NAMES {
            key(&second, 0)
        } else {
            key(&publisher, 2 * index as u64)
        };
        router.namespaces.insert(
            owner,
            Publication {
                namespace: name,
                grant: grant.clone(),
            },
        );
    }
    let watch = key(&viewer, 0);
    router.discovery(watch, discovery(watch.id, false, vec![]), grant);
    assert!(matches!(
        next(&mut viewer),
        Action::Reject(_, None, Code::NamespaceTooLarge, _)
    ));
    quiet(&mut viewer);
    assert!(!router.watches.contains_key(&watch));
}

#[tokio::test]
async fn skip_is_authorized_once_per_generation_even_after_credit_returns() {
    let (mut router, mut viewer, mut publisher, grant) = fixture().await;
    let mut second = router.register(peer());
    let watch = key(&viewer, 0);
    router.discovery(watch, discovery(watch.id, true, vec![]), grant.clone());
    assert!(matches!(next(&mut viewer), Action::Discovery(_, None)));
    let mut first = None;
    for n in 0..MAX_REQUESTS {
        let track = FullTrackName::new(namespace(b"public"), n.to_be_bytes());
        let source = publish(&mut router, &mut publisher, 2 * n as u64, &track, &grant);
        router.confirmed(source);
        let Action::Start(ticket, Start::Offer(..)) = next(&mut viewer) else {
            panic!("expected offer")
        };
        first.get_or_insert(ticket);
    }
    let track = FullTrackName::new(namespace(b"public"), b"skipped");
    let source = publish(&mut router, &mut second, 0, &track, &grant);
    router.confirmed(source);
    assert!(matches!(next(&mut viewer),Action::Skipped(id,name) if id==watch.id && name==track));
    // An unconfirmed offer has reserved a reader slot. A racing SUBSCRIBE
    // cannot acquire it, even before the engine hands back the request ID.
    let request = key(&viewer, 2);
    router.subscribe(
        request,
        SubscribeRequest {
            request_id: request.id,
            track,
            parameters: vec![],
        },
        grant,
    );
    assert!(matches!(
        next(&mut viewer),
        Action::Reject(id, None, Code::ExcessiveLoad, _) if id == request.id
    ));
    assert!(router.reader_capacity(second.id));
    router.started(viewer.id, first.unwrap(), Some(RequestId(1)));
    assert!(!router.reader_capacity(viewer.id));
    router.retire(key(&viewer, 1), Done::GoingAway);
    assert!(router.reader_capacity(viewer.id));
    router.refresh_discovery();
    quiet(&mut viewer);
}

#[tokio::test]
async fn a_paused_direct_publish_reaches_authorized_track_discovery_in_both_orders() {
    use moq_formats::primitives::{GroupId, ObjectId};
    let current = Location {
        group: GroupId(9),
        object: ObjectId(7),
    };
    for (watch_first, largest) in [(true, Some(current)), (false, None)] {
        let (mut router, mut viewer, mut publisher, grant) = fixture().await;
        let watch = key(&viewer, 0);
        let subscribe = |router: &mut Router, viewer: &mut Session| {
            router.discovery(watch, discovery(watch.id, true, vec![]), grant.clone());
            assert!(matches!(next(viewer), Action::Discovery(_, None)));
        };
        if watch_first {
            subscribe(&mut router, &mut viewer);
        }
        let allowed = FullTrackName::new(namespace(b"public"), b"video");
        for (id, track) in [
            (0, FullTrackName::new(namespace(b"hidden"), b"denied")),
            (
                2,
                FullTrackName::new(
                    TrackNamespace(vec![Bytes::from_static(b"elsewhere")]),
                    b"other",
                ),
            ),
            (4, allowed.clone()),
        ] {
            let source = key(&publisher, id);
            router.publish(
                source,
                PublishRequest {
                    request_id: source.id,
                    track,
                    track_alias: TrackAlias(id),
                    parameters: [Param::Paused(true)]
                        .into_iter()
                        .chain(largest.map(|_| Param::LargestObject(Location::ZERO)))
                        .collect(),
                    track_properties: vec![],
                },
                grant.clone(),
            );
            assert!(matches!(next(&mut publisher), Action::Publish(..)));
            router.confirmed(source);
            if id != 4 || !watch_first {
                quiet(&mut publisher);
            }
        }
        if !watch_first {
            subscribe(&mut router, &mut viewer);
        }
        assert!(matches!(
            next(&mut publisher),
            Action::UpstreamUpdate(RequestId(4), delivery::UpstreamUpdate::Resume(None))
        ));
        let source = key(&publisher, 4);
        router.update_started(source, RequestId(1));
        router.refresh_discovery();
        quiet(&mut viewer);
        quiet(&mut publisher);
        router.update_accepted(source, RequestId(1), largest);
        let Action::Start(ticket, Start::Offer(track, params, _)) = next(&mut viewer) else {
            panic!("an authorized watcher must receive the paused track")
        };
        assert_eq!(track, allowed);
        let positions: Vec<_> = params
            .iter()
            .filter_map(|p| match p {
                Param::LargestObject(at) => Some(*at),
                _ => None,
            })
            .collect();
        assert_eq!(positions, largest.as_slice());
        assert!(params.contains(&Param::SubscribeTracksId(watch.id)));
        quiet(&mut viewer);
        quiet(&mut publisher);
        let reader = key(&viewer, 1);
        router.started(viewer.id, ticket, Some(reader.id));
        quiet(&mut publisher);
        router.offer_accepted(reader);
        router.refresh_discovery();
        quiet(&mut publisher);
        quiet(&mut viewer);
    }
}

#[tokio::test]
async fn withdrawing_during_discovery_resume_cannot_revive_an_offer_from_a_late_ack() {
    for cancel_publisher in [true, false] {
        let (mut router, mut viewer, mut publisher, grant) = fixture().await;
        let watch = key(&viewer, 0);
        let source = key(&publisher, 0);
        let track = FullTrackName::new(namespace(b"public"), b"video");
        router.discovery(watch, discovery(watch.id, true, vec![]), grant.clone());
        assert!(matches!(next(&mut viewer), Action::Discovery(_, None)));
        router.publish(
            source,
            PublishRequest {
                request_id: source.id,
                track: track.clone(),
                track_alias: TrackAlias(1),
                parameters: vec![Param::Paused(true)],
                track_properties: vec![],
            },
            grant,
        );
        assert!(matches!(next(&mut publisher), Action::Publish(..)));
        router.confirmed(source);
        assert!(matches!(next(&mut publisher), Action::UpstreamUpdate(..)));
        router.update_started(source, RequestId(1));
        router.retire(
            if cancel_publisher { source } else { watch },
            Done::GoingAway,
        );
        router.update_accepted(source, RequestId(1), Some(Location::ZERO));
        router.refresh_discovery();
        assert!(router.opening.is_empty() && router.readers.is_empty());
        assert_eq!(router.sources.contains_key(&source), !cancel_publisher);
        assert_eq!(router.tracks.contains_key(&track), !cancel_publisher);
        quiet(&mut viewer);
        quiet(&mut publisher);
    }
}
