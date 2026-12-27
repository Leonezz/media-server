use super::*;
use moq_formats::transport::{
    data_streams::{SubgroupHeader, SubgroupIdMode},
    kvp::RawKeyValuePair,
    messages::SubscribeOkMessage,
};
use wire_codec::WireEncode;

fn opaque_pair() -> (MoqtSessionEngine, MoqtSessionEngine, RequestId, TrackAlias) {
    let (mut receiver, mut sender) = pair();
    receiver.cfg.object_mode = ObjectMode::Opaque;
    sender.cfg.object_mode = ObjectMode::Opaque;
    let name = FullTrackName::new(
        TrackNamespace::new(vec![Bytes::from_static(b"\x00\xff")]).unwrap(),
        b"\x80\x00t",
    );
    let id = receiver
        .send_subscribe(
            name.clone(),
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    let sid = open(&mut receiver, &mut sender, id);
    let alias = sender
        .accept_subscribe(
            id,
            &name,
            None,
            vec![
                RawKeyValuePair::even(TrackPropertySummary::DEFAULT_PUBLISHER_PRIORITY, 17)
                    .unwrap(),
            ],
        )
        .unwrap();
    for action in sender.drain_actions() {
        if let MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin,
        } = action
        {
            assert_eq!(stream_id, sid);
            receiver.handle_bi_stream_data(sid, &bytes, fin);
        }
    }
    assert!(
        matches!(receiver.poll().events.as_slice(), [MoqtSessionEvent::ServerSubscribeAccepted { track, .. }] if *track == name)
    );
    (receiver, sender, id, alias)
}

fn opaque(delivery: ObjectDelivery, index: u64) -> ForwardedObject {
    ForwardedObject {
        location: Location {
            group: GroupId(9),
            object: ObjectId(index),
        },
        delivery,
        publisher_priority: PublisherPriority(7),
        status: ObjectStatus::Normal,
        // Non-minimal vi64, a value invalid for LOC, and two copies of a
        // private property. No decode/re-encode in an application format.
        raw_properties: Bytes::from_static(b"\x80\x08\x80\x00\x71\x06secret\x00\x01x"),
        payload: Bytes::from_static(b"\x00PRIVATE_PAYLOAD\xff"),
    }
}

fn source(id: u64, first: bool) -> ObjectDelivery {
    ObjectDelivery::Subgroup {
        id: SubgroupId(id),
        first_object: first,
        end_of_group_on_fin: false,
    }
}

fn send(sender: &mut MoqtSessionEngine, alias: TrackAlias, obj: &ForwardedObject) -> bool {
    sender
        .forward_object(alias, obj, Default::default(), GroupOrder::Ascending)
        .unwrap()
}

#[test]
fn independent_nonzero_subgroups_keep_order_deltas_and_real_boundaries() {
    let (mut rx, mut tx, request, alias) = opaque_pair();
    let first = opaque(source(45, true), 2);
    let tail = opaque(source(45, false), 11);
    let other = opaque(source(80, false), 3);
    assert!(send(&mut tx, alias, &first));
    assert!(send(&mut tx, alias, &other));
    assert!(send(&mut tx, alias, &tail));
    let pending = tx.drain_actions();
    assert_eq!(pending.len(), 2);
    let code = StreamResetErrorCode::TooFarBehind;
    for (n, action) in pending.into_iter().enumerate() {
        let MoqtTransportAction::OpenUniDataStream {
            context,
            initial_bytes,
            fin: false,
        } = action
        else {
            panic!("{action:?}")
        };
        let OutboundUniContext::Subgroup {
            key,
            source: SubgroupSource::Forwarded { .. },
            ..
        } = &context
        else {
            panic!()
        };
        let sid = data_stream(Side::Server, n as u64);
        tx.register_opened_uni_stream(&context, sid);
        if n == 0 {
            tx.finish_subgroup_stream(*key);
        } else {
            assert!(tx.reset_subgroup_stream(*key, code));
        }
        let start = rx.now;
        for chunk in initial_bytes.chunks(1) {
            rx.handle_uni_stream_data(sid, chunk, false);
            rx.set_now(rx.now + Duration::from_millis(1));
        }
        let e = rx.drain_events();
        assert!(
            matches!(e.as_slice(), [MoqtSessionEvent::Object { request_id, event: ObjectEvent::Live { object, received_at }}]
            if *request_id == request && object == if n == 0 {&first} else {&other}
            && *received_at >= start && *received_at < rx.now - Duration::from_millis(1)),
            "{e:?}"
        );
        let text = format!("{e:?}");
        assert!(!text.contains("secret") && !text.contains("PRIVATE_PAYLOAD"));
        for send in tx.drain_actions() {
            match send {
                MoqtTransportAction::WriteStream {
                    stream_id,
                    bytes,
                    fin,
                } => {
                    assert_eq!(stream_id, sid);
                    rx.handle_uni_stream_data(sid, &bytes, fin);
                }
                MoqtTransportAction::ResetStream { stream_id, code } => {
                    rx.handle_stream_reset(stream_id, code)
                }
                _ => panic!("{send:?}"),
            }
        }
        let mut events = rx.drain_events();
        let Some(MoqtSessionEvent::Object {
            request_id,
            event:
                ObjectEvent::SubgroupEnded {
                    group,
                    subgroup,
                    last,
                    end_of_group_on_fin: false,
                    reset,
                },
        }) = events.pop()
        else {
            panic!("{events:?}")
        };
        assert_eq!(
            (request_id, group, subgroup),
            (request, key.group_id, key.subgroup_id)
        );
        if n == 0 {
            assert_eq!((last, reset), (ObjectId(11), None));
            assert!(
                matches!(events.as_slice(), [MoqtSessionEvent::Object{event:ObjectEvent::Live{object,..},..}] if *object == tail)
            );
        } else {
            assert_eq!((last, reset), (ObjectId(3), Some(code)));
            assert!(events.is_empty());
        }
    }
    assert!(!rx.is_closed());
}

#[test]
fn opaque_datagram_preserves_final_flag_without_allocating_subgroups() {
    let (mut rx, mut tx, request, alias) = opaque_pair();
    let object = opaque(ObjectDelivery::Datagram { end_of_group: true }, 15);
    assert!(!send(&mut tx, TrackAlias(9), &object));
    assert!(send(&mut tx, alias, &object));
    let actions = tx.drain_actions();
    let [MoqtTransportAction::SendDatagram { bytes, .. }] = actions.as_slice() else {
        panic!()
    };
    rx.handle_datagram(bytes.clone());
    assert!(
        matches!(rx.drain_events().as_slice(), [MoqtSessionEvent::Object {request_id,event:ObjectEvent::Live{object:out,..}}] if *out==object && *request_id==request)
    );
    assert!(tx.outbound_subgroups.is_empty());
}

#[test]
fn implicit_publisher_priority_and_malformed_properties_are_track_local() {
    let (mut rx, _tx, request, alias) = opaque_pair();
    let header = SubgroupHeader {
        track_alias: alias,
        group_id: GroupId(2),
        subgroup_id_mode: SubgroupIdMode::FirstObjectId,
        publisher_priority: None,
        has_properties: true,
        end_of_group_on_fin: true,
        first_object: true,
    }
    .encode_to_bytes()
    .unwrap();
    let sid = data_stream(Side::Server, 0);
    rx.handle_uni_stream_data(sid, &header, false);
    rx.handle_uni_stream_data(sid, &[6, 0, 1, b'p'], false);
    assert!(
        matches!(rx.drain_events().as_slice(), [MoqtSessionEvent::Object { event:ObjectEvent::Live{object,..},..}]
        if object.publisher_priority==PublisherPriority(17) && matches!(object.delivery,ObjectDelivery::Subgroup{id:SubgroupId(6),end_of_group_on_fin:true,..}))
    );
    // This prior-object gap is larger than the absolute object ID.
    rx.handle_uni_stream_data(sid, &[0, 2, 0x3e, 18, 1, b'q'], true);
    assert!(
        matches!(rx.drain_events().as_slice(),[MoqtSessionEvent::Object{request_id,event:ObjectEvent::MalformedTrack}] if *request_id==request)
    );
    assert!(!rx.is_closed());
    rx.cancel_upstream(request, StreamResetErrorCode::MalformedTrack);
    assert!(!rx.subscriptions.contains_key(&request));
    assert!(rx.drain_actions().iter().any(|a| matches!(
        a,
        MoqtTransportAction::ResetStream {
            code: StreamResetErrorCode::MalformedTrack,
            ..
        }
    )));
}

#[test]
fn unsupported_mandatory_properties_prevent_binding_upstream_alias() {
    let (mut rx, mut tx) = pair();
    let id = rx
        .send_subscribe(
            track(),
            Default::default(),
            None,
            LocationFilter::None,
            vec![],
        )
        .unwrap();
    let sid = open(&mut rx, &mut tx, id);
    let msg = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
        track_alias: TrackAlias(1),
        parameters: vec![],
        track_properties: vec![RawKeyValuePair::even(0x4000, 9).unwrap()],
    })
    .encode_to_bytes()
    .unwrap();
    rx.handle_bi_stream_data(sid, &msg, false);
    assert!(
        matches!(rx.drain_events().as_slice(), [MoqtSessionEvent::RequestRejected {request_id,error_code:RequestErrorCode::UnsupportedExtension,..}] if *request_id==id)
    );
    assert!(!rx.is_closed() && rx.inbound_alias_to_track.is_empty());
}

#[test]
fn rejected_forwarding_write_preserves_cursor_and_inflight_alias() {
    let (_rx, mut tx, request, alias) = opaque_pair();
    let a = opaque(source(70, true), 1);
    assert!(send(&mut tx, alias, &a));
    let mut bad = opaque(source(70, false), 2);
    bad.raw_properties = Bytes::from_static(&[1, 127]);
    assert!(
        tx.forward_object(alias, &bad, Default::default(), GroupOrder::Ascending)
            .is_err()
    );
    assert!(send(&mut tx, alias, &opaque(source(70, false), 2)));
    tx.finish_subscription(request, PublishDoneCode::TrackEnded);
    assert!(!send(&mut tx, alias, &a));
    let pending = tx.drain_actions();
    let [MoqtTransportAction::OpenUniDataStream { context, .. }] = pending.as_slice() else {
        panic!("{pending:?}")
    };
    let sid = data_stream(Side::Server, 0);
    tx.register_opened_uni_stream(context, sid);
    assert!(
        matches!(tx.drain_actions().as_slice(), [MoqtTransportAction::WriteStream{stream_id,fin:true,..}] if *stream_id==sid)
    );
}
