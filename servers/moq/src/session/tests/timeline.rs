use moq_formats::transport::data_streams::{FetchRangeKind, SubgroupObjectRecord};

use super::*;

struct Service {
    center: StreamCenterHandle,
    timelines: Timelines,
}

impl Service {
    fn new(limit: usize) -> Self {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        tokio::spawn(async move { center.run().await.unwrap() });
        Self {
            center: handle,
            timelines: Timelines::new(NonZeroUsize::new(limit).unwrap()),
        }
    }

    async fn open(&self) -> Session {
        Session::on_center(
            self.center.clone(),
            self.timelines.clone(),
            AdmissionService::local_development(),
            vec![],
            Default::default(),
        )
        .await
    }

    async fn publish(&self, stream: &str) -> stream_center::events::Publication {
        self.center
            .publish(CenterPublish::new(
                PublishProtocol::RTMP,
                StreamIdentifier::new("live".to_owned(), stream.to_owned()).unwrap(),
            ))
            .await
            .unwrap()
    }
}

pub(super) fn live_object(actions: &[Action]) -> (Location, SubgroupObjectRecord) {
    let bytes =
        actions
            .iter()
            .find_map(|action| match action {
                Action::OpenUniDataStream {
                    context:
                        OutboundUniContext::Subgroup {
                            source:
                                moq_proto::moqt_engine::SubgroupSource::Media(
                                    MoqStandardTrackKind::Video,
                                ),
                            ..
                        },
                    initial_bytes,
                    ..
                } => Some(initial_bytes),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing live video {actions:?}"));
    let mut buf = BytesMut::from(bytes.as_ref());
    let Some(UniStreamHeader::Subgroup(header)) = UniStreamHeader::try_decode(&mut buf).unwrap()
    else {
        panic!("expected a subgroup")
    };
    let object = SubgroupObjectRecord::try_decode(header.has_properties, &mut buf)
        .unwrap()
        .unwrap();
    let location = Location {
        group: header.group_id,
        object: ObjectId(object.object_id_delta),
    };
    assert!(buf.is_empty());
    (location, object)
}

async fn next_video(session: &mut Session) -> (Location, SubgroupObjectRecord) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            session
                .bindings
                .receivers()
                .1
                .unwrap()
                .timeline
                .ready()
                .await;
            session.bindings.dispatch_pending(&mut session.engine);
            let actions = session.engine.poll().actions;
            if actions.iter().any(|a| {
                matches!(
                    a,
                    Action::OpenUniDataStream {
                        context: OutboundUniContext::Subgroup {
                            source: moq_proto::moqt_engine::SubgroupSource::Media(
                                MoqStandardTrackKind::Video
                            ),
                            ..
                        },
                        ..
                    }
                )
            }) {
                return live_object(&actions);
            }
            assert!(
                !session.bindings.is_egress_draining(),
                "premature end {actions:?}"
            );
        }
    })
    .await
    .expect("live video not delivered")
}

#[tokio::test]
async fn concurrent_readers_share_coordinates_and_late_joiners_fill_only_to_the_snapshot() {
    let service = Service::new(4);
    let publisher = service.publish("a").await;
    let mut first = service.open().await;
    let mut second = service.open().await;
    let mut query = service.open().await;
    let (reply, _) = first.request(subscribe(0, "a", "video")).await;
    let Message::SubscribeOk(first_ok) = reply else {
        panic!("{reply:?}")
    };
    assert!(first_ok.largest_object().is_none());
    assert_eq!(
        first_ok.track_properties,
        MoqStandardTrackKind::Video.track_properties(true)
    );

    publisher.send(vp8(10, b"before join")).await.unwrap();
    let (cut, live) = next_video(&mut first).await;
    assert_ne!(cut.group, GroupId(0));
    let (Message::RequestOk(status_reply), extra) = query.request(status(0, "a", "video")).await
    else {
        panic!("missing track status")
    };
    assert_eq!(status_reply.largest_object(), Some(cut));
    assert_eq!(status_reply.track_properties, first_ok.track_properties);
    assert!(extra.is_empty() && query.bindings.egress().is_none());

    let (Message::SubscribeOk(second_ok), initial) =
        second.request(subscribe(0, "a", "video")).await
    else {
        panic!("failed second subscription")
    };
    assert_eq!(second_ok.largest_object(), Some(cut));
    assert_eq!(
        initial.len(),
        1,
        "first delivery must only be the fill stream"
    );
    let fill = fetch_records(&initial, RequestId(0));
    assert!(
        matches!(&fill[0], FetchObjectRecord::Object { group_id, object_id, payload, properties, .. }
        if *group_id == cut.group && *object_id == cut.object && *payload == live.payload && *properties == live.properties)
    );
    assert_eq!(
        first.bindings.egress().unwrap().timeline.id(),
        second.bindings.egress().unwrap().timeline.id()
    );
    assert_eq!(
        service
            .center
            .describe(&publisher.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        1
    );
    publisher.send(vp8(20, b"after join")).await.unwrap();
    let (a, b) = tokio::join!(next_video(&mut first), next_video(&mut second));
    assert_eq!(a, b);
    assert!(a.0 > cut);
    let previous = a.0;
    first.bindings.close().await;
    let (Message::RequestOk(fetch_response), actions) = second.request(fetch(2, "a")).await else {
        panic!("failed standalone fetch")
    };
    assert_eq!(fetch_response.largest_object(), Some(previous));
    assert_eq!(
        fetched(&actions, RequestId(2)),
        [(cut, live.payload), (previous, a.1.payload)]
    );
    assert_eq!(
        service
            .center
            .describe(&publisher.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        1
    );

    let key = publisher.key().clone();
    publisher.close().await.unwrap();
    second.drain_source().await;
    let replacement = service.publish("a").await;
    assert_ne!(replacement.key(), &key);
    let (reply, _) = query.request(subscribe(2, "a", "video")).await;
    assert!(matches!(reply, Message::SubscribeOk(_)));
    replacement.send(vp8(1, b"new generation")).await.unwrap();
    let fresh = next_video(&mut query).await;
    assert!(
        fresh.0 > previous,
        "the replacement must not reuse an earlier location"
    );
    assert_eq!(fresh.1.payload, vp8_sample(b"new generation"));
    let (reply, actions) = second.request(fetch(4, "a")).await;
    assert!(matches!(reply, Message::RequestOk(_)));
    assert_eq!(fetched(&actions, RequestId(4)).last().unwrap().0, previous);
    assert_eq!(
        fetch_records(&actions, RequestId(4)).last(),
        Some(&FetchObjectRecord::EndOfTrack)
    );
    second.bindings.close().await;
    query.bindings.close().await;
    assert_eq!(
        service
            .center
            .describe(&replacement.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    replacement.close().await.unwrap();
    service.timelines.shutdown().await;
}

#[tokio::test]
async fn a_lagging_reader_loses_only_its_own_subscription() {
    let service = Service::new(2);
    let publisher = service.publish("a").await;
    let mut fast = service.open().await;
    let mut slow = service.open().await;
    for receiver in [&mut fast, &mut slow] {
        assert!(matches!(
            receiver.request(subscribe(0, "a", "video")).await.0,
            Message::SubscribeOk(_)
        ));
    }
    // All writes use the same producer window. The slow reader never polls it.
    for n in 0..=super::super::timeline::MAX_EVENTS {
        fast.inject(vp8(n as u64, b"key"));
        fast.engine.poll();
    }
    slow.bindings.dispatch_pending(&mut slow.engine);
    assert!(slow.bindings.is_egress_draining());
    assert!(slow.engine.poll().actions.iter().any(|a| matches!(a,
        Action::WriteStream { stream_id, bytes, fin: true } if *stream_id == request_stream(RequestId(0))
            && matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::PublishDone(done)
                if done.status_code == PublishDoneCode::TooFarBehind))));
    assert!(!fast.bindings.is_egress_draining());
    fast.inject(vp8(9_000, b"still running"));
    assert_eq!(
        live_object(&fast.engine.poll().actions).1.payload,
        vp8_sample(b"still running")
    );
    slow.bindings.close().await;
    fast.bindings.close().await;
    publisher.close().await.unwrap();
    service.timelines.shutdown().await;
}

#[tokio::test]
async fn timeline_capacity_is_bounded_and_the_last_reader_releases_the_owner() {
    let service = Service::new(1);
    let first = service.publish("a").await;
    let second = service.publish("b").await;
    let mut a = service.open().await;
    let mut b = service.open().await;
    assert!(matches!(
        a.request(subscribe(0, "a", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    admission::rejected(
        &mut b,
        subscribe(0, "b", "video"),
        RequestErrorCode::ExcessiveLoad,
    )
    .await;
    assert!(b.bindings.egress().is_none());
    a.bindings.close().await;
    assert_eq!(
        service
            .center
            .describe(&first.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    assert!(matches!(
        b.request(subscribe(2, "b", "video")).await.0,
        Message::SubscribeOk(_)
    ));
    b.bindings.close().await;
    first.close().await.unwrap();
    second.close().await.unwrap();
    service.timelines.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn idle_timeline_expires_history_and_lagging_cursors_without_a_new_frame() {
    let service = Service::new(2);
    let publisher = service.publish("a").await;
    let mut active = service.open().await;
    let mut stalled = service.open().await;
    for reader in [&mut active, &mut stalled] {
        assert!(matches!(
            reader.request(subscribe(0, "a", "video")).await.0,
            Message::SubscribeOk(_)
        ));
    }

    publisher.send(vp8(0, b"first")).await.unwrap();
    let (last, _) = next_video(&mut active).await;
    let deadline = active
        .bindings
        .egress()
        .unwrap()
        .timeline
        .cache_deadline()
        .unwrap();
    // Do not poll a reader or ask for history until the owner's own timer fires.
    tokio::time::sleep_until((deadline + Duration::from_millis(2)).into()).await;
    assert_eq!(
        active.bindings.egress().unwrap().timeline.cache_deadline(),
        None
    );
    let (reply, actions) = active.request(fetch(2, "a")).await;
    assert!(matches!(reply, Message::RequestOk(ok) if ok.largest_object() == Some(last)));
    assert!(matches!(
        fetch_records(&actions, RequestId(2)).as_slice(),
        [FetchObjectRecord::EndOfRange { kind: FetchRangeKind::Gone, end }] if *end == last
    ));
    let (reply, catalog) = active.request(fetch_track(4, "a", "catalog")).await;
    assert!(matches!(reply, Message::RequestOk(_)));
    assert_eq!(fetched(&catalog, RequestId(4)).len(), 1);
    stalled.bindings.dispatch_pending(&mut stalled.engine);
    assert!(
        stalled
            .engine
            .poll()
            .actions
            .iter()
            .any(|action| matches!(action,
        Action::WriteStream { bytes, fin: true, .. }
            if matches!(Message::decode_exact(bytes.clone()).unwrap(), Message::PublishDone(done)
                if done.status_code == PublishDoneCode::TooFarBehind)))
    );
    publisher.send(vp8(33, b"resumed")).await.unwrap();
    let (next, sample) = next_video(&mut active).await;
    assert!(next > last);
    assert_eq!(sample.payload, vp8_sample(b"resumed"));
    stalled.bindings.close().await;
    active.bindings.close().await;
    publisher.close().await.unwrap();
    service.timelines.shutdown().await;
}

#[tokio::test]
async fn evicted_history_marks_gone_and_preserves_the_tail_and_live_subscription() {
    let service = Service::new(3);
    let publisher = service.publish("a").await;
    let mut first = service.open().await;
    let mut later = service.open().await;
    first.request(subscribe(0, "a", "video")).await;
    let mut expected = Vec::new();
    for (ms, payload) in [b"first".as_slice(), b"second", b"third"]
        .into_iter()
        .enumerate()
    {
        first.inject(vp8(ms as u64, payload));
        let (at, object) = live_object(&first.engine.poll().actions);
        expected.push((at, object.payload));
    }
    let verify = |actions: &[Action], id| {
        assert_eq!(actions.len(), 1);
        let records = fetch_records(actions, id);
        assert!(
            matches!(records.first(), Some(FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::Gone, end,
        }) if *end == expected[0].0)
        );
        assert_eq!(fetched(actions, id), expected[1..]);
    };

    let all = MessageParameter::FillParameters(vec![MessageParameter::LocationFilter(
        LocationFilter::None,
    )]);
    let Message::Subscribe(mut request) = subscribe(0, "a", "video") else {
        unreachable!()
    };
    request.parameters[1] = all.clone();
    let (Message::SubscribeOk(ok), actions) = later.request(Message::Subscribe(request)).await
    else {
        panic!("an evicted fill must not prevent subscription")
    };
    let cut = ok.largest_object().unwrap();
    assert_eq!(cut, expected[2].0);
    verify(&actions, RequestId(0));

    let (Message::RequestOk(update), actions) = later
        .exchange(
            Instant::now(),
            request_stream(RequestId(0)),
            Message::RequestUpdate(RequestUpdateMessage {
                request_id: RequestId(2),
                parameters: vec![all],
            }),
            false,
        )
        .await
    else {
        panic!("an evicted fill must not fail a live update")
    };
    assert_eq!(update.largest_object(), Some(cut));
    verify(&actions, RequestId(2));

    let (reply, actions) = later.request(fetch(4, "a")).await;
    assert!(matches!(reply, Message::RequestOk(ok) if ok.largest_object() == Some(cut)));
    verify(&actions, RequestId(4));
    later.inject(vp8(10, b"still live"));
    let (location, sample) = live_object(&later.engine.poll().actions);
    assert!(location > cut);
    assert_eq!(sample.payload, vp8_sample(b"still live"));
    later.bindings.close().await;
    first.bindings.close().await;
    publisher.close().await.unwrap();
    service.timelines.shutdown().await;
}

#[tokio::test]
async fn first_readers_wait_for_the_entire_initial_gop_before_live_delivery() {
    use stream_center::{events::SubscribeRequest as CenterSubscribe, stream_source::PlayProtocol};

    let service = Service::new(3);
    let publisher = service.publish("a").await;
    let mut observer = service
        .center
        .subscribe(CenterSubscribe::same_publication(
            PlayProtocol::MoQ,
            publisher.key().clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    // Observe the last frame in the center before attaching the two readers.
    // A send to ingress alone does not establish that replay is ready.
    const DELTAS: u64 = 80;
    publisher.send(vp8(0, b"first key")).await.unwrap();
    for ms in 1..=DELTAS {
        let MediaFrame::Video { mut frame_info, .. } = vp8(ms, b"") else {
            unreachable!()
        };
        frame_info.frame_type = FrameType::CodedFrames;
        publisher
            .send(MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[0x11, 0, 0, 0xaa, 0xbb]),
                },
            })
            .await
            .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let frame = observer.recv().await.unwrap().unwrap();
            if frame.is_video() && frame.get_decode_timestamp_ns() == DELTAS * 1_000_000 {
                break;
            }
        }
    })
    .await
    .expect("the center did not apply the complete GOP");
    observer.close().await.unwrap();

    let mut first = service.open().await;
    let mut second = service.open().await;
    let (a, b) = tokio::join!(
        first.request(subscribe(0, "a", "video")),
        second.request(subscribe(0, "a", "video")),
    );
    let (Message::SubscribeOk(left), Message::SubscribeOk(right)) = (a.0, b.0) else {
        panic!("failed concurrent subscription")
    };
    let cut = left.largest_object().unwrap();
    assert_eq!(cut.object, ObjectId(DELTAS));
    assert_eq!(right.largest_object(), Some(cut));
    assert_eq!(a.1.len(), 1);
    assert_eq!(b.1.len(), 1);
    let history = fetched(&a.1, RequestId(0));
    assert_eq!(history.len(), DELTAS as usize + 1);
    assert_eq!(history.last().unwrap().0, cut);
    assert_eq!(history, fetched(&b.1, RequestId(0)));
    publisher.send(vp8(100, b"after replay")).await.unwrap();
    let (a, b) = tokio::join!(next_video(&mut first), next_video(&mut second));
    assert_eq!(a, b);
    assert!(a.0 > cut);
    assert_eq!(a.1.payload, vp8_sample(b"after replay"));
    first.bindings.close().await;
    second.bindings.close().await;
    publisher.close().await.unwrap();
    service.timelines.shutdown().await;
}

#[tokio::test]
async fn unsupported_announced_video_rejects_status_subscribe_and_fetch_without_pinning() {
    for codec in [VideoCodecCommon::VVC, VideoCodecCommon::AV2] {
        let mut session = Session::new().await;
        let id = StreamIdentifier::new("live".into(), "a".into()).unwrap();
        let mut request = CenterPublish::new(PublishProtocol::RTMP, id);
        request.track_ids.announced_video_codec = Some(codec);
        request.track_ids.complete = true;
        let publisher = session.center.publish(request).await.unwrap();
        for (base, kind, phrase) in [
            (0, "video", "unsupported video codec"),
            (6, "catalog", "no supported media codec"),
        ] {
            for request in [
                status(base, "a", kind),
                subscribe(base + 2, "a", kind),
                fetch_track(base + 4, "a", kind),
            ] {
                let (reply, actions) = session.request(request).await;
                let Message::RequestError(error) = reply else {
                    panic!("unexpected response {reply:?}")
                };
                assert_eq!(error.error_code, RequestErrorCode::NotSupported);
                assert_eq!(error.reason_phrase, phrase);
                assert!(actions.is_empty());
                assert!(session.bindings.egress().is_none());
            }
        }
        assert!(matches!(
            session.request(announce(12, "other")).await.0,
            Message::RequestOk(_)
        ));
        session.bindings.close().await;
        publisher.close().await.unwrap();
    }
}

#[tokio::test]
async fn status_does_not_create_a_reader_and_agrees_with_the_exhaustive_track_list() {
    let service = Service::new(2);
    let mut request = CenterPublish::new(
        PublishProtocol::RTMP,
        StreamIdentifier::new("live".into(), "a".into()).unwrap(),
    );
    request.track_ids.announced_video_codec = Some(VideoCodecCommon::VP8);
    request.track_ids.complete = true;
    let publisher = service.center.publish(request).await.unwrap();
    let mut session = service.open().await;
    let (Message::RequestOk(info), actions) = session.request(status(0, "a", "video")).await else {
        panic!("status failed for the announced video")
    };
    assert_eq!(info.largest_object(), None);
    assert_eq!(
        info.track_properties,
        MoqStandardTrackKind::Video.track_properties(true)
    );
    assert!(actions.is_empty());
    admission::rejected(
        &mut session,
        status(2, "a", "audio"),
        RequestErrorCode::DoesNotExist,
    )
    .await;
    admission::rejected(
        &mut session,
        subscribe(4, "a", "audio"),
        RequestErrorCode::DoesNotExist,
    )
    .await;
    admission::rejected(&mut session, fetch(6, "a"), RequestErrorCode::InvalidRange).await;
    assert!(session.bindings.egress().is_none());
    assert_eq!(
        service
            .center
            .describe(&publisher.key().stream_id)
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    let Message::Subscribe(mut video) = subscribe(8, "a", "video") else {
        unreachable!()
    };
    video
        .parameters
        .push(MessageParameter::IncludeProperties(false));
    let (Message::SubscribeOk(ok), actions) = session.request(Message::Subscribe(video)).await
    else {
        panic!("video subscription failed")
    };
    assert!(ok.track_properties.is_empty() && actions.is_empty());
    admission::rejected(
        &mut session,
        status(10, "a", "audio"),
        RequestErrorCode::DoesNotExist,
    )
    .await;
    session.bindings.close().await;
    publisher.close().await.unwrap();
    service.timelines.shutdown().await;
}

#[tokio::test]
async fn standalone_fetch_distinguishes_a_valid_gap_from_a_future_start_and_orders_groups() {
    let service = Service::new(2);
    let publisher = service.publish("a").await;
    let mut session = service.open().await;
    session.request(subscribe(0, "a", "video")).await;
    session.inject(vp8(1, b"first"));
    let (first, _) = live_object(&session.engine.poll().actions);
    session.inject(vp8(2, b"last"));
    let (last, _) = live_object(&session.engine.poll().actions);
    let request = |id, filter, order| {
        Message::Fetch(FetchRequest {
            request_id: RequestId(id),
            track: track("a", "video"),
            parameters: vec![
                MessageParameter::LocationFilter(filter),
                MessageParameter::GroupOrder(order),
                MessageParameter::IncludeProperties(false),
            ],
        })
    };
    let exactly = |location| LocationFilter::AbsoluteRange {
        start: location,
        end: location,
    };
    let gap = Location {
        group: first.group,
        object: ObjectId(first.object.0 + 1),
    };
    let (Message::RequestOk(empty), actions) = session
        .request(request(2, exactly(gap), GroupOrder::Ascending))
        .await
    else {
        panic!("valid range containing no objects")
    };
    assert_eq!(empty.largest_object(), None);
    assert!(fetched(&actions, RequestId(2)).is_empty());
    let (Message::RequestOk(early), actions) = session
        .request(request(4, exactly(first), GroupOrder::Ascending))
        .await
    else {
        panic!("first object must still be cached")
    };
    assert_eq!(early.largest_object(), None);
    assert!(early.track_properties.is_empty());
    assert_eq!(
        fetched(&actions, RequestId(4)),
        [(first, vp8_sample(b"first"))]
    );
    let next = Location {
        group: GroupId(last.group.0 + 1),
        object: ObjectId(0),
    };
    admission::rejected(
        &mut session,
        request(6, exactly(next), GroupOrder::Ascending),
        RequestErrorCode::InvalidRange,
    )
    .await;
    let (Message::RequestOk(late), actions) = session
        .request(request(
            8,
            LocationFilter::AbsoluteRange {
                start: first,
                end: next,
            },
            GroupOrder::Descending,
        ))
        .await
    else {
        panic!("a fetch ending in the future must be clipped to Largest Object")
    };
    assert_eq!(late.largest_object(), Some(last));
    let records = ordered_fetch_records(&actions, RequestId(8), GroupOrder::Descending);
    let groups: Vec<_> = records
        .into_iter()
        .filter_map(|r| match r {
            FetchObjectRecord::Object { group_id, .. } => Some(group_id),
            _ => None,
        })
        .collect();
    assert_eq!(groups, [last.group, first.group]);
    session.bindings.close().await;
    publisher.close().await.unwrap();
    service.timelines.shutdown().await;
}
