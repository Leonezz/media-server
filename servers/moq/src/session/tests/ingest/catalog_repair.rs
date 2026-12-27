//! The peer can deliver the FETCH stream, its FIN and the REQUEST_UPDATE
//! response independently on both kinds of catalog request.
use super::*;
use moq_formats::transport::messages::{RequestErrorMessage, RequestOkMessage, SubscribeOkMessage};

fn at(group: u64, object: u64) -> Location {
    Location {
        group: GroupId(group),
        object: ObjectId(object),
    }
}

fn document(object: u64) -> Bytes {
    if object == 0 {
        return catalog_bytes();
    }
    format!(
        r#"{{"generatedAt":{object},"deltaUpdate":[{{"op":"update","tracks":[{{"parentName":"video","bitrate":{}}}]}}]}}"#,
        400_000 + object
    ).into()
}

struct Catalog {
    session: Session,
    now: Instant,
    parent: RequestId,
    stream: StreamId,
}

impl Catalog {
    async fn open(namespace: bool, largest: Option<Location>) -> Self {
        let mut session = Session::with_auth(
            AdmissionService::local_development(),
            vec![SetupOption::MaxRequestUpdates(4)],
        )
        .await;
        let now = Instant::now();
        let mut parameters: Vec<_> = largest
            .into_iter()
            .map(MessageParameter::LargestObject)
            .collect();
        if namespace {
            let (_, actions) = session.request_at(now, announce(0, "a")).await;
            let [
                Action::OpenBiRequestStream {
                    request_id: parent, ..
                },
            ] = actions.as_slice()
            else {
                panic!("expected a catalog subscription")
            };
            let stream = StreamId::new(Side::Server, Dir::Bi, 0);
            session.engine.register_opened_bi_stream(*parent, stream);
            let mut link = Self {
                session,
                now,
                parent: *parent,
                stream,
            };
            link.respond(Message::SubscribeOk(SubscribeOkMessage {
                track_alias: TrackAlias(1),
                parameters,
                track_properties: vec![],
            }))
            .await;
            link
        } else {
            let Message::Publish(mut request) = publish_named(0, "a", "catalog", 1) else {
                unreachable!()
            };
            if largest.is_some() {
                parameters.push(MessageParameter::LocationFilter(LocationFilter::NextObject));
                parameters.push(MessageParameter::FillParameters(vec![
                    MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups: 1 }),
                ]));
            }
            request.parameters = parameters;
            let parent = request.request_id;
            let (reply, _) = session.request_at(now, Message::Publish(request)).await;
            assert!(matches!(reply, Message::RequestOk(_)), "{reply:?}");
            Self {
                session,
                now,
                parent,
                stream: request_stream(parent),
            }
        }
    }

    async fn dispatch(&mut self) {
        let poll = self.session.engine.poll();
        assert!(poll.failure.is_none(), "{:?}", poll.failure);
        assert!(
            !poll.actions.iter().any(|a| matches!(
                a,
                Action::WriteStream { .. } | Action::OpenBiRequestStream { .. }
            )),
            "{:?}",
            poll.actions
        );
        for event in poll.events {
            inbound(&mut self.session, self.now, event).await;
        }
    }

    async fn respond(&mut self, message: Message) {
        self.session.engine.handle_bi_stream_data(
            self.stream,
            &message.encode_to_bytes().unwrap(),
            false,
        );
        self.dispatch().await;
    }

    async fn acknowledge(&mut self, largest: Option<Location>) {
        self.respond(Message::RequestOk(RequestOkMessage {
            parameters: largest
                .into_iter()
                .map(MessageParameter::LargestObject)
                .collect(),
            ..Default::default()
        }))
        .await;
    }

    async fn live(&mut self, group: u64, object: u64) {
        push_inbound_object(
            &mut self.session,
            self.now,
            self.parent,
            "a",
            "catalog",
            TrackAlias(1),
            group,
            object,
            vec![],
            document(object),
        )
        .await;
    }

    async fn fill(
        &mut self,
        request_id: RequestId,
        group: u64,
        objects: &[u64],
        fin: bool,
    ) -> StreamId {
        let mut buf = BytesMut::new();
        let mut writer = wire_codec::ByteWriter::new(&mut buf);
        FetchHeader { request_id }.encode(&mut writer).unwrap();
        let mut state = FetchStreamState::new(GroupOrder::Ascending);
        for &object in objects {
            state
                .encode(
                    &FetchObjectRecord::Object {
                        group_id: GroupId(group),
                        object_id: ObjectId(object),
                        subgroup_id: Some(SubgroupId(0)),
                        publisher_priority: Default::default(),
                        properties: vec![],
                        payload: document(object),
                    },
                    &mut writer,
                )
                .unwrap();
        }
        let stream = StreamId::new(Side::Client, Dir::Uni, request_id.0 + 1);
        self.session
            .engine
            .handle_uni_stream_data(stream, &buf, fin);
        self.dispatch().await;
        stream
    }

    fn take_repair(&mut self) -> RequestId {
        let actions = self.session.engine.poll().actions;
        let [
            Action::WriteStream {
                stream_id,
                bytes,
                fin: false,
            },
        ] = actions.as_slice()
        else {
            panic!("expected one catalog repair, received {actions:?}")
        };
        assert_eq!(self.stream, *stream_id);
        let Message::RequestUpdate(update) = Message::decode_exact(bytes.clone()).unwrap() else {
            panic!("expected REQUEST_UPDATE")
        };
        assert_ne!(self.parent, update.request_id);
        assert_eq!(
            update.parameters,
            [MessageParameter::FillParameters(vec![
                MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups: 1 })
            ])]
        );
        assert!(self.session.bindings.next_ingest_expiry().is_some());
        update.request_id
    }

    fn take_video_subscription(&mut self) {
        let actions = self.session.engine.poll().actions;
        let [Action::OpenBiRequestStream { initial_bytes, .. }] = actions.as_slice() else {
            panic!("expected a single video subscription, got {actions:?}")
        };
        assert!(
            matches!(Message::decode_exact(initial_bytes.clone()).unwrap(),
            Message::Subscribe(req) if req.track == track("a","video"))
        );
    }

    fn assert_recovered(&mut self) {
        assert!(self.session.engine.poll().actions.is_empty());
        assert!(!self.session.engine.is_closed());
        assert!(self.session.bindings.next_ingest_expiry().is_none());
    }

    async fn gap(&mut self) -> RequestId {
        self.live(0, 0).await;
        if self.stream.initiator() == Side::Server {
            self.take_video_subscription();
        }
        self.live(0, 2).await;
        self.take_repair()
    }
}

#[tokio::test]
async fn update_reuses_the_catalog_request_and_handles_fin_before_ok() {
    for namespace in [false, true] {
        let mut link = Catalog::open(namespace, None).await;
        let repair = link.gap().await;
        let before = received_catalog_count(&link.session);
        link.live(0, 3).await;
        link.fill(repair, 0, &[0, 1, 2], true).await;
        assert_eq!(received_catalog_count(&link.session), before);
        assert!(link.session.engine.poll().actions.is_empty());
        link.acknowledge(Some(at(0, 2))).await;
        assert_eq!(received_catalog_count(&link.session), before + 4);
        link.assert_recovered();

        // An independent gap gets its own ID and can complete in the opposite order.
        link.live(1, 1).await;
        let next = link.take_repair();
        assert_ne!(next, repair);
        link.acknowledge(Some(at(1, 1))).await;
        link.fill(next, 1, &[0, 1], true).await;
        link.assert_recovered();
        link.session.bindings.close().await;
    }
}

#[tokio::test]
async fn short_fill_waits_for_its_end_and_freezes_track_selection() {
    for namespace in [false, true] {
        let mut link = Catalog::open(namespace, Some(at(0, 2))).await;
        let stream = link.fill(link.parent, 0, &[0, 1], false).await;
        assert!(link.session.engine.poll().actions.is_empty());
        link.session
            .engine
            .handle_uni_stream_data(stream, &[], true);
        link.dispatch().await;
        let repair = link.take_repair();
        link.acknowledge(Some(at(0, 2))).await;
        let stream = link.fill(repair, 0, &[0, 1, 2], false).await;
        assert!(
            link.session.engine.poll().actions.is_empty(),
            "selection must wait for FIN"
        );
        link.session
            .engine
            .handle_uni_stream_data(stream, &[], true);
        link.dispatch().await;
        if namespace {
            link.take_video_subscription();
        }
        link.assert_recovered();
        link.session.bindings.close().await;
    }
}

#[tokio::test]
async fn newer_live_snapshot_can_replace_a_gapped_initial_fill() {
    let mut link = Catalog::open(true, Some(at(0, 2))).await;
    let stream = link.fill(link.parent, 0, &[0, 2], false).await;
    link.live(1, 0).await;
    assert!(link.session.engine.poll().actions.is_empty());
    link.session
        .engine
        .handle_uni_stream_data(stream, &[], true);
    link.dispatch().await;
    link.take_video_subscription();
    link.assert_recovered();
    link.session.bindings.close().await;
}

impl Catalog {
    fn assert_failed(&mut self) {
        let actions = self.session.engine.poll().actions;
        assert!(self.session.engine.is_closed(), "{actions:?}");
        assert!(
            actions.iter().any(|action| matches!(action,
                Action::CloseSession { reason, .. } if reason.starts_with("MSF catalog")
            )),
            "{actions:?}"
        );
        assert!(
            !actions.iter().any(|action| matches!(
                action,
                Action::OpenBiRequestStream { .. } | Action::WriteStream { .. }
            )),
            "no retry after a failed repair: {actions:?}"
        );
        assert!(self.session.bindings.next_ingest_expiry().is_none());
    }
}

#[tokio::test]
async fn a_repair_cannot_restart_on_abort_short_tail_or_empty_window() {
    for largest in [None, Some(at(0, 2)), Some(at(0, 3))] {
        let mut link = Catalog::open(false, None).await;
        let repair = link.gap().await;
        link.acknowledge(largest).await;
        match largest {
            None => {}
            Some(end) if end.object == ObjectId(2) => {
                let stream = link.fill(repair, 0, &[0, 1], false).await;
                link.session
                    .engine
                    .handle_stream_reset(stream, StreamResetErrorCode::InternalError);
                link.dispatch().await;
            }
            Some(_) => {
                // The repair covered the original gap, but not its own promised tail.
                link.fill(repair, 0, &[0, 1, 2], true).await;
            }
        }
        link.assert_failed();
        link.session.bindings.close().await;
    }
}

#[tokio::test]
async fn a_rejected_or_cancelled_repair_discards_early_fetch_data() {
    for rejected in [true, false] {
        let mut link = Catalog::open(false, None).await;
        let repair = link.gap().await;
        link.fill(repair, 0, &[0, 1, 2], true).await;
        if rejected {
            link.respond(Message::RequestError(RequestErrorMessage {
                error_code: RequestErrorCode::NotSupported,
                retry_interval_ms: None,
                reason_phrase: String::new(),
                details: vec![],
            }))
            .await;
        } else {
            link.session
                .engine
                .handle_stream_reset(link.stream, StreamResetErrorCode::Cancelled);
            link.dispatch().await;
        }
        link.assert_failed();
        assert!(link.session.bindings.ingest().is_none());
        link.session.bindings.close().await;
    }
}

#[tokio::test]
async fn a_repair_has_one_deadline_for_the_reply_and_its_stream() {
    for early in [true, false] {
        let mut link = Catalog::open(true, None).await;
        let repair = link.gap().await;
        let deadline = link.session.bindings.next_ingest_expiry().unwrap();
        link.now = deadline - Duration::from_millis(1);
        if early {
            link.fill(repair, 0, &[0, 1, 2], true).await;
        } else {
            link.acknowledge(Some(at(0, 2))).await;
            link.fill(repair, 0, &[0, 1], false).await;
        }
        assert_eq!(link.session.bindings.next_ingest_expiry(), Some(deadline));
        assert!(!link.session.engine.is_closed());
        link.session
            .bindings
            .expire_pending_ingest(&mut link.session.engine, deadline);
        link.assert_failed();
        link.session.bindings.close().await;
    }
}

#[tokio::test]
async fn a_repair_caps_early_live_and_fetch_objects_together() {
    let mut link = Catalog::open(false, None).await;
    let repair = link.gap().await;
    link.fill(repair, 0, &[0, 1], true).await;
    for index in 0..moq_adapter::ingest::DEFAULT_MAX_PENDING_OBJECTS - 2 {
        link.live(0, 3 + index as u64).await;
    }
    assert!(!link.session.engine.is_closed());
    link.live(1, 0).await;
    link.assert_failed();
    link.session.bindings.close().await;
}

#[tokio::test]
async fn a_catalog_gap_holds_media_and_cancellation_revokes_buffered_objects() {
    use stream_center::{events::SubscribeRequest as CenterSubscribe, stream_source::PlayProtocol};

    for (cancelled, ended) in [(true, false), (false, true), (false, false)] {
        let mut link = Catalog::open(false, None).await;
        let repair = link.gap().await;
        let id = RequestId(2);
        let session = &mut link.session;
        assert!(matches!(
            session
                .request_at(link.now, publish_named(id.0, "a", "video", 2))
                .await
                .0,
            Message::RequestOk(_)
        ));
        let key = session.bindings.ingest().unwrap().publication.key().clone();
        let mut subscriber = session
            .center
            .subscribe(CenterSubscribe::current(
                PlayProtocol::MoQ,
                key.stream_id.clone(),
                stream_types::PlaybackOptions::default(),
            ))
            .await
            .unwrap();
        let received_video = |session: &Session| {
            session
                .bindings
                .ingest()
                .unwrap()
                .snapshots()
                .find(|t| t.name == "video")
                .map_or(0, |track| track.objects_total)
        };
        push_inbound_object(
            session,
            link.now,
            id,
            "a",
            "video",
            TrackAlias(2),
            0,
            0,
            vec![LocProperty::Timestamp(0)],
            vp8_sample(b"held media"),
        )
        .await;
        assert_eq!(received_video(session), 0);
        assert!(
            session
                .center
                .describe(&key.stream_id)
                .await
                .unwrap()
                .video_config
                .is_none()
        );
        if cancelled {
            session
                .engine
                .handle_stream_reset(request_stream(id), StreamResetErrorCode::Cancelled);
            link.dispatch().await;
        } else if ended {
            inbound(
                session,
                link.now,
                MoqtSessionEvent::PublishDone {
                    request_id: id,
                    status_code: PublishDoneCode::TrackEnded,
                    stream_count: 1,
                },
            )
            .await;
        }
        link.acknowledge(Some(at(0, 2))).await;
        link.fill(repair, 0, &[0, 1, 2], true).await;
        link.assert_recovered();
        assert_eq!(
            received_video(&link.session),
            u64::from(!cancelled && !ended)
        );
        link.session.bindings.close().await;
        let mut config = false;
        let mut samples = 0;
        while let Some(frame) = subscriber.recv().await.unwrap() {
            match frame {
                MediaFrame::VideoConfig { .. } => config = true,
                MediaFrame::Video { .. } => {
                    assert!(config);
                    samples += 1;
                }
                _ => {}
            }
        }
        assert_eq!(config, !cancelled);
        assert_eq!(samples, usize::from(!cancelled));
    }
}

#[tokio::test]
async fn a_new_live_catalog_retires_transient_tracks_before_subscribing() {
    let mut link = Catalog::open(true, Some(at(0, 2))).await;
    let stream = link.fill(link.parent, 0, &[0, 1, 2], false).await;
    push_inbound_object(
        &mut link.session,
        link.now,
        link.parent,
        "a",
        "catalog",
        TrackAlias(1),
        1,
        0,
        vec![],
        Bytes::from_static(br#"{"version":"draft-02","tracks":[]}"#),
    )
    .await;
    assert!(link.session.engine.poll().actions.is_empty());
    link.session
        .engine
        .handle_uni_stream_data(stream, &[], true);
    link.dispatch().await;
    link.assert_recovered();
    let key = link.session.bindings.ingest().unwrap().publication.key();
    let description = link.session.center.describe(&key.stream_id).await.unwrap();
    assert!(description.video_config.is_none());
    assert!(description.snapshot.video.codec().is_none());
    link.session.bindings.close().await;
}

#[tokio::test]
async fn a_withdrawn_namespace_releases_its_in_flight_repair() {
    let mut link = Catalog::open(true, None).await;
    let repair = link.gap().await;
    link.fill(repair, 0, &[0, 1], false).await;
    link.session.engine.handle_stream_reset(
        request_stream(RequestId(0)),
        StreamResetErrorCode::Cancelled,
    );
    link.dispatch().await;
    assert!(!link.session.engine.is_closed());
    assert!(link.session.bindings.ingest().is_none());
    assert!(link.session.bindings.next_ingest_expiry().is_none());
    assert!(!link.session.engine.cancel_fill(repair));
    link.session.bindings.close().await;
}

#[tokio::test]
async fn no_update_credit_closes_a_gapped_catalog_without_falling_back() {
    let mut session = Session::with_auth(
        AdmissionService::local_development(),
        vec![SetupOption::MaxRequestUpdates(1)],
    )
    .await;
    let now = Instant::now();
    session
        .request_at(now, publish_named(0, "a", "catalog", 1))
        .await;
    let parent = RequestId(0);
    let mut link = Catalog {
        session,
        now,
        parent,
        stream: request_stream(parent),
    };
    link.live(0, 0).await;
    assert!(
        link.session
            .engine
            .send_request_update(parent, vec![MessageParameter::Paused(false)])
            .unwrap()
            .is_some()
    );
    let _ = link.session.engine.poll();
    link.live(0, 2).await;
    link.assert_failed();
    link.session.bindings.close().await;
}
