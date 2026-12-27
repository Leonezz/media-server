//! Exercise real request streams against a peer that can independently order
//! the catalog reply, Fill data, FIN, live catalog and media subgroups.
use super::*;

fn at(group: u64, object: u64) -> Location {
    Location {
        group: GroupId(group),
        object: ObjectId(object),
    }
}

fn delta(object: u64) -> Bytes {
    Bytes::from(format!(
        r#"{{"generatedAt":{object},"deltaUpdate":[{{"op":"update","tracks":[{{"parentName":"video","bitrate":{}}}]}}]}}"#,
        600_000 + object
    ))
}

fn catalog_objects(group: u64, objects: &[u64]) -> Bytes {
    let records: Vec<_> = objects
        .iter()
        .map(|&index| {
            let payload = if index == 0 {
                Bytes::from_static(VIDEO_CATALOG)
            } else {
                delta(index)
            };
            FetchObjectRecord::Object {
                group_id: GroupId(group),
                object_id: ObjectId(index),
                subgroup_id: Some(SubgroupId(0)),
                publisher_priority: PublisherPriority(0),
                properties: vec![],
                payload,
            }
        })
        .collect();
    fetch_records(&records)
}

impl QuicLink {
    async fn begin_catalog(mode: MoqSessionMode) -> (Self, StreamId, RequestId) {
        let credential = AuthToken::UseValue {
            token_type: 42,
            token_value: Bytes::from_static(b"CATALOG_CREDENTIAL"),
        };
        let mut link = Self::connect(mode, false, Some(credential)).await;
        link.complete_setup();
        let (stream, RequestStreamMessage::Subscribe(sub)) = link.take_request() else {
            panic!("expected catalog request")
        };
        assert_eq!(sub.track.name_str(), Some("catalog"));
        let _ = link.client.poll_events();
        (link, stream, sub.request_id)
    }

    fn accept_catalog(&mut self, stream: StreamId, largest: Option<Location>) {
        self.write(
            stream,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                track_alias: TrackAlias(1),
                parameters: largest
                    .into_iter()
                    .map(MessageParameter::LargestObject)
                    .collect(),
                track_properties: vec![],
            })
            .encode_to_bytes()
            .unwrap(),
        );
        self.exchange();
    }

    fn take_recovery(&mut self, control: StreamId) -> RequestId {
        let bytes = self.received(control);
        let RequestStreamMessage::RequestUpdate(update) =
            RequestStreamMessage::decode_exact(bytes).expect("one update on the catalog stream")
        else {
            panic!("expected catalog update")
        };
        assert_eq!(
            update.fill_parameters(),
            Some(
                [MessageParameter::LocationFilter(
                    LocationFilter::RelativeStart { groups: 1 }
                )]
                .as_slice()
            )
        );
        assert!(update.parameters.iter().any(|p| matches!(p,
            MessageParameter::AuthorizationToken(AuthToken::UseValue { token_type: 42, token_value })
                if token_value.as_ref() == b"CATALOG_CREDENTIAL"
        )));
        assert!(self.peer.streams().accept(Dir::Bi).is_none());
        assert!(!self.client.can_accept_clean_upstream_eof());
        update.request_id
    }

    async fn video_held_during_repair() -> (Self, StreamId, RequestId) {
        let (mut link, control, original) = QuicLink::begin_catalog(subscribe_mode()).await;
        link.accept_catalog(control, None);
        link.send_catalog_snapshot(GroupId(0), Bytes::from_static(VIDEO_CATALOG));
        let (video_stream, video) = link.video_subscription();
        link.accept_video(video_stream, video);
        let _ = link.client.poll_events();
        let (media_control, media_fill) = link.start_video_fill();

        link.send_catalog_object(GroupId(1), ObjectId(2), delta(2));
        assert!(link.client.poll_events().is_empty());
        let repair = link.take_recovery(control);
        assert_ne!(repair, original);
        // Both a previously accepted subscription and an independent media
        // Fill must wait for the catalog, preserving the Fill-before-live order.
        link.accept_fill(media_control, Some(at(0, 0)));
        let data = link.open_fill(media_fill);
        link.write(
            data,
            fetch_records(&[video_record(0, 0, make_synthetic_vp8_keyframe())]),
        );
        link.peer.send_stream(data).finish().unwrap();
        link.send_keyframe(1);
        (link, control, repair)
    }

    fn end_video_stream(&mut self, stream: StreamId, stream_count: u64) {
        use moq_formats::transport::messages::PublishDoneMessage;
        self.write(
            stream,
            RequestStreamMessage::PublishDone(PublishDoneMessage {
                status_code: PublishDoneCode::TrackEnded,
                stream_count,
                reason_phrase: String::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        self.peer.send_stream(stream).finish().unwrap();
        self.exchange();
    }

    fn finish_catalog_fill(&mut self, id: RequestId, group: u64, objects: &[u64]) {
        let stream = self.open_fill(id);
        self.write(stream, catalog_objects(group, objects));
        self.peer.send_stream(stream).finish().unwrap();
        self.exchange();
    }
}

#[tokio::test]
async fn live_gap_blocks_media_until_the_repair_reply_and_all_its_deltas() {
    let (mut link, control, repair) = QuicLink::video_held_during_repair().await;
    assert!(
        link.client
            .request_fill(
                link.now,
                &FullTrackName::new(link.client.namespace.clone(), "catalog"),
                LocationFilter::RelativeStart { groups: 1 },
                None,
            )
            .is_none()
    );

    link.finish_catalog_fill(repair, 1, &[0, 1, 2]);
    assert!(link.client.poll_events().is_empty());
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(0, 0)));
    assert!(link.received(control).is_empty());
    link.accept_fill(control, Some(at(1, 2)));
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(1, 2)));
    assert_eq!(link.client.ingest.catalog().unwrap().generated_at, Some(2));
    assert_eq!(video_times(&link.client.poll_events()), [0, 33_000_000]);
    assert!(link.client.can_accept_clean_upstream_eof());

    // An independent subsequent gap gets its own single recovery attempt.
    link.send_catalog_object(GroupId(2), ObjectId(1), delta(1));
    let next = link.take_recovery(control);
    assert_ne!(next, repair);
    link.accept_fill(control, Some(at(2, 1)));
    link.finish_catalog_fill(next, 2, &[0, 1]);
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(2, 1)));
    assert!(link.client.can_accept_clean_upstream_eof());
    assert!(link.received(control).is_empty());
}

#[tokio::test]
async fn initial_fill_supplies_the_prefix_of_an_early_live_delta_without_an_update() {
    let (mut link, control, id) = QuicLink::begin_catalog(subscribe_mode()).await;
    link.accept_catalog(control, Some(at(0, 0)));
    link.send_catalog_object(GroupId(0), ObjectId(1), delta(1));
    assert!(link.client.ingest.catalog().is_none());
    assert!(link.received(control).is_empty());
    link.finish_catalog_fill(id, 0, &[0]);
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(0, 1)));
    assert_eq!(link.client.ingest.catalog().unwrap().generated_at, Some(1));
    assert!(link.client.ingest.catalog_gap().is_none());
    assert!(link.received(control).is_empty());
    let (stream, video) = link.video_subscription();
    link.accept_video(stream, video);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn initial_fill_gap_can_be_superseded_by_a_held_live_snapshot() {
    let (mut link, control, id) = QuicLink::begin_catalog(subscribe_mode()).await;
    link.accept_catalog(control, Some(at(0, 2)));
    let fill = link.open_fill(id);
    link.write(fill, catalog_objects(0, &[0, 2]));
    link.exchange();
    assert_eq!(link.client.ingest.catalog_gap(), Some(at(0, 2)));
    assert!(link.received(control).is_empty());
    link.send_catalog_snapshot(GroupId(1), Bytes::from_static(VIDEO_CATALOG));
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    link.peer.send_stream(fill).finish().unwrap();
    link.exchange();
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(1, 0)));
    assert!(link.received(control).is_empty());
    let (stream, media) = link.video_subscription();
    link.accept_video(stream, media);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn short_catalog_fill_requires_a_complete_repair_before_track_status() {
    let (mut link, control, id) = QuicLink::begin_catalog(latest_group("video")).await;
    link.finish_catalog_fill(id, 0, &[0]);
    assert!(link.received(control).is_empty());
    link.accept_catalog(control, Some(at(0, 1)));
    let repair = link.take_recovery(control);
    link.accept_fill(control, Some(at(0, 1)));
    let data = link.open_fill(repair);
    link.write(data, catalog_objects(0, &[0, 1]));
    link.exchange();
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    assert!(link.client.poll_events().is_empty());
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    let _ = link.take_status("video");
    assert!(link.received(control).is_empty());
}

#[tokio::test]
async fn standalone_catalog_fetch_retains_the_requested_gap_without_an_update() {
    let location = at(3, 1);
    let mut link = QuicLink::before_setup_mode(MoqSessionMode::PullFetch {
        track_name: "catalog".into(),
        range: MoqFetchRange::Absolute(LocationFilter::AbsoluteRange {
            start: location,
            end: location,
        }),
        group_order: GroupOrder::Ascending,
    })
    .await;
    link.complete_setup();
    let (stream, RequestStreamMessage::Fetch(request)) = link.take_request() else {
        panic!("expected absolute catalog FETCH")
    };
    link.finish_request_ok(stream, Some(location));
    link.finish_catalog_fill(request.request_id, 3, &[1]);
    let events = link.client.poll_events();
    let [
        MoqClientEngineEvent::SetupCompleted { .. },
        MoqClientEngineEvent::FetchCompleted(batch),
    ] = events.as_slice()
    else {
        panic!("{events:?}");
    };
    assert_eq!(batch.objects.len(), 1);
    assert!(matches!(
        batch.decode_result.as_ref().map_err(Arc::as_ref),
        Err(ObjectFailure::Catalog(_))
    ));
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    assert!(link.client.protocol_failure().is_none());
}

#[tokio::test]
async fn media_fetch_completed_during_a_catalog_gap_waits_for_the_snapshot() {
    let location = at(1, 0);
    let (mut link, control, id) = QuicLink::begin_catalog(MoqSessionMode::PullFetch {
        track_name: "video".into(),
        range: MoqFetchRange::Absolute(LocationFilter::AbsoluteRange {
            start: location,
            end: location,
        }),
        group_order: GroupOrder::Ascending,
    })
    .await;
    let (request, RequestStreamMessage::Fetch(fetch)) = link.take_request() else {
        panic!("expected media FETCH")
    };
    link.accept_catalog(control, Some(at(0, 2)));
    link.finish_catalog_fill(id, 0, &[0, 2]);
    let repair = link.take_recovery(control);
    link.finish_request_ok(request, Some(location));
    let data = link.open_fill(fetch.request_id);
    link.write(
        data,
        fetch_records(&[video_record(1, 0, make_synthetic_vp8_keyframe())]),
    );
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    assert!(link.client.poll_events().is_empty());
    link.accept_fill(control, Some(at(0, 2)));
    link.finish_catalog_fill(repair, 0, &[0, 1, 2]);
    let events = link.client.poll_events();
    let [MoqClientEngineEvent::FetchCompleted(batch)] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(batch.objects.len(), 1);
    assert_eq!(batch.objects[0].track_name, fetch.track);
    assert!(batch.decode_result.is_ok());
    assert_eq!(
        batch
            .frame_prefix
            .iter()
            .filter(|f| f.frame.is_video_key_frame())
            .count(),
        1
    );
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(0, 2)));
}

#[tokio::test]
async fn catalog_repair_keeps_its_original_deadline_through_reply_records_and_fin() {
    let (mut link, control, repair) = QuicLink::video_held_during_repair().await;
    let deadline = link.now + MoqtEngineConfig::default().setup_timeout;
    assert_eq!(link.client.fetches.deadline(), Some(deadline));

    link.now = deadline - Duration::from_millis(2);
    link.accept_fill(control, Some(at(1, 2)));
    assert_eq!(link.client.fetches.deadline(), Some(deadline));

    // Even a complete snapshot still needs FIN before it can release media.
    link.now = deadline - Duration::from_millis(1);
    let data = link.open_fill(repair);
    link.write(data, catalog_objects(1, &[0, 1, 2]));
    link.exchange();
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(1, 2)));
    assert_eq!(link.client.fetches.deadline(), Some(deadline));
    assert!(link.client.poll_events().is_empty());

    link.now = deadline;
    link.client.handle_timeout(link.now);
    assert_eq!(
        link.client.protocol_failure(),
        Some("MSF catalog recovery timeout")
    );
    assert!(!link.client.fetches.pending());
    assert!(!link.client.can_accept_clean_upstream_eof());
    assert!(video_times(&link.client.poll_events()).is_empty());
}

#[tokio::test]
async fn ordinary_catalog_fill_and_fetch_refresh_their_idle_timer_on_progress() {
    for history in [false, true] {
        let mode = if history {
            MoqSessionMode::PullFetch {
                track_name: "catalog".into(),
                range: MoqFetchRange::Absolute(LocationFilter::None),
                group_order: GroupOrder::Ascending,
            }
        } else {
            subscribe_mode()
        };
        let mut link = QuicLink::before_setup_mode(mode).await;
        link.complete_setup();
        let (control, request) = link.take_request();
        let timeout = MoqtEngineConfig::default().setup_timeout;
        link.now += timeout / 2;
        let id = match request {
            RequestStreamMessage::Fetch(request) => {
                link.finish_request_ok(control, Some(Location::ZERO));
                request.request_id
            }
            RequestStreamMessage::Subscribe(request) => {
                link.accept_catalog(control, Some(Location::ZERO));
                request.request_id
            }
            _ => panic!("expected a catalog read"),
        };
        assert_eq!(link.client.fetches.deadline(), Some(link.now + timeout));

        // The record arrives at the original deadline and FIN at the reply's
        // deadline. Both are in time because of the preceding progress.
        link.now += timeout / 2;
        let data = link.open_fill(id);
        link.write(data, catalog_objects(0, &[0]));
        link.exchange();
        assert_eq!(link.client.fetches.deadline(), Some(link.now + timeout));
        link.now += timeout / 2;
        link.peer.send_stream(data).finish().unwrap();
        link.exchange();
        assert!(link.client.protocol_failure().is_none());
        if history {
            assert!(link.client.poll_events().iter().any(|event| matches!(
                event, MoqClientEngineEvent::FetchCompleted(batch) if batch.decode_result.is_ok()
            )));
        } else {
            assert!(link.client.video_subscribe_request_id().is_some());
        }
    }
}

#[tokio::test]
async fn incomplete_or_failed_catalog_repair_is_terminal_without_a_second_update() {
    #[derive(Clone, Copy, Debug)]
    enum Failure {
        Gap,
        Empty,
        Reset,
        Rejected,
        ReplyTimeout,
        DataTimeout,
    }
    for failure in [
        Failure::Gap,
        Failure::Empty,
        Failure::Reset,
        Failure::Rejected,
        Failure::ReplyTimeout,
        Failure::DataTimeout,
    ] {
        let (mut link, control, id) = QuicLink::begin_catalog(subscribe_mode()).await;
        let largest = Some(at(0, 2));
        link.accept_catalog(control, largest);
        link.finish_catalog_fill(id, 0, &[0, 2]);
        let repair = link.take_recovery(control);
        assert!(link.client.poll_events().is_empty());
        match failure {
            Failure::Gap => {
                link.accept_fill(control, largest);
                link.finish_catalog_fill(repair, 0, &[0, 2]);
            }
            Failure::Empty => link.accept_fill(control, None),
            Failure::Reset => {
                let data = link.open_fill(repair);
                let code =
                    VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap();
                link.peer.send_stream(data).reset(code).unwrap();
                link.exchange();
                assert!(link.received(control).is_empty());
                link.accept_fill(control, largest);
            }
            Failure::Rejected => {
                link.write(
                    control,
                    RequestStreamMessage::RequestError(RequestErrorMessage {
                        error_code: RequestErrorCode::ExcessiveLoad,
                        retry_interval_ms: Some(10),
                        reason_phrase: String::new(),
                        details: vec![],
                    })
                    .encode_to_bytes()
                    .unwrap(),
                );
                link.exchange();
            }
            Failure::ReplyTimeout | Failure::DataTimeout => {
                if matches!(failure, Failure::DataTimeout) {
                    link.accept_fill(control, largest);
                }
                link.now += MoqtEngineConfig::default().setup_timeout;
                link.client.handle_timeout(link.now);
                assert_eq!(
                    link.client.protocol_failure(),
                    Some("MSF catalog recovery timeout")
                );
            }
        }
        let events = link.client.poll_events();
        if matches!(failure, Failure::Rejected) {
            assert!(
                matches!(events.as_slice(), [MoqClientEngineEvent::RequestRejected {
                request_id, code: RequestErrorCode::ExcessiveLoad, retry_after: Some(delay),
            }] if *request_id == repair && *delay == Duration::from_millis(10)),
                "{events:?}"
            );
        } else {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, MoqClientEngineEvent::ProtocolError(_))),
                "{failure:?} {events:?}"
            );
        }
        link.client.drive(link.now);
        assert!(link.client.protocol_failure().is_some());
        assert!(!link.client.fetches.pending());
        assert!(!link.client.can_accept_clean_upstream_eof());
        assert!(link.client.video_subscribe_request_id().is_none());
        let updates = link
            .client
            .tap()
            .snapshot()
            .iter()
            .filter(|(_, event)| {
                matches!(
                    event,
                    TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                        direction: TapDir::Tx,
                        msg_kind: "REQUEST_UPDATE",
                        ..
                    })
                )
            })
            .count();
        assert_eq!(updates, 1, "{failure:?}");
    }
}

#[tokio::test]
async fn queued_live_delta_can_reveal_a_later_gap_after_successful_recovery() {
    let (mut link, control, id) = QuicLink::begin_catalog(subscribe_mode()).await;
    link.accept_catalog(control, Some(at(0, 2)));
    link.finish_catalog_fill(id, 0, &[0, 2]);
    let first = link.take_recovery(control);
    link.accept_fill(control, Some(at(0, 2)));
    link.send_catalog_object(GroupId(1), ObjectId(1), delta(1));
    assert!(link.received(control).is_empty());
    link.finish_catalog_fill(first, 0, &[0, 1, 2]);
    let second = link.take_recovery(control);
    assert_ne!(first, second);
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(0, 2)));
    assert_eq!(link.client.ingest.catalog_gap(), Some(at(1, 1)));
    link.accept_fill(control, Some(at(1, 1)));
    link.finish_catalog_fill(second, 1, &[0, 1]);
    assert_eq!(link.client.ingest.last_catalog_location(), Some(at(1, 1)));
    assert!(link.received(control).is_empty());
    let (stream, video) = link.video_subscription();
    link.accept_video(stream, video);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn publish_done_waits_for_media_held_behind_catalog_repair() {
    let (mut link, control, repair) = QuicLink::video_held_during_repair().await;
    let video = link.client.video_subscribe_request_id().unwrap();
    let media_control = link.video_stream.unwrap();
    link.end_video_stream(media_control, 2);
    assert!(!link.client.subscriptions_finished());
    assert!(link.client.poll_events().is_empty());
    link.accept_fill(control, Some(at(1, 2)));
    link.finish_catalog_fill(repair, 1, &[0, 1, 2]);
    let events = link.client.poll_events();
    assert_eq!(video_times(&events), [0, 33_000_000], "{events:?}");
    let Some(MoqClientEngineEvent::PublishDone {
        request_id,
        status_code: PublishDoneCode::TrackEnded,
        stream_count: 2,
    }) = events.last()
    else {
        panic!("{events:?}");
    };
    assert_eq!(*request_id, video);
    assert!(link.client.subscriptions_finished());
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn malformed_catalog_is_not_a_recoverable_gap() {
    let (mut link, control, _) = QuicLink::begin_catalog(subscribe_mode()).await;
    link.accept_catalog(control, None);
    link.send_catalog_snapshot(GroupId(0), Bytes::from_static(b"not a catalog"));
    let events = link.client.poll_events();
    assert!(
        matches!(events.as_slice(), [MoqClientEngineEvent::ObjectRejected { error, .. }]
        if matches!(error.as_ref(), ObjectFailure::Catalog(_))),
        "{events:?}"
    );
    assert!(link.client.protocol_failure().is_some());
    assert!(!link.client.fetches.pending());
    assert!(link.client.ingest.catalog_gap().is_none());
}

#[tokio::test]
async fn publish_done_reports_an_unresolved_object_stream_gap() {
    let mut link = QuicLink::subscribed_object_video().await;
    let video = link.client.video_subscribe_request_id().unwrap();
    let stream = link.video_stream.unwrap();
    link.send_video_object(1, 1);
    assert!(link.client.fetches.order.has_pending(video));
    assert!(link.client.poll_events().is_empty());

    link.end_video_stream(stream, 1);
    let events = link.client.poll_events();
    assert!(
        matches!(events.first(), Some(MoqClientEngineEvent::ProtocolError(_))),
        "{events:?}"
    );
    assert!(video_times(&events).is_empty());
    assert!(!link.client.fetches.order.has_pending(video));
    assert!(!link.client.can_accept_clean_upstream_eof());
    assert!(!link.client.subscriptions_finished());
}
