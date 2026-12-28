//! Loopback peers exercise both listeners and real QUIC stream lifetimes.
use super::*;
use crate::server::MoqServer;
use moq_formats::{
    primitives::SubgroupId,
    transport::{
        data_streams::{FetchRangeKind, ObjectStatus},
        error_codes::{PublishDoneCode, RequestErrorCode},
        kvp::RawKeyValuePair,
        params::MessageParameter,
    },
};
use moq_proto::moqt_engine::{
    DiscoveryEvent, ForwardedObject, MoqtSessionEvent as Event, ObjectDelivery, ObjectEvent,
    ObjectMode,
};
use server_utils::auth::AdmissionService;
use stream_center::stream_center::StreamCenter;
use tokio::{net::UdpSocket, sync::mpsc, task::JoinSet, time};

#[path = "../../../utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

fn track() -> FullTrackName {
    FullTrackName::new(
        TrackNamespace::new(vec![
            Bytes::from_static(b"\x00\xff"),
            Bytes::from_static(b"a/b"),
        ])
        .unwrap(),
        b"\xfe\x00track",
    )
}

fn properties() -> Vec<RawKeyValuePair> {
    vec![RawKeyValuePair::odd(0x79, Bytes::from_static(b"\x00\xfftrack")).unwrap()]
}

const SUBGROUP: SubgroupId = SubgroupId(71);

fn sample(index: u64) -> ForwardedObject {
    ForwardedObject {
        location: Location {
            group: GroupId(9),
            object: ObjectId(index),
        },
        delivery: ObjectDelivery::Subgroup {
            id: SUBGROUP,
            first_object: index == 0,
            end_of_group_on_fin: true,
        },
        publisher_priority: PublisherPriority(77),
        status: ObjectStatus::Normal,
        // Non-minimum vi64 widths, zero LOC timescale and repeated private KVPs.
        raw_properties: Bytes::from_static(b"\x80\x08\x80\x00\x71\x03\xff\x00k\x00\x01y"),
        payload: Bytes::from(vec![0, 255, index as u8]),
    }
}

enum Command {
    Publish,
    Subscribe(Option<Location>),
    SubscribeTracks,
    AcceptOffer(RequestId, TrackAlias),
    Fetch(Location, Vec<MessageParameter>),
    Reply(RequestId, ForwardedObject),
    Forward(TrackAlias, ForwardedObject),
    Cancel(RequestId),
    Status,
    Finish(RequestId),
}

fn exact(at: Location) -> LocationFilter {
    LocationFilter::AbsoluteRange { start: at, end: at }
}

impl Command {
    fn apply(self, engine: &mut MoqtSessionEngine) {
        match self {
            Self::Publish => {
                engine.send_publish(track(), vec![], properties()).unwrap();
            }
            Self::Subscribe(fill) => {
                let (filter, extra) = match fill {
                    Some(at) => (
                        LocationFilter::NextObject,
                        vec![MessageParameter::FillParameters(vec![
                            MessageParameter::LocationFilter(exact(at)),
                        ])],
                    ),
                    None => (LocationFilter::None, vec![]),
                };
                engine
                    .send_subscribe(track(), SubscriberPriority::default(), None, filter, extra)
                    .unwrap();
            }
            Self::SubscribeTracks => {
                engine
                    .send_subscribe_tracks(
                        track().namespace,
                        vec![MessageParameter::LocationFilter(LocationFilter::NextObject)],
                    )
                    .unwrap();
            }
            Self::AcceptOffer(id, alias) => {
                assert!(
                    !engine.has_unsettled_pull_streams(),
                    "media arrived before PUBLISH_OK"
                );
                engine.accept_publish(id, track(), alias);
            }
            Self::Fetch(at, params) => {
                engine
                    .send_fetch(
                        track(),
                        exact(at),
                        SubscriberPriority::default(),
                        GroupOrder::Ascending,
                        params,
                    )
                    .unwrap();
            }
            Self::Reply(id, object) => {
                let record = FetchObjectRecord::Object {
                    group_id: object.location.group,
                    object_id: object.location.object,
                    subgroup_id: Some(SUBGROUP),
                    publisher_priority: object.publisher_priority,
                    properties: vec![],
                    payload: object.payload,
                };
                assert!(engine.accept_object_fetch(
                    id,
                    GroupOrder::Ascending,
                    None,
                    properties(),
                    &[(record, object.raw_properties)],
                    Default::default()
                ));
            }
            Self::Forward(alias, sample) => assert!(
                engine
                    .forward_object(
                        alias,
                        &sample,
                        SubscriberPriority::default(),
                        GroupOrder::Ascending,
                        Default::default()
                    )
                    .unwrap()
            ),
            Self::Cancel(id) => engine.cancel_request(id),
            Self::Status => {
                engine.send_track_status(track(), vec![]).unwrap();
            }
            Self::Finish(id) => engine.finish_subscription(id, PublishDoneCode::TrackEnded),
        }
    }
}

// A peer continues to acknowledge data and FINs while the test waits for a
// different connection. Dropping the owner on panic aborts its driver.
struct Peer {
    commands: mpsc::Sender<Command>,
    events: mpsc::Receiver<Event>,
    owner: JoinSet<()>,
}

impl Peer {
    async fn connect(server: SocketAddr, hashes: &[String], alpn: &'static [u8]) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.connect(server).await.unwrap();
        let local_ip = socket.local_addr().unwrap().ip();
        let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, true);
        let cfg = build_quic_client_config(
            &[alpn.to_vec()],
            MoqCertVerification::PinnedSha256Hex(hashes.to_vec()),
            Duration::from_secs(15),
            None,
        )
        .unwrap();
        let now = Instant::now();
        let (handle, connection) = endpoint.connect(now, cfg, server, "localhost").unwrap();
        let mut driver = QuicMoqConnectionDriver::new_client(
            now,
            connection,
            format!("localhost:{}", server.port()),
            "/moq/live/objects",
            None,
            false,
            MoqtEngineConfig {
                object_mode: ObjectMode::Opaque,
                ..Default::default()
            },
        );
        let (commands, mut requests) = mpsc::channel::<Command>(8);
        let (send, events) = mpsc::channel(32);
        let mut owner = JoinSet::new();
        owner.spawn(async move {
            let mut packet = vec![0; 65536];
            let mut out = Vec::with_capacity(packet.len());
            loop {
                let now = Instant::now();
                let poll = driver.drive(now);
                assert_eq!(poll.close_reason, None, "peer failed: {:?}", poll.failure);
                for event in poll.endpoint_events {
                    if let Some(response) = endpoint.handle_event(handle, event) {
                        driver.handle_connection_event(now, response);
                    }
                }
                for event in poll.moqt_events {
                    if matches!(event, Event::SetupCompleted { .. }) {
                        let expected = if alpn == ALPN_H3 {
                            MoqUnderlayKind::WebTransport
                        } else {
                            MoqUnderlayKind::RawQuic
                        };
                        assert_eq!(driver.underlay_kind(), Some(expected));
                    }
                    send.try_send(event).unwrap();
                }
                while let Some(tx) = driver.poll_transmit(now, 1, &mut out) {
                    assert_eq!(socket.send(&out[..tx.size]).await.unwrap(), tx.size);
                }
                let deadline = driver.next_timeout();
                tokio::select! {
                    command = requests.recv() => {
                        let Some(command) = command else {
                            let now = Instant::now();
                            driver.close(now, 0, "test complete");
                            while let Some(tx) = driver.poll_transmit(now, 1, &mut out) {
                                assert_eq!(socket.send(&out[..tx.size]).await.unwrap(), tx.size);
                            }
                            return;
                        };
                        command.apply(driver.moqt_mut().unwrap());
                    }
                    received = socket.recv(&mut packet) => {
                        let now = Instant::now();
                        out.clear();
                        let bytes = BytesMut::from(&packet[..received.unwrap()]);
                        match endpoint.handle(now, server, Some(local_ip), None, bytes, &mut out) {
                            Some(DatagramEvent::ConnectionEvent(id, event)) => {
                                assert_eq!(id, handle);
                                driver.handle_connection_event(now, event);
                            }
                            Some(DatagramEvent::Response(tx)) => {
                                assert_eq!(socket.send(&out[..tx.size]).await.unwrap(), tx.size);
                            }
                            Some(DatagramEvent::NewConnection(_)) => panic!("unexpected connection"),
                            None => {}
                        }
                    }
                    () = async {
                        match deadline {
                            Some(at) => time::sleep_until(at.into()).await,
                            None => std::future::pending().await,
                        }
                    } => driver.handle_timeout(Instant::now()),
                }
            }
        });
        let mut peer = Self {
            commands,
            events,
            owner,
        };
        assert_eq!(
            peer.next().await,
            Event::SetupCompleted {
                version: MoqtVersion::Draft23
            }
        );
        peer
    }

    fn send(&self, command: Command) {
        self.commands.try_send(command).unwrap();
    }

    async fn next(&mut self) -> Event {
        self.events
            .recv()
            .await
            .expect("peer stopped before the requested event")
    }

    async fn subscribe(&mut self) -> RequestId {
        self.send(Command::Subscribe(None));
        let event = self.next().await;
        let Event::ServerSubscribeAccepted {
            request_id,
            track: name,
            track_properties,
            largest_object,
            ..
        } = event
        else {
            panic!("expected SUBSCRIBE_OK, got {event:?}")
        };
        assert_eq!(name, track());
        assert_eq!(track_properties, properties());
        assert_eq!(largest_object, None);
        request_id
    }

    async fn expect_live(&mut self, id: RequestId, expected: &ForwardedObject) {
        let event = self.next().await;
        assert!(
            matches!(&event, Event::Object {
            request_id, event: ObjectEvent::Live { object, .. },
        } if *request_id == id && object == expected),
            "unexpected live delivery: {event:?}"
        );
    }

    /// An OK may follow data FIN. An object and its FIN must share the same
    /// request as that OK, including an initial subscription's fill.
    async fn expect_history(
        &mut self,
        expected: &ForwardedObject,
        largest: Option<Location>,
        fill: bool,
    ) -> RequestId {
        let mut accepted = None;
        let mut fetched = None;
        let mut finished = None;
        for _ in 0..3 {
            match self.next().await {
                Event::ServerSubscribeAccepted {
                    request_id,
                    track: name,
                    largest_object,
                    track_properties,
                    ..
                } if fill => {
                    assert_eq!(name, track());
                    assert_eq!(largest_object, largest);
                    assert_eq!(track_properties, properties());
                    accepted = Some(request_id);
                }
                Event::FetchAccepted {
                    request_id,
                    group_order,
                    largest_object,
                    track_properties,
                } if !fill => {
                    assert_eq!(group_order, GroupOrder::Ascending);
                    assert_eq!(largest_object, largest);
                    assert_eq!(track_properties, properties());
                    accepted = Some(request_id);
                }
                Event::Object {
                    request_id,
                    event:
                        ObjectEvent::Fetched {
                            record:
                                FetchObjectRecord::Object {
                                    group_id,
                                    object_id,
                                    subgroup_id,
                                    publisher_priority,
                                    payload,
                                    ..
                                },
                            raw_properties,
                            ..
                        },
                } => {
                    assert_eq!(group_id, expected.location.group);
                    assert_eq!(object_id, expected.location.object);
                    assert_eq!(subgroup_id, Some(SUBGROUP));
                    assert_eq!(publisher_priority, expected.publisher_priority);
                    assert_eq!(payload, expected.payload);
                    assert_eq!(raw_properties, expected.raw_properties);
                    fetched = Some(request_id);
                }
                Event::FetchStreamFinished { request_id } => {
                    assert_eq!(fetched, Some(request_id));
                    finished = Some(request_id);
                }
                event => panic!("unexpected historical delivery: {event:?}"),
            }
        }
        assert_eq!(accepted, fetched);
        assert_eq!(accepted, finished);
        accepted.unwrap()
    }

    async fn expect_timeout(&mut self, at: Location) {
        self.send(Command::Fetch(
            at,
            vec![
                MessageParameter::FillTimeout(Duration::ZERO),
                MessageParameter::IncludeProperties(false),
            ],
        ));
        let mut accepted = None;
        let mut gap = None;
        let mut finished = None;
        for _ in 0..3 {
            match self.next().await {
                Event::FetchAccepted {
                    request_id,
                    largest_object: None,
                    track_properties,
                    ..
                } if track_properties.is_empty() => accepted = Some(request_id),
                Event::Object {
                    request_id,
                    event:
                        ObjectEvent::Fetched {
                            record:
                                FetchObjectRecord::EndOfRange {
                                    kind: FetchRangeKind::TimedOut,
                                    end,
                                },
                            raw_properties,
                            ..
                        },
                } if end == at && raw_properties.is_empty() => gap = Some(request_id),
                Event::FetchStreamFinished { request_id } if gap == Some(request_id) => {
                    finished = Some(request_id);
                }
                event => panic!("expected a timed-out gap: {event:?}"),
            }
        }
        assert!(accepted.is_some() && accepted == gap && accepted == finished);
    }

    async fn expect_done(&mut self, id: RequestId, last: Location, streams: u64) {
        assert!(matches!(
            self.next().await,
            Event::Object {
                request_id,
                event: ObjectEvent::SubgroupEnded {
                    group,
                    subgroup: SUBGROUP,
                    last: object,
                    reset: None,
                    end_of_group_on_fin: true,
                    ..
                },
            } if request_id == id && group == last.group && object == last.object
        ));
        assert_eq!(
            self.next().await,
            Event::PublishDone {
                request_id: id,
                status_code: PublishDoneCode::TrackEnded,
                stream_count: streams,
            }
        );
    }

    async fn close(mut self) {
        drop(self.commands);
        self.owner.join_next().await.unwrap().unwrap();
        assert!(self.events.try_recv().is_err(), "unexpected late event");
    }
}

struct Relay {
    tasks: ServiceTasks,
    media: SocketAddr,
    objects: SocketAddr,
    hashes: Vec<String>,
}

impl Relay {
    async fn start() -> Self {
        let center = StreamCenter::new();
        let handle = center.handle();
        let mut tasks = ServiceTasks::new(center);
        let config = MoqServerConfig {
            address: "127.0.0.1".parse().unwrap(),
            port: 0,
            object_relay_port: Some(0),
            ..Default::default()
        };
        let server = MoqServer::new(
            config.clone(),
            handle,
            AdmissionService::local_development(),
        )
        .prepare(tasks.cancellation())
        .await
        .unwrap();
        let media = SocketAddr::new(config.address, server.bound_port());
        let objects = SocketAddr::new(config.address, server.object_relay_port().unwrap());
        assert_ne!(media, objects);
        assert_ne!(objects.port(), 0);
        let hashes = server.cert_hashes_handle().current_sha256_hashes();
        tasks.start(|stop| server.run_until(stop));
        Self {
            tasks,
            media,
            objects,
            hashes,
        }
    }

    async fn peer(&self, alpn: &'static [u8]) -> Peer {
        Peer::connect(self.objects, &self.hashes, alpn).await
    }

    async fn publish(&self, alpn: &'static [u8]) -> (Peer, RequestId, TrackAlias) {
        let mut publisher = self.peer(alpn).await;
        publisher.send(Command::Publish);
        let event = publisher.next().await;
        let Event::PublishAccepted {
            request_id,
            track: name,
            track_alias,
        } = event
        else {
            panic!("expected PUBLISH_OK, got {event:?}")
        };
        assert_eq!(name, track());
        (publisher, request_id, track_alias)
    }

    async fn shutdown(self) {
        self.tasks.shutdown().await;
        for addr in [self.media, self.objects] {
            UdpSocket::bind(addr).await.unwrap();
        }
    }
}

#[tokio::test]
async fn relay_listener_is_disabled_by_default() {
    let center = StreamCenter::new();
    let server = MoqServer::new(
        MoqServerConfig {
            address: "127.0.0.1".parse().unwrap(),
            port: 0,
            ..Default::default()
        },
        center.handle(),
        AdmissionService::local_development(),
    )
    .prepare(&tokio_util::sync::CancellationToken::new())
    .await
    .unwrap();
    assert_eq!(server.object_relay_port(), None);
}

#[tokio::test]
async fn binary_tracks_fan_out_across_raw_quic_and_webtransport_on_the_opt_in_port() {
    time::timeout(Duration::from_secs(15), exercise_fanout())
        .await
        .expect("loopback relay stalled");
}

async fn exercise_fanout() {
    let relay = Relay::start().await;
    let mut media_peer = Peer::connect(relay.media, &relay.hashes, ALPN_MOQT).await;
    media_peer.send(Command::Publish);
    assert!(matches!(
        media_peer.next().await,
        Event::RequestRejected {
            error_code: RequestErrorCode::DoesNotExist,
            ..
        }
    ));
    media_peer.close().await;

    let (publisher, publication, track_alias) = relay.publish(ALPN_MOQT).await;
    let (mut raw, mut wt) = tokio::join!(relay.peer(ALPN_MOQT), relay.peer(ALPN_H3));
    let (raw_id, wt_id) = tokio::join!(raw.subscribe(), wt.subscribe());
    let first = sample(0);
    publisher.send(Command::Forward(track_alias, first.clone()));
    tokio::join!(
        raw.expect_live(raw_id, &first),
        wt.expect_live(wt_id, &first)
    );

    raw.send(Command::Cancel(raw_id));
    raw.send(Command::Status);
    let status = raw.next().await;
    assert!(
        matches!(&status, Event::TrackStatusReceived { largest_object, track_properties, .. }
        if *largest_object == Some(first.location) && *track_properties == properties()),
        "expected track status after cancellation: {status:?}"
    );

    let last = sample(1);
    publisher.send(Command::Forward(track_alias, last.clone()));
    wt.expect_live(wt_id, &last).await;
    publisher.send(Command::Finish(publication));
    wt.expect_done(wt_id, last.location, 1).await;
    tokio::join!(publisher.close(), raw.close(), wt.close());
    relay.shutdown().await;
}

#[tokio::test]
async fn publisher_can_subscribe_to_its_own_track_on_both_underlays() {
    for alpn in [ALPN_MOQT, ALPN_H3] {
        time::timeout(Duration::from_secs(15), exercise_self_subscription(alpn))
            .await
            .expect("loopback self-subscription stalled");
    }
}

async fn exercise_self_subscription(alpn: &'static [u8]) {
    let relay = Relay::start().await;
    let (mut peer, publication, alias) = relay.publish(alpn).await;
    let live = peer.subscribe().await;
    assert_ne!(publication, live);
    let first = sample(0);
    peer.send(Command::Forward(alias, first.clone()));
    peer.expect_live(live, &first).await;

    // The returned object proves the relay has processed this publication.
    // Only the reader is cancelled. A reflected FETCH would surface as an
    // unexpected request on this same peer while we wait for the cached fill.
    peer.send(Command::Cancel(live));
    peer.send(Command::Subscribe(Some(first.location)));
    let filled = peer
        .expect_history(&first, Some(first.location), true)
        .await;
    assert_ne!(filled, live);
    assert_ne!(filled, publication);

    let last = sample(1);
    peer.send(Command::Forward(alias, last.clone()));
    peer.expect_live(filled, &last).await;
    peer.send(Command::Finish(publication));
    peer.expect_done(filled, last.location, 2).await;
    peer.close().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn discovery_preserves_live_objects_while_publish_ok_is_pending() {
    for alpn in [ALPN_MOQT, ALPN_H3] {
        time::timeout(Duration::from_secs(15), exercise_pending_offer(alpn))
            .await
            .expect("loopback discovery handoff stalled");
    }
}

async fn exercise_pending_offer(alpn: &'static [u8]) {
    let relay = Relay::start().await;
    let (publisher, publication, alias) = relay.publish(ALPN_MOQT).await;
    let (mut live, mut viewer) = tokio::join!(relay.peer(ALPN_MOQT), relay.peer(alpn));
    let live_id = live.subscribe().await;
    let first = sample(0);
    publisher.send(Command::Forward(alias, first.clone()));
    live.expect_live(live_id, &first).await;

    viewer.send(Command::SubscribeTracks);
    // The parent response and the derived PUBLISH use different QUIC streams.
    let (mut parent, mut offer) = (None, None);
    for _ in 0..2 {
        match viewer.next().await {
            Event::Discovery(DiscoveryEvent::DiscoveryAccepted { request_id }) => {
                parent = Some(request_id)
            }
            Event::PublishRequested { request, .. } => offer = Some(request),
            event => panic!("unexpected discovery event: {event:?}"),
        }
    }
    let offer = offer.expect("missing derived PUBLISH");
    assert_eq!(offer.track, track());
    assert_eq!(offer.largest_object(), Some(first.location));
    assert!(
        offer
            .parameters
            .contains(&MessageParameter::SubscribeTracksId(parent.unwrap()))
    );

    // Observe the new object on the existing reader, then round-trip STATUS
    // on the offered connection before allowing its PUBLISH_OK.
    let middle = sample(1);
    publisher.send(Command::Forward(alias, middle.clone()));
    live.expect_live(live_id, &middle).await;
    viewer.send(Command::Status);
    let status = viewer.next().await;
    assert!(
        matches!(&status, Event::TrackStatusReceived { largest_object, .. }
        if *largest_object == Some(middle.location)),
        "premature delivery or stale status: {status:?}"
    );
    let id = offer.request_id;
    viewer.send(Command::AcceptOffer(id, offer.track_alias));
    viewer.expect_live(id, &middle).await;

    let last = sample(2);
    publisher.send(Command::Forward(alias, last.clone()));
    tokio::join!(
        live.expect_live(live_id, &last),
        viewer.expect_live(id, &last)
    );
    publisher.send(Command::Finish(publication));
    tokio::join!(
        live.expect_done(live_id, last.location, 1),
        viewer.expect_done(id, last.location, 1),
    );
    tokio::join!(publisher.close(), live.close(), viewer.close());
    relay.shutdown().await;
}

#[tokio::test]
async fn cache_serves_exact_fetch_and_fill_and_a_miss_reaches_the_publisher() {
    time::timeout(Duration::from_secs(15), exercise_history())
        .await
        .expect("loopback historical delivery stalled");
}

async fn exercise_history() {
    let relay = Relay::start().await;
    let (mut publisher, publication, alias) = relay.publish(ALPN_MOQT).await;
    let (mut live, mut reader) = tokio::join!(relay.peer(ALPN_MOQT), relay.peer(ALPN_H3));
    let live_id = live.subscribe().await;
    let first = sample(0);
    publisher.send(Command::Forward(alias, first.clone()));
    // An observed delivery proves that the router has processed this object.
    live.expect_live(live_id, &first).await;
    let at = first.location;
    let fill_id = tokio::select! {
        id = async {
            reader.send(Command::Fetch(at, vec![]));
            let fetch_id = reader.expect_history(&first, Some(at), false).await;
            reader.send(Command::Subscribe(Some(at)));
            let fill_id = reader.expect_history(&first, Some(at), true).await;
            assert_ne!(fetch_id, fill_id);
            fill_id
        } => id,
        upstream = publisher.next() => panic!("cache hit contacted publisher: {upstream:?}"),
    };

    let mut earlier = sample(0);
    earlier.location.group = GroupId(8);
    earlier.payload = Bytes::from_static(b"historical");
    tokio::select! {
        () = reader.expect_timeout(earlier.location) => {}
        event = publisher.next() => panic!("zero wait issued an upstream request: {event:?}"),
    }
    // A Timed-Out response conveys no durable evidence for the next FETCH.
    let budget = Duration::from_secs(4);
    reader.send(Command::Fetch(
        earlier.location,
        vec![MessageParameter::FillTimeout(budget)],
    ));
    let request = tokio::select! {
        event = publisher.next() => {
            let Event::FetchRequested { request, .. } = event else {
                panic!("expected upstream FETCH, got {event:?}")
            };
            request
        }
        premature = reader.next() => panic!("unconfirmed cache miss: {premature:?}"),
    };
    assert_eq!(request.track, track());
    assert_eq!(request.filter(), exact(earlier.location));
    assert_eq!(request.group_order(), GroupOrder::Ascending);
    assert!(request.parameters.iter().any(|p| {
        matches!(p, MessageParameter::FillTimeout(wait) if !wait.is_zero() && *wait <= budget)
    }));
    publisher.send(Command::Reply(request.request_id, earlier.clone()));
    let fetch_id = reader.expect_history(&earlier, None, false).await;
    assert_ne!(fetch_id, fill_id);

    let last = sample(1);
    publisher.send(Command::Forward(alias, last.clone()));
    tokio::join!(
        live.expect_live(live_id, &last),
        reader.expect_live(fill_id, &last)
    );
    publisher.send(Command::Finish(publication));
    tokio::join!(
        live.expect_done(live_id, last.location, 1),
        reader.expect_done(fill_id, last.location, 2),
    );
    tokio::join!(publisher.close(), live.close(), reader.close());
    relay.shutdown().await;
}
