//! Sans-I/O fixtures and subgroup lifetime regressions. Each peer owns
//! unidirectional stream 0 for SETUP and the rest for data.
mod control;
mod delivery;
mod discovery;
mod fetch;
mod forwarding;
mod inbound;
mod requests;

use moq_quinn_proto::{Dir, Side};

use moq_adapter::egress::{FetchWindow, MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::primitives::PublisherPriority;
use moq_formats::transport::{
    data_streams::FetchObjectRecord,
    messages::{ControlStreamMessage, SetupMessage},
    params::{LocationFilter, MessageParameter, TrackPropertySummary},
};
use wire_codec::WireDecode;

use super::*;

pub(super) fn track() -> FullTrackName {
    FullTrackName::new(TrackNamespace::from_yams_stream("live", "camera"), "video")
}

fn control_stream(side: Side) -> StreamId {
    StreamId::new(side, Dir::Uni, 0)
}

fn data_stream(side: Side, index: u64) -> StreamId {
    StreamId::new(side, Dir::Uni, index + 1)
}

fn start_client() -> MoqtSessionEngine {
    MoqtSessionEngine::try_new_client(
        Instant::now(),
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        Some("camera.test".into()),
        Some("/live/camera".into()),
        None,
        true,
        Default::default(),
    )
    .unwrap()
}

fn start_server(cfg: MoqtEngineConfig) -> MoqtSessionEngine {
    MoqtSessionEngine::try_new(
        Instant::now(),
        MoqUnderlayKind::RawQuic,
        MoqtVersion::Draft23,
        cfg,
    )
    .unwrap()
}

fn open_control(endpoint: &mut MoqtSessionEngine, side: Side) -> Bytes {
    let actions = endpoint.drain_actions();
    let [
        MoqtTransportAction::OpenUniDataStream {
            context: context @ OutboundUniContext::Control,
            initial_bytes,
            fin: false,
        },
    ] = actions.as_slice()
    else {
        panic!("missing local SETUP: {actions:?}")
    };
    assert_eq!(&initial_bytes[..2], &[0xaf, 0]);
    endpoint.register_opened_uni_stream(context, control_stream(side));
    initial_bytes.clone()
}

pub(super) fn pair() -> (MoqtSessionEngine, MoqtSessionEngine) {
    let mut client = start_client();
    let mut server = start_server(Default::default());
    let from_client = open_control(&mut client, Side::Client);
    let from_server = open_control(&mut server, Side::Server);
    assert!(!client.is_setup_completed() && !server.is_setup_completed());
    server.handle_uni_stream_data(control_stream(Side::Client), &from_client, false);
    client.handle_uni_stream_data(control_stream(Side::Server), &from_server, false);
    for engine in [&mut client, &mut server] {
        assert!(engine.is_setup_completed());
        assert!(engine.next_timeout().is_none());
        assert!(matches!(
            engine.poll().events.as_slice(),
            [MoqtSessionEvent::SetupCompleted {
                version: MoqtVersion::Draft23
            }]
        ));
    }
    client.drain_wire_traces();
    (client, server)
}

fn deliver_request(
    client: &mut MoqtSessionEngine,
    server: &mut MoqtSessionEngine,
    id: RequestId,
    fin: bool,
) -> StreamId {
    let sid = StreamId::new(Side::Client, Dir::Bi, id.0 / 2);
    let MoqtTransportAction::OpenBiRequestStream {
        request_id,
        initial_bytes,
    } = client.poll().actions.pop().unwrap()
    else {
        panic!("missing request")
    };
    assert_eq!(request_id, id);
    client.register_opened_bi_stream(id, sid);
    server.handle_bi_stream_data(sid, &initial_bytes, fin);
    sid
}

fn open(client: &mut MoqtSessionEngine, server: &mut MoqtSessionEngine, id: RequestId) -> StreamId {
    let sid = deliver_request(client, server, id, false);
    let req = server.poll();
    assert_eq!(req.events.len(), 1, "{req:?}");
    sid
}

pub(super) fn subscribed_publisher<const N: usize>() -> (MoqtSessionEngine, [TrackAlias; N]) {
    let (mut client, mut publisher) = pair();
    let aliases = std::array::from_fn(|_| {
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        open(&mut client, &mut publisher, id);
        let alias = publisher
            .accept_subscribe(id, &track(), None, vec![])
            .unwrap();
        publisher.poll();
        alias
    });
    (publisher, aliases)
}

#[test]
fn scheduled_media_uses_the_subscription_and_the_actual_subgroup_header() {
    let (mut client, mut publisher) = pair();
    let subscriber = SubscriberPriority(5);
    let id = client.send_server_subscribe(track(), subscriber).unwrap();
    open(&mut client, &mut publisher, id);
    let alias = publisher
        .accept_subscribe(id, &track(), None, vec![])
        .unwrap();
    publisher.poll();
    let obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(1_800_000_000_000_000),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(96),
        properties: vec![],
        payload: Bytes::from_static(b"keyframe"),
        is_keyframe: true,
    };
    assert!(
        publisher
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    let actions = publisher.drain_actions();
    let [
        MoqtTransportAction::OpenUniDataStream {
            context: OutboundUniContext::Subgroup { priority, .. },
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("{actions:?}")
    };
    assert_eq!(priority.subscriber, subscriber);
    assert_eq!(priority.publisher, obj.publisher_priority);
    assert_eq!(priority.order, GroupOrder::Ascending);
}

#[test]
fn video_window_eviction_and_backpressure_are_scoped_to_one_alias() {
    let (mut publisher, [first, second]) = subscribed_publisher();
    publisher.cfg.max_pending_video_groups = std::num::NonZeroUsize::new(2).unwrap();
    let mut obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(0),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"video"),
        is_keyframe: true,
    };
    for alias in [first, second] {
        assert!(
            publisher
                .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
                .unwrap()
        );
    }
    publisher.finish_subgroup(first, obj.group_id);
    assert!(!publisher.is_video_group_window_full());
    for group in [1, 2] {
        obj.group_id = GroupId(group);
        assert!(
            publisher
                .send_subgroup_object(second, &obj, GroupOrder::Ascending)
                .unwrap()
        );
    }
    assert_eq!(publisher.groups_reset_dropped(), 1);
    assert_eq!(
        publisher.active_video_groups[&first][0].group_id,
        GroupId(0)
    );
    assert_eq!(
        publisher.active_video_groups[&second][0].group_id,
        GroupId(1)
    );
    publisher.finish_subgroup(second, obj.group_id);
    assert!(publisher.is_video_group_window_full());
    publisher.cancel_outbound_subgroups(second);
    assert!(!publisher.is_video_group_window_full());
    assert_eq!(publisher.outbound_subgroups.len(), 1);
}

#[test]
fn invalid_subgroup_and_datagram_encodings_do_not_commit_bytes_or_evict_groups() {
    let (mut server, [alias]) = subscribed_publisher();
    server.cfg.max_pending_video_groups = std::num::NonZeroUsize::MIN;
    let order = GroupOrder::Ascending;
    let mut obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(1),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"PRIVATE_SAMPLE"),
        is_keyframe: true,
    };
    assert!(server.send_subgroup_object(alias, &obj, order).unwrap());
    server.poll();
    let key = *server.active_video_groups[&alias].front().unwrap();

    obj.group_id = GroupId(2);
    // Every u64 is a legal vi64. Fail after the header by supplying an invalid LOC property.
    obj.properties
        .push(moq_formats::loc::LocProperty::VideoFrameMarking(
            moq_formats::loc::VideoFrameMarking {
                temporal_layer_id: 8,
                ..Default::default()
            },
        ));
    let error = server.send_subgroup_object(alias, &obj, order).unwrap_err();
    assert!(matches!(
        error,
        crate::errors::MoqProtoError::EncodeObject(_)
    ));
    assert!(matches!(
        yams_diagnostics::find_source::<moq_formats::errors::MoqFormatError>(&error),
        Some(moq_formats::errors::MoqFormatError::InvalidLocProperty { .. })
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "moq.invalid_property");
    assert_eq!(report.frames()[0].operation(), "moq.encode_first_object");
    assert!(!format!("{report} {error:?}").contains("PRIVATE_"));
    assert!(
        server.poll().actions.is_empty(),
        "partial header or eviction"
    );
    assert_eq!(server.active_video_groups[&alias].as_slices().0, &[key]);
    assert!(server.outbound_subgroups.contains_key(&key));
    assert!(matches!(
        server.send_datagram_object(alias, &obj),
        Err(crate::errors::MoqProtoError::EncodeDatagram(_))
    ));
    assert!(server.poll().actions.is_empty());
    assert_eq!(server.outbound_subgroups.len(), 1);

    obj.group_id = GroupId(1);
    obj.object_id = ObjectId(1);
    let error = server.send_subgroup_object(alias, &obj, order).unwrap_err();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.frames()[0].operation(), "moq.encode_object");
    let sub = &server.outbound_subgroups[&key];
    assert!(sub.pending_buf.is_empty());
    assert_eq!(sub.previous_object, ObjectId(0));
    obj.properties.clear();
    assert!(server.send_subgroup_object(alias, &obj, order).unwrap());
    assert_eq!(server.outbound_subgroups[&key].previous_object, ObjectId(1));
    assert!(server.send_subgroup_object(alias, &obj, order).is_err());
    obj.object_id = ObjectId(u64::MAX);
    assert!(server.send_subgroup_object(alias, &obj, order).unwrap());
    assert!(server.send_subgroup_object(alias, &obj, order).is_err());
    assert_eq!(
        server.outbound_subgroups[&key].previous_object,
        obj.object_id
    );
}

#[test]
fn stop_drops_queued_and_future_objects_until_the_next_group() {
    let (mut server, [alias]) = subscribed_publisher();
    let mut obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(1),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"sample"),
        is_keyframe: true,
    };
    server
        .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
        .unwrap();
    let MoqtTransportAction::OpenUniDataStream { context, .. } =
        server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    let sid = data_stream(Side::Server, 0);
    server.register_opened_uni_stream(&context, sid);
    obj.object_id = ObjectId(1);
    obj.is_keyframe = false;
    assert!(
        server
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    server.notify_stream_stopped(sid);
    server.notify_stream_stopped(sid);
    assert!(server.uni_stream_to_subgroup.is_empty());
    assert!(server.outbound_subgroups.is_empty());
    assert!(server.active_video_groups.is_empty());
    obj.object_id = ObjectId(2);
    assert!(
        !server
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    assert!(server.poll().actions.is_empty());
    server.finish_subgroup(alias, obj.group_id);
    assert!(server.stopped_subgroups.is_empty());
    obj.group_id = GroupId(2);
    obj.object_id = ObjectId(0);
    obj.is_keyframe = true;
    assert!(
        server
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    assert!(matches!(
        server.poll().actions.as_slice(),
        [MoqtTransportAction::OpenUniDataStream { .. }]
    ));
}

#[test]
fn retiring_a_stopped_alias_does_not_reopen_it_or_drop_an_active_stop() {
    let (mut client, mut server) = pair();
    let mut subscribe = |server: &mut MoqtSessionEngine| {
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let sid = open(&mut client, server, id);
        let alias = server.accept_subscribe(id, &track(), None, vec![]).unwrap();
        server.poll();
        (sid, alias)
    };
    let (old, retired) = subscribe(&mut server);
    let (_, active) = subscribe(&mut server);
    let object = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(5),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"sample"),
        is_keyframe: true,
    };
    for alias in [retired, active] {
        assert!(
            server
                .send_subgroup_object(alias, &object, GroupOrder::Ascending)
                .unwrap()
        );
        let MoqtTransportAction::OpenUniDataStream { context, .. } =
            server.poll().actions.pop().unwrap()
        else {
            panic!()
        };
        let sid = data_stream(Side::Server, alias.0);
        server.register_opened_uni_stream(&context, sid);
        server.notify_stream_stopped(sid);
    }
    server.handle_stream_reset(old, StreamResetErrorCode::Cancelled);
    server.poll();
    assert_eq!(server.stopped_subgroups.len(), 1);
    for alias in [retired, active] {
        assert!(
            !server
                .send_subgroup_object(alias, &object, GroupOrder::Ascending)
                .unwrap()
        );
    }
    let (_, fresh) = subscribe(&mut server);
    assert_ne!(fresh, retired);
    assert_ne!(fresh, active);
    assert!(
        server
            .send_subgroup_object(fresh, &object, GroupOrder::Ascending)
            .unwrap()
    );
}

#[test]
fn only_the_exact_track_group_or_subscription_retirement_releases_a_stop() {
    let (mut client, mut server) = pair();
    let mut subscribe = |server: &mut MoqtSessionEngine, name: &FullTrackName| {
        let id = client
            .send_server_subscribe(name.clone(), Default::default())
            .unwrap();
        let sid = open(&mut client, server, id);
        let alias = server.accept_subscribe(id, name, None, vec![]).unwrap();
        server.poll();
        (sid, alias)
    };
    let video = track();
    let audio = FullTrackName::new(video.namespace.clone(), "audio");
    let other = FullTrackName::new(TrackNamespace::from_yams_stream("live", "other"), "video");
    subscribe(&mut server, &audio);
    subscribe(&mut server, &other);
    let (request, alias) = subscribe(&mut server, &video);
    let mut obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(4),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![],
        payload: Bytes::from_static(b"sample"),
        is_keyframe: true,
    };
    assert!(
        server
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    let MoqtTransportAction::OpenUniDataStream { context, .. } =
        server.poll().actions.pop().unwrap()
    else {
        panic!()
    };
    let sid = data_stream(Side::Server, 0);
    server.register_opened_uni_stream(&context, sid);
    server.notify_stream_stopped(sid);
    assert_eq!(server.stopped_subgroups.len(), 1);
    server.handle_stream_reset(request, StreamResetErrorCode::Cancelled);
    server.poll();
    assert!(server.stopped_subgroups.is_empty());

    let (retry, fresh) = subscribe(&mut server, &video);
    assert_ne!(fresh, alias);
    // A new subscription can replay the stopped group on a separate stream.
    assert!(
        server
            .send_subgroup_object(fresh, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    obj.group_id = GroupId(5);
    assert!(
        server
            .send_subgroup_object(fresh, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    server.finish_track_group(&video, obj.group_id);
    obj.group_id = GroupId(4);
    let MoqtTransportAction::OpenUniDataStream { context, .. } = server.poll().actions.remove(0)
    else {
        panic!()
    };
    let sid = data_stream(Side::Server, 1);
    server.register_opened_uni_stream(&context, sid);
    server.notify_stream_stopped(sid);
    server.finish_track_group(&audio, obj.group_id);
    server.finish_track_group(&other, obj.group_id);
    assert!(
        !server
            .send_subgroup_object(alias, &obj, GroupOrder::Ascending)
            .unwrap()
    );
    assert_eq!(server.stopped_subgroups.len(), 1);
    server.finish_track_group(&video, obj.group_id);
    assert!(server.stopped_subgroups.is_empty());
    server.handle_stream_reset(retry, StreamResetErrorCode::Cancelled);
    assert!(matches!(
        server.poll().events.as_slice(),
        [MoqtSessionEvent::RequestCancelled { .. }]
    ));
    let (_, next) = subscribe(&mut server, &video);
    assert_ne!(next, alias);
    assert_ne!(next, fresh);
}

#[test]
fn a_truncated_stream_type_and_an_incomplete_object_have_distinct_codes() {
    // 1. Empty uni stream closed with FIN (unfinished header)
    {
        let (mut client, _) = pair();
        let uni = data_stream(Side::Server, 0);
        client.handle_uni_stream_data(uni, &[], true);
        let poll = client.poll();
        assert!(poll.events.is_empty());
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::InvalidStreamHeader,
                ..
            }]
        ));
    }

    // 2. Active FETCH uni stream truncated mid-object at FIN must NOT emit FetchStreamFinished
    {
        let (mut client, mut server) = pair();
        let id = client
            .send_fetch(
                track(),
                LocationFilter::None,
                Default::default(),
                GroupOrder::Ascending,
                vec![],
            )
            .unwrap();
        let _sid = open(&mut client, &mut server, id);
        let object = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(0),
            object_id: ObjectId(0),
            publisher_priority: Default::default(),
            properties: vec![],
            payload: Bytes::from_static(b"complete-payload"),
            is_keyframe: true,
        };
        let second = PackagedMoqObject {
            object_id: ObjectId(1),
            ..object.clone()
        };
        server.fulfill_fetch(
            id,
            GroupOrder::Ascending,
            Some(Location {
                group: GroupId(0),
                object: ObjectId(1),
            }),
            vec![],
            &FetchWindow::from_objects(vec![object, second]),
        );
        let uni_bytes = server
            .poll()
            .actions
            .into_iter()
            .find_map(|a| match a {
                MoqtTransportAction::OpenUniDataStream { initial_bytes, .. } => Some(initial_bytes),
                _ => None,
            })
            .unwrap();
        // Truncate the last 3 bytes of the object payload and signal FIN
        let uni = data_stream(Side::Server, 0);
        client.handle_uni_stream_data(uni, &uni_bytes[..uni_bytes.len() - 3], true);
        let poll = client.poll();
        assert_eq!(
            poll.events
                .iter()
                .filter(|e| matches!(e, MoqtSessionEvent::InboundFetchObject { .. }))
                .count(),
            1,
            "{poll:?}"
        );
        let error = poll.failure.as_ref().expect("truncated tail");
        assert!(yams_diagnostics::find_source::<MoqFormatError>(error).is_some());
        assert!(client.poll().failure.is_none());
        assert!(
            !poll
                .events
                .iter()
                .any(|e| matches!(e, MoqtSessionEvent::FetchStreamFinished { .. })),
            "truncated FETCH stream must never emit FetchStreamFinished: {poll:?}"
        );
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::TruncatedObject,
                ..
            }]
        ));
    }

    // 3. Out-of-order SUBGROUP uni stream arriving with truncated tail + FIN before SUBSCRIBE_OK
    {
        let (mut client, mut server) = pair();
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let sid = open(&mut client, &mut server, id);
        let alias = server.accept_subscribe(id, &track(), None, vec![]).unwrap();
        let sub_ok_bytes = server
            .poll()
            .actions
            .into_iter()
            .find_map(|a| match a {
                MoqtTransportAction::WriteStream { bytes, .. } => Some(bytes),
                _ => None,
            })
            .unwrap();
        let object = PackagedMoqObject {
            track: MoqStandardTrackKind::Video,
            group_id: GroupId(0),
            object_id: ObjectId(0),
            publisher_priority: Default::default(),
            properties: vec![],
            payload: Bytes::from_static(b"subgroup-payload"),
            is_keyframe: true,
        };
        assert!(
            server
                .send_subgroup_object(alias, &object, GroupOrder::Ascending)
                .unwrap()
        );
        let uni_bytes = server
            .poll()
            .actions
            .into_iter()
            .find_map(|a| match a {
                MoqtTransportAction::OpenUniDataStream { initial_bytes, .. } => Some(initial_bytes),
                _ => None,
            })
            .unwrap();

        let uni = data_stream(Side::Server, 0);
        // Deliver truncated uni stream + FIN before SUBSCRIBE_OK
        client.handle_uni_stream_data(uni, &uni_bytes[..uni_bytes.len() - 4], true);
        assert!(client.poll().actions.is_empty());
        // Now deliver SUBSCRIBE_OK -> replay detects trailing truncated bytes at FIN
        client.handle_bi_stream_data(sid, &sub_ok_bytes, false);
        let poll = client.poll();
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::TruncatedObject,
                ..
            }]
        ));
    }
}

fn encode_subgroup_wire(alias: TrackAlias, payload_len: usize) -> Bytes {
    use moq_formats::transport::data_streams::{
        SubgroupHeader, SubgroupIdMode, SubgroupObjectRecord,
    };
    use wire_codec::{ByteWriter, WireEncode, WireEncodeWith};

    let mut buf = BytesMut::with_capacity(32 + payload_len);
    let mut writer = ByteWriter::new(&mut buf);
    SubgroupHeader {
        track_alias: alias,
        group_id: GroupId(0),
        subgroup_id_mode: SubgroupIdMode::Zero,
        publisher_priority: Some(PublisherPriority(64)),
        has_properties: false,
        end_of_group_on_fin: true,
        first_object: false,
    }
    .encode(&mut writer)
    .unwrap();
    SubgroupObjectRecord {
        object_id_delta: 0,
        properties: Vec::new(),
        status: ObjectStatus::Normal,
        payload: Bytes::from(vec![0xAB; payload_len]),
    }
    .encode_with(&mut writer, false)
    .unwrap();
    buf.freeze()
}

#[test]
fn split_header_cannot_migrate_to_a_new_subscription_reusing_the_alias() {
    let (mut client, mut server) = pair();
    let subscribe = |client: &mut MoqtSessionEngine, server: &mut MoqtSessionEngine| {
        let id = client
            .send_server_subscribe(track(), Default::default())
            .unwrap();
        let sid = open(client, server, id);
        let alias = server.accept_subscribe(id, &track(), None, vec![]).unwrap();
        let MoqtTransportAction::WriteStream { bytes, .. } = server.poll().actions.pop().unwrap()
        else {
            panic!("missing SUBSCRIBE_OK")
        };
        (id, sid, alias, bytes)
    };
    let (first, sid, alias, ok) = subscribe(&mut client, &mut server);
    // The accepted subscription remains open while the subgroup header is incomplete.
    client.handle_bi_stream_data(sid, &ok, false);
    client.poll();
    let old = data_stream(Side::Server, 0);
    let wire = encode_subgroup_wire(alias, 4);
    client.handle_uni_stream_data(old, &wire[..1], false);
    client.cancel_request(first);
    // An external publisher is allowed to reuse an alias for this track.
    // Replay its original OK on the new stream to exercise the receiving side.
    server.handle_stream_reset(sid, StreamResetErrorCode::Cancelled);
    assert!(matches!(server.poll().events.as_slice(), [
        MoqtSessionEvent::RequestCancelled { request_id }
    ] if *request_id == first));
    let (second, sid, fresh_alias, _) = subscribe(&mut client, &mut server);
    assert_ne!(fresh_alias, alias);
    // A new stream racing ahead of the new SUBSCRIBE_OK remains deliverable.
    let new = data_stream(Side::Server, 1);
    client.handle_uni_stream_data(new, &wire, true);
    assert!(client.poll().events.is_empty());
    client.handle_bi_stream_data(sid, &ok, false);
    client.handle_uni_stream_data(old, &wire[1..], true);
    assert!(matches!(client.poll().events.as_slice(), [
        MoqtSessionEvent::ServerSubscribeAccepted { request_id: id, .. },
        MoqtSessionEvent::InboundObject { request_id: owner, .. },
    ] if *id == second && *owner == second));
    assert!(!client.has_unsettled_pull_streams());
}

#[test]
fn unresolved_alias_subgroups_enforce_stream_count_and_total_byte_caps() {
    // 1. Stream count cap (> MAX_UNRESOLVED_ALIAS_STREAMS)
    {
        let (_, mut server) = pair();
        let small = encode_subgroup_wire(TrackAlias(99), 64);
        for idx in 0..MAX_UNRESOLVED_ALIAS_STREAMS as u64 {
            let uni = data_stream(Side::Client, idx);
            server.handle_uni_stream_data(uni, &small, true);
            assert!(server.poll().actions.is_empty());
        }
        assert_eq!(server.inbound_uni.len(), MAX_UNRESOLVED_ALIAS_STREAMS);

        let over = data_stream(Side::Client, MAX_UNRESOLVED_ALIAS_STREAMS as u64);
        server.handle_uni_stream_data(over, &small, true);
        let poll = server.poll();
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::ProtocolViolation,
                ..
            }]
        ));
        assert!(server.inbound_uni.is_empty());
    }

    // 2. Total byte cap (> MAX_UNRESOLVED_ALIAS_TOTAL_BYTES across <= MAX_UNRESOLVED_ALIAS_STREAMS, each <= 256 KiB)
    {
        let (_, mut server) = pair();
        let chunk = encode_subgroup_wire(TrackAlias(77), 200 * 1024);
        assert!(chunk.len() <= MAX_UNRESOLVED_ALIAS_STREAM_BYTES);
        // 5 * ~200 KiB <= 1 MiB fits; 6th exceeds 1 MiB.
        for idx in 0..5u64 {
            let uni = data_stream(Side::Client, idx);
            server.handle_uni_stream_data(uni, &chunk, true);
            assert!(server.poll().actions.is_empty());
        }
        let sixth = data_stream(Side::Client, 5);
        server.handle_uni_stream_data(sixth, &chunk, true);
        let poll = server.poll();
        assert!(matches!(
            poll.actions.as_slice(),
            [MoqtTransportAction::CloseSession {
                code: SessionErrorCode::ProtocolViolation,
                ..
            }]
        ));
        assert!(server.inbound_uni.is_empty());
    }
}

#[test]
fn client_cancelled_or_absent_subscribe_evicts_unresolved_alias_subgroups_for_clean_eof() {
    let (mut client, mut server) = pair();

    // 1. Unknown alias arriving when no local SUBSCRIBE is awaiting SUBSCRIBE_OK is dropped immediately.
    let stray_fin = data_stream(Side::Server, 0);
    let wire = encode_subgroup_wire(TrackAlias(42), 128);
    client.handle_uni_stream_data(stray_fin, &wire, true);
    assert!(client.inbound_uni.is_empty());
    assert!(!client.has_unsettled_pull_streams());
    assert!(client.poll().actions.is_empty());

    // Multi-chunk unknown-alias stream without FIN emits StopSending and ignores trailing chunks/reset.
    let stray_open = data_stream(Side::Server, 1);
    client.handle_uni_stream_data(stray_open, &wire[..12], false);
    assert!(client.inbound_uni.is_empty());
    assert!(!client.has_unsettled_pull_streams());
    assert!(matches!(
        client.poll().actions.as_slice(),
        [MoqtTransportAction::StopSending {
            stream_id,
            code: StreamResetErrorCode::Cancelled,
        }] if *stream_id == stray_open
    ));
    client.handle_uni_stream_data(stray_open, &wire[12..], false);
    client.handle_stream_reset(stray_open, StreamResetErrorCode::Cancelled);
    let after_reset = client.poll();
    assert!(after_reset.actions.is_empty() && after_reset.events.is_empty());

    // 2. Out-of-order FIN subgroup buffered while SUBSCRIBE is pending is swept when SUBSCRIBE is cancelled,
    // including when a sibling SUBSCRIBE finishes later.
    let video_req = client
        .send_server_subscribe(track(), Default::default())
        .unwrap();
    let _video_sid = open(&mut client, &mut server, video_req);
    let audio_track = FullTrackName::new(track().namespace, "audio");
    let audio_req = client
        .send_server_subscribe(audio_track.clone(), Default::default())
        .unwrap();
    let audio_sid = open(&mut client, &mut server, audio_req);

    // Out-of-order closed subgroup for `video_req` (alias 50) arrives before SUBSCRIBE_OK:
    let early_video_uni = data_stream(Side::Server, 2);
    client.handle_uni_stream_data(
        early_video_uni,
        &encode_subgroup_wire(TrackAlias(50), 64),
        true,
    );
    assert_eq!(client.inbound_uni.len(), 1);
    assert!(client.has_unsettled_pull_streams());

    // Cancel `video_req` while `audio_req` is still pending, then deliver `SUBSCRIBE_OK` for `audio_req`:
    client.cancel_request(video_req);
    let _ = client.poll();
    let audio_alias = server
        .accept_subscribe(audio_req, &audio_track, None, vec![])
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing audio SUBSCRIBE_OK")
    };
    assert_ne!(audio_alias, TrackAlias(50));
    client.handle_bi_stream_data(audio_sid, &bytes, fin);
    let _ = client.poll();

    // Now no pending SUBSCRIBE remains -> orphaned alias-50 subgroup stream is evicted!
    assert!(client.inbound_uni.is_empty());
    assert!(!client.has_unsettled_pull_streams());
}

#[test]
fn retired_alias_discards_late_large_subgroup_and_reset_during_layer_switch() {
    let (mut client, mut server) = pair();
    let low_track = FullTrackName::new(track().namespace, "video_low");
    let high_track = FullTrackName::new(track().namespace, "video_high");

    let low_req = client
        .send_server_subscribe(low_track.clone(), Default::default())
        .unwrap();
    let low_sid = open(&mut client, &mut server, low_req);
    let low_alias = server
        .accept_subscribe(low_req, &low_track, None, vec![])
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing low SUBSCRIBE_OK")
    };
    client.handle_bi_stream_data(low_sid, &bytes, fin);
    let _ = client.poll();

    // Switch layers: retire video_low and send pending SUBSCRIBE for video_high.
    client.cancel_request(low_req);
    let _ = client.poll();
    let high_req = client
        .send_server_subscribe(high_track, Default::default())
        .unwrap();
    let _high_sid = open(&mut client, &mut server, high_req);

    // Late >256 KiB subgroup on retired video_low alias must be discarded immediately.
    let late_uni = data_stream(Side::Server, 0);
    let huge = encode_subgroup_wire(low_alias, MAX_UNRESOLVED_ALIAS_STREAM_BYTES + 4096);
    client.handle_uni_stream_data(late_uni, &huge, false);
    assert!(client.inbound_uni.is_empty());
    let poll = client.poll();
    assert!(
        poll.actions.iter().any(|a| matches!(
            a,
            MoqtTransportAction::StopSending { stream_id, .. } if *stream_id == late_uni
        )),
        "{:?}",
        poll.actions
    );
    assert!(
        !poll
            .actions
            .iter()
            .any(|a| matches!(a, MoqtTransportAction::CloseSession { .. }))
    );

    // Reset of a late subgroup stream on the retired alias must not emit InboundDataReset.
    let reset_uni = data_stream(Side::Server, 1);
    let hdr = encode_subgroup_wire(low_alias, 32);
    client.handle_uni_stream_data(reset_uni, &hdr[..10], false);
    client.handle_stream_reset(reset_uni, StreamResetErrorCode::Cancelled);
    let reset_poll = client.poll();
    assert!(
        !reset_poll
            .events
            .iter()
            .any(|ev| matches!(ev, MoqtSessionEvent::InboundDataReset { .. })),
        "{:?}",
        reset_poll.events
    );
}

#[test]
fn racing_subscribe_ok_after_cancel_retires_alias_and_evicts_subgroups() {
    let (mut client, mut server) = pair();
    let low_track = FullTrackName::new(track().namespace, "video_low");
    let low_req = client
        .send_server_subscribe(low_track.clone(), Default::default())
        .unwrap();
    let low_sid = open(&mut client, &mut server, low_req);

    // Buffer an early subgroup before cancel/SUBSCRIBE_OK.
    let early_uni = data_stream(Side::Server, 0);
    let alias = server
        .accept_subscribe(low_req, &low_track, None, vec![])
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing SUBSCRIBE_OK")
    };
    let wire = encode_subgroup_wire(alias, 64);
    client.handle_uni_stream_data(early_uni, &wire, false);
    assert_eq!(client.inbound_uni.len(), 1);

    // Cancel before SUBSCRIBE_OK arrives.
    client.cancel_request(low_req);
    assert!(client.inbound_uni.is_empty());
    let _ = client.poll();

    // Racing SUBSCRIBE_OK arrives after cancel: retires alias, emits no ServerSubscribeAccepted.
    client.handle_bi_stream_data(low_sid, &bytes, fin);
    let poll = client.poll();
    assert!(
        !poll
            .events
            .iter()
            .any(|ev| matches!(ev, MoqtSessionEvent::ServerSubscribeAccepted { .. }))
    );
    assert!(
        client
            .inbound_alias_to_track
            .get(&alias)
            .is_some_and(|binding| binding.track == low_track && !binding.active())
    );

    // Late stream for retired alias is discarded even if another track is pending.
    let other_track = FullTrackName::new(track().namespace, "video_high");
    let other_req = client
        .send_server_subscribe(other_track, Default::default())
        .unwrap();
    let _other_sid = open(&mut client, &mut server, other_req);
    let late_uni = data_stream(Side::Server, 1);
    client.handle_uni_stream_data(late_uni, &wire, true);
    assert!(client.inbound_uni.is_empty());
    let _ = client.poll();

    // Reset on a fresh cancelled subscribe tombstone emits no RequestRejected.
    let third_track = FullTrackName::new(track().namespace, "audio");
    let third_req = client
        .send_server_subscribe(third_track, Default::default())
        .unwrap();
    let third_sid = open(&mut client, &mut server, third_req);
    client.cancel_request(third_req);
    let _ = client.poll();
    client.handle_stream_reset(third_sid, StreamResetErrorCode::Cancelled);
    let reset_poll = client.poll();
    assert!(
        !reset_poll
            .events
            .iter()
            .any(|ev| matches!(ev, MoqtSessionEvent::RequestRejected { .. }))
    );
}

#[test]
fn server_discards_late_subgroups_on_retired_alias_without_leaking_inbound_uni() {
    let (mut client, mut server) = pair();
    let media_track = track();
    let req = server
        .send_server_subscribe(media_track.clone(), Default::default())
        .unwrap();
    let sid = StreamId::new(Side::Server, Dir::Bi, req.0 / 2);
    let MoqtTransportAction::OpenBiRequestStream {
        request_id,
        initial_bytes,
    } = server.poll().actions.pop().unwrap()
    else {
        panic!("missing server subscribe")
    };
    assert_eq!(request_id, req);
    server.register_opened_bi_stream(req, sid);
    client.handle_bi_stream_data(sid, &initial_bytes, false);
    assert_eq!(client.poll().events.len(), 1);
    let alias = client
        .accept_subscribe(req, &media_track, None, vec![])
        .unwrap();
    let MoqtTransportAction::WriteStream { bytes, fin, .. } = client.poll().actions.pop().unwrap()
    else {
        panic!("missing client SUBSCRIBE_OK")
    };
    server.handle_bi_stream_data(sid, &bytes, fin);
    let _ = server.poll();

    server.cancel_request(req);
    let _ = server.poll();

    let late_uni = data_stream(Side::Client, 0);
    let wire = encode_subgroup_wire(alias, 64);
    server.handle_uni_stream_data(late_uni, &wire, true);
    assert!(server.inbound_uni.is_empty());
    assert!(server.poll().actions.is_empty());
}
