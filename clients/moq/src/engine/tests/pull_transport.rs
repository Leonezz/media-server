mod catalog_recovery;

use moq_formats::transport::{
    data_streams::{
        FetchHeader, FetchObjectRecord, FetchRangeKind, FetchStreamState, SubgroupHeader,
        SubgroupIdMode, SubgroupObjectRecord, UniStreamHeader,
    },
    error_codes::StreamResetErrorCode,
    messages::{RequestErrorMessage, RequestOkMessage, RequestStreamMessage, SubscribeOkMessage},
    params::SetupOption,
};
use moq_quinn_proto::{Dir, StreamId, VarInt};
use wire_codec::{ByteWriter, WireDecode, WireEncode, WireEncodeWith};

use super::{transport::QuicLink, *};

fn subscribe_mode() -> MoqSessionMode {
    MoqSessionMode::PullSubscribe {
        want_video: true,
        want_audio: false,
        filter: LocationFilter::NextObject,
        fill: Some(LocationFilter::RelativeStart { groups: 1 }),
        group_order: None,
    }
}

fn latest_group(track_name: &str) -> MoqSessionMode {
    MoqSessionMode::PullFetch {
        track_name: track_name.into(),
        range: MoqFetchRange::LatestGroup,
        group_order: GroupOrder::Descending,
    }
}

fn fetch_records(records: &[FetchObjectRecord]) -> Bytes {
    let mut bytes = BytesMut::new();
    let mut writer = ByteWriter::new(&mut bytes);
    let mut state = FetchStreamState::new(GroupOrder::Ascending);
    for record in records {
        state.encode(record, &mut writer).unwrap();
    }
    bytes.freeze()
}

fn video_record(group: u64, object: u64, payload: Bytes) -> FetchObjectRecord {
    FetchObjectRecord::Object {
        group_id: GroupId(group),
        subgroup_id: Some(SubgroupId(0)),
        object_id: ObjectId(object),
        publisher_priority: Default::default(),
        properties: vec![LocProperty::Timestamp((group + object) * 33_000)],
        payload,
    }
}

impl QuicLink {
    async fn with_video_catalog() -> Self {
        Self::with_video_catalog_mode(subscribe_mode(), Vec::new()).await
    }

    async fn with_video_catalog_mode(mode: MoqSessionMode, options: Vec<SetupOption>) -> Self {
        let mut link = QuicLink::before_setup_mode(mode).await;
        link.setup_with_options(options);
        assert!(!link.client.is_subscribe_setup_completed());
        assert!(!link.client.can_accept_clean_upstream_eof());

        // Accept SUBSCRIBE("catalog") on request 0 and deliver MSF catalog snapshot.
        let cat_bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Subscribe(cat_req) =
            RequestStreamMessage::decode_exact(link.received(cat_bi)).unwrap()
        else {
            panic!("expected catalog SUBSCRIBE");
        };
        assert_eq!(
            cat_req.track,
            FullTrackName::new(link.client.namespace.clone(), "catalog")
        );
        assert_eq!(cat_req.filter(), LocationFilter::NextObject);
        assert_eq!(
            cat_req.fill_parameters(),
            Some(
                [MessageParameter::LocationFilter(
                    LocationFilter::RelativeStart { groups: 1 }
                )]
                .as_slice()
            )
        );
        link.write(
            cat_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                track_properties: Vec::new(),
                track_alias: TrackAlias(1),
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );

        let mut egress = MoqEgressEngine::new(2);
        let _ = egress
            .push_frame(
                link.now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Default::default())),
                    layer_id: None,
                },
            )
            .unwrap();
        let cat_obj = egress
            .latest_cached_group(MoqStandardTrackKind::Catalog)
            .into_iter()
            .next()
            .unwrap();
        link.send_catalog_snapshot(cat_obj.group_id, cat_obj.payload);
        link
    }

    fn send_catalog_snapshot(&mut self, group_id: GroupId, payload: Bytes) {
        self.send_catalog_object(group_id, ObjectId(0), payload);
    }

    fn send_catalog_object(&mut self, group_id: GroupId, object_id: ObjectId, payload: Bytes) {
        let cat_uni = self.peer.streams().open(Dir::Uni).unwrap();
        let mut cat_wire = UniStreamHeader::Subgroup(SubgroupHeader {
            track_alias: TrackAlias(1),
            group_id,
            subgroup_id_mode: SubgroupIdMode::Zero,
            publisher_priority: Some(MoqStandardTrackKind::Catalog.default_publisher_priority()),
            has_properties: false,
            end_of_group_on_fin: true,
            first_object: false,
        })
        .encode_to_bytes()
        .unwrap()
        .to_vec();
        cat_wire.extend_from_slice(
            &SubgroupObjectRecord {
                object_id_delta: object_id.0,
                properties: Vec::new(),
                status: ObjectStatus::Normal,
                payload,
            }
            .encode_with_to_bytes(false)
            .unwrap(),
        );
        self.write(cat_uni, cat_wire.into());
        self.peer.send_stream(cat_uni).finish().unwrap();
        self.exchange();
    }

    fn take_request(&mut self) -> (StreamId, RequestStreamMessage) {
        let stream = self.peer.streams().accept(Dir::Bi).expect("request stream");
        let message = RequestStreamMessage::decode_exact(self.received(stream)).unwrap();
        (stream, message)
    }

    fn take_status(&mut self, track_name: &str) -> (StreamId, RequestId) {
        let (stream, RequestStreamMessage::TrackStatus(request)) = self.take_request() else {
            panic!("expected TRACK_STATUS");
        };
        assert_eq!(
            request.track,
            FullTrackName::new(self.client.namespace.clone(), track_name)
        );
        assert!(!request.include_properties());
        assert!(self.peer.streams().accept(Dir::Bi).is_none());
        assert!(self.client.pending_setup().is_some());
        (stream, request.request_id)
    }

    fn video_subscription(&mut self) -> (StreamId, RequestId) {
        // Catalog arrived and SUBSCRIBE("video") is in flight, awaiting SUBSCRIBE_OK:
        assert!(!self.client.is_subscribe_setup_completed());
        assert!(!self.client.can_accept_clean_upstream_eof());

        let vid_bi = self.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Subscribe(vid_req) =
            RequestStreamMessage::decode_exact(self.received(vid_bi)).unwrap()
        else {
            panic!("expected video SUBSCRIBE");
        };
        assert_eq!(
            vid_req.track,
            FullTrackName::new(self.client.namespace.clone(), "video")
        );
        assert_eq!(vid_req.filter(), LocationFilter::NextObject);
        assert_eq!(vid_req.group_order(), None);
        assert_eq!(
            vid_req.fill_parameters(),
            Some(
                [MessageParameter::LocationFilter(
                    LocationFilter::RelativeStart { groups: 1 }
                )]
                .as_slice()
            )
        );
        self.video_stream = Some(vid_bi);
        (vid_bi, vid_req.request_id)
    }

    async fn subscribed_video() -> Self {
        let mut link = Self::with_video_catalog().await;
        let (vid_bi, video_id) = link.video_subscription();
        link.accept_video(vid_bi, video_id);
        assert!(link.client.is_subscribe_setup_completed());
        assert!(link.client.can_accept_clean_upstream_eof());
        link
    }

    fn accept_video(&mut self, vid_bi: StreamId, video_id: RequestId) {
        self.accept_video_at(vid_bi, video_id, None);
    }

    fn accept_video_at(
        &mut self,
        vid_bi: StreamId,
        video_id: RequestId,
        largest: Option<Location>,
    ) {
        assert_eq!(self.client.video_subscribe_request_id(), Some(video_id));
        self.video_stream = Some(vid_bi);
        self.write(
            vid_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                track_alias: TrackAlias(2),
                parameters: largest
                    .into_iter()
                    .map(MessageParameter::LargestObject)
                    .collect(),
                track_properties: MoqStandardTrackKind::Video.track_properties(true),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        assert!(self.send_to_client());
        self.exchange();
    }

    fn resubscribe_video(&mut self) -> (StreamId, RequestId) {
        self.resubscribe_video_with_id(RequestId(4))
    }

    fn resubscribe_video_with_id(&mut self, expected: RequestId) -> (StreamId, RequestId) {
        self.client.select_video_track(self.now, "missing");
        self.client.select_video_track(self.now, "video");
        self.exchange();
        let bi = self.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Subscribe(req) =
            RequestStreamMessage::decode_exact(self.received(bi)).unwrap()
        else {
            panic!("expected a second video SUBSCRIBE");
        };
        assert_eq!(req.track.name, "video");
        assert_eq!(req.request_id, expected);
        (bi, req.request_id)
    }

    fn open_video(&mut self, group: u64) -> StreamId {
        let vid_uni = self.peer.streams().open(Dir::Uni).unwrap();
        let vid_hdr = UniStreamHeader::Subgroup(SubgroupHeader {
            track_alias: TrackAlias(2),
            group_id: GroupId(group),
            subgroup_id_mode: SubgroupIdMode::Zero,
            publisher_priority: Some(MoqStandardTrackKind::Video.default_publisher_priority()),
            has_properties: true,
            end_of_group_on_fin: false,
            first_object: false,
        })
        .encode_to_bytes()
        .unwrap();
        self.write(vid_uni, vid_hdr);
        self.exchange();
        assert!(!self.client.can_accept_clean_upstream_eof());

        vid_uni
    }
    async fn subscribed_object_video() -> Self {
        let mut link = Self::subscribed_video().await;
        link.send_catalog_snapshot(
            GroupId(1),
            Bytes::from_static(
                br#"{"version":"draft-02","tracks":[
            {"name":"video","isLive":true,"packaging":"loc","codec":"vp8","role":"video",
             "packagingMetadata":"streamMapping=object","framerate":30,"bitrate":600000}]}"#,
            ),
        );
        link.client.poll_events();
        link
    }

    fn send_video_object(&mut self, group: u64, object: u64) {
        let stream = self.peer.streams().open(Dir::Uni).unwrap();
        let header = UniStreamHeader::Subgroup(SubgroupHeader {
            track_alias: TrackAlias(2),
            group_id: GroupId(group),
            subgroup_id_mode: SubgroupIdMode::FirstObjectId,
            publisher_priority: Some(MoqStandardTrackKind::Video.default_publisher_priority()),
            has_properties: true,
            end_of_group_on_fin: false,
            first_object: false,
        });
        let record = SubgroupObjectRecord {
            object_id_delta: object,
            properties: vec![LocProperty::Timestamp(object * 33_000)],
            status: ObjectStatus::Normal,
            payload: make_synthetic_vp8_keyframe(),
        };
        self.write(stream, header.encode_to_bytes().unwrap());
        self.write(stream, record.encode_with_to_bytes(true).unwrap());
        self.peer.send_stream(stream).finish().unwrap();
        self.exchange();
    }

    fn send_keyframe(&mut self, group: u64) {
        let stream = self.open_video(group);
        let record = SubgroupObjectRecord {
            object_id_delta: 0,
            properties: vec![LocProperty::Timestamp(group * 33_000)],
            status: ObjectStatus::Normal,
            payload: make_synthetic_vp8_keyframe(),
        }
        .encode_with_to_bytes(true)
        .unwrap();
        self.write(stream, record);
        self.peer.send_stream(stream).finish().unwrap();
        self.exchange();
    }

    fn start_video_fill(&mut self) -> (StreamId, RequestId) {
        self.start_video_fill_with(LocationFilter::RelativeStart { groups: 1 })
    }

    fn start_video_fill_with(&mut self, filter: LocationFilter) -> (StreamId, RequestId) {
        self.start_video_fill_ordered(filter, GroupOrder::Ascending)
    }

    fn start_video_fill_ordered(
        &mut self,
        filter: LocationFilter,
        order: GroupOrder,
    ) -> (StreamId, RequestId) {
        let track = FullTrackName::new(self.client.namespace.clone(), "video");
        let id = self
            .client
            .request_fill(self.now, &track, filter, Some(order))
            .unwrap();
        self.exchange();
        let stream = self.video_stream.unwrap();
        let RequestStreamMessage::RequestUpdate(update) =
            RequestStreamMessage::decode_exact(self.received(stream)).unwrap()
        else {
            panic!("expected subscription update")
        };
        assert_eq!(update.request_id, id);
        assert_eq!(
            update.fill_parameters(),
            Some(
                [
                    MessageParameter::LocationFilter(filter),
                    MessageParameter::GroupOrder(order)
                ]
                .as_slice()
            )
        );
        assert!(self.peer.streams().accept(Dir::Bi).is_none());
        (stream, id)
    }

    fn accept_fill(&mut self, stream: StreamId, largest: Option<Location>) {
        self.write(
            stream,
            RequestStreamMessage::RequestOk(RequestOkMessage {
                parameters: largest
                    .into_iter()
                    .map(MessageParameter::LargestObject)
                    .collect(),
                track_properties: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        assert!(self.send_to_client());
        self.exchange();
    }

    fn finish_request_ok(&mut self, stream: StreamId, largest: Option<Location>) {
        self.write(
            stream,
            RequestStreamMessage::RequestOk(RequestOkMessage {
                parameters: largest
                    .into_iter()
                    .map(MessageParameter::LargestObject)
                    .collect(),
                track_properties: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        self.peer.send_stream(stream).finish().unwrap();
        assert!(self.send_to_client());
        self.exchange();
    }

    fn open_fill(&mut self, request_id: RequestId) -> StreamId {
        let stream = self.peer.streams().open(Dir::Uni).unwrap();
        self.write(
            stream,
            FetchHeader { request_id }.encode_to_bytes().unwrap(),
        );
        self.exchange();
        stream
    }
}

#[tokio::test]
async fn resubscribe_drops_old_partial_group_and_replays_new_early_group_only_after_accept() {
    let mut link = QuicLink::subscribed_video().await;
    let old = link.open_video(1);
    let record = SubgroupObjectRecord {
        object_id_delta: 0,
        properties: vec![LocProperty::Timestamp(33_000)],
        status: ObjectStatus::Normal,
        payload: make_synthetic_vp8_keyframe(),
    }
    .encode_with_to_bytes(true)
    .unwrap();
    link.write(old, record.slice(..record.len() - 1));
    link.exchange();
    // Hold the last byte in flight. The replacement uses the same name and alias.
    link.write(old, record.slice(record.len() - 1..));
    link.peer.send_stream(old).finish().unwrap();
    let _ = link.client.poll_events();
    let (bi, request) = link.resubscribe_video();
    let has_picture = |event: &MoqClientEngineEvent| matches!(event, MoqClientEngineEvent::Frame(item) if item.frame.is_video_key_frame());
    assert!(!link.client.poll_events().iter().any(has_picture));
    link.send_keyframe(2);
    assert!(!link.client.poll_events().iter().any(has_picture));
    assert!(!link.client.can_accept_clean_upstream_eof());
    link.accept_video(bi, request);
    let events = link.client.poll_events();
    assert_eq!(
        events.iter().filter(|event| has_picture(event)).count(),
        1,
        "{events:?}"
    );
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn cancellation_of_repeated_unfinished_subgroups_releases_receive_state() {
    let mut link = QuicLink::subscribed_video().await;
    let header = UniStreamHeader::Subgroup(SubgroupHeader {
        track_alias: TrackAlias(88),
        group_id: GroupId(0),
        subgroup_id_mode: SubgroupIdMode::Zero,
        publisher_priority: Some(MoqStandardTrackKind::Video.default_publisher_priority()),
        has_properties: false,
        end_of_group_on_fin: false,
        first_object: false,
    })
    .encode_to_bytes()
    .unwrap();
    // More than the concurrent stream budget, but only one stream at a time.
    // A real Quinn receiver stops reading after STOP_SENDING and never reports
    // the corresponding RESET as a readable stream to the application.
    for _ in 0..1025 {
        let sid = link.peer.streams().open(Dir::Uni).unwrap();
        link.write(sid, header.clone());
        link.exchange();
        assert!(!link.client.driver.moqt().unwrap().is_closed());
        assert!(link.peer.send_stream(sid).stopped().unwrap().is_some());
        link.peer
            .send_stream(sid)
            .reset(VarInt::from_u32(0))
            .unwrap();
        link.now += Duration::from_millis(5);
        link.peer.handle_timeout(link.now);
        link.client.handle_timeout(link.now);
        link.exchange();
    }
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn expired_runtime_subscribe_cannot_be_accepted_by_a_late_packet() {
    let mut link = QuicLink::subscribed_video().await;
    let (bi, request) = link.resubscribe_video();
    let _ = link.client.poll_events();
    link.now += MoqtEngineConfig::default().setup_timeout + Duration::from_millis(1);
    link.accept_video(bi, request);
    assert_eq!(
        link.client.protocol_failure(),
        Some("SUBSCRIBE response timeout")
    );
    assert!(
        !link
            .client
            .poll_events()
            .iter()
            .any(|event| matches!(event, MoqClientEngineEvent::VideoTrack { active: true }))
    );
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn missing_layer_keeps_one_deadline_across_retries_and_expiry_precedes_control() {
    let mut link = QuicLink::subscribed_video().await;
    let timeout = MoqtEngineConfig::default().setup_timeout;
    link.client.select_video_track(link.now, "missing");
    link.client
        .select_video_track(link.now + timeout / 2, "missing");
    assert!(!link.client.can_accept_clean_upstream_eof());
    link.client.select_video_track(link.now + timeout, "video");
    assert_eq!(
        link.client.protocol_failure(),
        Some("SUBSCRIBE response timeout")
    );
    assert!(link.client.video_subscribe_request_id().is_none());
}

#[tokio::test]
async fn malformed_control_reaches_the_client_once_before_the_close() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    let control = link.peer.streams().open(Dir::Uni).unwrap();
    // SETUP with a bounded body that ends in the middle of a key/value pair.
    let mut bytes = BytesMut::new();
    let mut writer = ByteWriter::new(&mut bytes);
    writer.write_vi64(moq_formats::transport::messages::MSG_SETUP);
    writer.write_vi64(1);
    writer.write_vi64(8);
    link.write(control, bytes.freeze());
    assert!(link.send_to_client());
    let events = link.client.poll_events();
    let [
        MoqClientEngineEvent::ProtocolError(cause),
        MoqClientEngineEvent::Closed(ConnectionClose::Local(_)),
    ] = events.as_slice()
    else {
        panic!("expected exactly one failure and the terminal code, got {events:?}");
    };
    let error = MoqClientError::Proto(cause.clone());
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "wire.unexpected_eof");
    assert_eq!(report.frames()[0].operation(), "moq.control");
    assert!(yams_diagnostics::find_source::<moq_formats::errors::MoqFormatError>(&error).is_some());
    link.client.drive(link.now);
    assert!(link.client.poll_events().is_empty());
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn only_the_agreed_success_close_can_finish_a_ready_stream() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    link.peer.close(
        link.now,
        VarInt::from_u32(0),
        Bytes::from_static(b"upstream_ended"),
    );
    assert!(link.send_to_client());
    assert!(link.client.can_accept_clean_upstream_eof());
    assert!(matches!(
        link.client.poll_events().as_slice(),
        [MoqClientEngineEvent::Closed(ConnectionClose::UpstreamEnded)]
    ));
}

#[tokio::test]
async fn upstream_end_cannot_overtake_a_counted_but_unseen_subgroup() {
    use moq_formats::transport::messages::PublishDoneMessage;

    async fn awaiting_subgroup(status_code: PublishDoneCode) -> QuicLink {
        let mut link = QuicLink::subscribed_video().await;
        let stream = link.video_stream.unwrap();
        let _ = link.client.poll_events();
        link.write(
            stream,
            RequestStreamMessage::PublishDone(PublishDoneMessage {
                status_code,
                stream_count: 1,
                reason_phrase: String::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        link.peer.send_stream(stream).finish().unwrap();
        link.exchange();
        assert!(link.client.poll_events().is_empty());
        assert!(!link.client.subscriptions_finished());
        link
    }

    // Both a pending failure and an incomplete success must survive the
    // response FIN, even when no data stream has opened yet.
    for status in [
        PublishDoneCode::ExpiredAuthToken,
        PublishDoneCode::TrackEnded,
    ] {
        let mut link = awaiting_subgroup(status).await;
        link.peer.close(
            link.now,
            VarInt::from_u32(0),
            Bytes::from_static(b"upstream_ended"),
        );
        assert!(link.send_to_client());
        assert!(matches!(
            link.client.poll_events().as_slice(),
            [MoqClientEngineEvent::Closed(ConnectionClose::UpstreamEnded)]
        ));
        assert!(!link.client.can_accept_clean_upstream_eof(), "{status:?}");
    }

    // The normal delivery timeout still settles a missing stream.
    let mut link = awaiting_subgroup(PublishDoneCode::TrackEnded).await;
    assert!(!link.client.can_accept_clean_upstream_eof());
    link.now = link.client.driver.moqt().unwrap().next_timeout().unwrap();
    link.client.handle_timeout(link.now);
    assert!(link.client.subscriptions_finished());
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn a_peer_close_keeps_the_number_and_discards_the_phrase() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    link.peer.close(
        link.now,
        VarInt::from_u32(7),
        Bytes::from_static(b"PRIVATE"),
    );
    assert!(link.send_to_client());
    let events = link.client.poll_events();
    assert!(matches!(
        events.as_slice(),
        [MoqClientEngineEvent::Closed(
            ConnectionClose::PeerApplication(7)
        )]
    ));
    assert!(!format!("{events:?}").contains("PRIVATE"));
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn missing_layer_rejects_an_early_upstream_end() {
    let mut link = QuicLink::subscribed_video().await;
    link.client.select_video_track(link.now, "missing");
    link.peer.close(
        link.now,
        VarInt::from_u32(0),
        Bytes::from_static(b"upstream_ended"),
    );
    assert!(link.send_to_client());
    assert!(link.client.poll_events().iter().any(|event| matches!(
        event,
        MoqClientEngineEvent::Closed(ConnectionClose::UpstreamEnded)
    )));
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn expired_fill_cannot_be_revived_by_late_response_or_final_data() {
    for response_pending in [true, false] {
        let mut link = QuicLink::subscribed_video().await;
        let _ = link.client.poll_events();
        let (bi, id) = link.start_video_fill();
        if !response_pending {
            link.accept_fill(bi, Some(Location::ZERO));
        }
        link.now += MoqtEngineConfig::default().setup_timeout + Duration::from_millis(1);
        if response_pending {
            link.accept_fill(bi, Some(Location::ZERO));
        } else {
            let sid = link.peer.streams().open(Dir::Uni).unwrap();
            link.write(
                sid,
                UniStreamHeader::Fetch(FetchHeader { request_id: id })
                    .encode_to_bytes()
                    .unwrap(),
            );
            link.peer.send_stream(sid).finish().unwrap();
            assert!(link.send_to_client());
            link.exchange();
        }
        if response_pending {
            assert_eq!(
                link.client.protocol_failure(),
                Some("FETCH response timeout")
            );
            assert!(!link.client.can_accept_clean_upstream_eof());
        } else {
            assert!(link.client.protocol_failure().is_none());
            assert!(link.client.poll_events().iter().any(|event| matches!(event,
                MoqClientEngineEvent::FillAborted { request_id, .. } if *request_id == id)));
        }
        assert!(!link.client.fetches.pending());
        assert!(
            !link
                .client
                .driver
                .moqt()
                .unwrap()
                .has_unsettled_pull_streams()
        );
        assert_eq!(
            link.client.can_accept_clean_upstream_eof(),
            !response_pending
        );
    }
}

#[tokio::test]
async fn publish_state_advances_new_group_watermark_without_discarding_in_flight_media() {
    use moq_formats::transport::messages::PublishStateNotifyMessage;
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let (stream, _) = link.start_video_fill();
    link.send_keyframe(4);
    assert!(video_times(&link.client.poll_events()).is_empty());
    let head = Location {
        group: GroupId(8),
        object: ObjectId(1),
    };
    link.write(
        stream,
        RequestStreamMessage::PublishStateNotify(PublishStateNotifyMessage {
            parameters: vec![
                MessageParameter::LargestObject(head),
                MessageParameter::Paused(true),
                MessageParameter::LocationFilter(LocationFilter::AbsoluteStart { start: head }),
            ],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    assert!(video_times(&link.client.poll_events()).is_empty());
    link.accept_fill(stream, None);
    assert_eq!(video_times(&link.client.poll_events()), [132_000_000]);
    assert!(link.client.request_keyframe(link.now));
    link.exchange();
    let RequestStreamMessage::RequestUpdate(update) =
        RequestStreamMessage::decode_exact(link.received(stream)).unwrap()
    else {
        panic!("expected a NEW_GROUP_REQUEST");
    };
    assert_eq!(update.parameters, [MessageParameter::NewGroupRequest(9)]);
}

#[tokio::test]
async fn peer_update_limit_is_per_stream_and_an_ack_restores_capacity() {
    let mut link = QuicLink::with_video_catalog_mode(
        subscribe_mode(),
        vec![SetupOption::MaxRequestUpdates(1)],
    )
    .await;
    let (stream, id) = link.video_subscription();
    link.accept_video(stream, id);
    let _ = link.client.poll_events();
    assert!(link.client.request_keyframe(link.now));
    link.exchange();
    let RequestStreamMessage::RequestUpdate(update) =
        RequestStreamMessage::decode_exact(link.received(stream)).unwrap()
    else {
        panic!("expected keyframe update")
    };
    assert_eq!(
        update.parameters,
        vec![MessageParameter::NewGroupRequest(0)]
    );
    assert!(!link.client.request_keyframe(link.now));
    assert!(!link.client.can_accept_clean_upstream_eof());
    assert_eq!(
        link.client
            .driver
            .moqt_mut()
            .unwrap()
            .send_request_update(id, Vec::new())
            .unwrap(),
        None
    );
    link.accept_fill(stream, Some(Location::ZERO));
    let (_, fill_id) = link.start_video_fill();
    assert_eq!(fill_id.0, update.request_id.0 + 2);
    link.accept_fill(stream, None);
    assert!(!link.client.fetches.pending());
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn request_fin_before_subscribe_ok_cannot_complete_setup_or_eof() {
    let mut link = QuicLink::with_video_catalog().await;
    let (request, _) = link.video_subscription();
    link.peer.send_stream(request).finish().unwrap();
    link.exchange();
    assert!(!link.client.is_subscribe_setup_completed());
    assert!(!link.client.can_accept_clean_upstream_eof());
    let events = link.client.poll_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            MoqClientEngineEvent::Closed(_)
                | MoqClientEngineEvent::RequestRejected { .. }
                | MoqClientEngineEvent::ProtocolError(_)
        )),
        "{events:?}"
    );
}

#[tokio::test]
async fn fill_rejects_same_bare_name_in_an_unsubscribed_namespace() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let track = FullTrackName::new(
        TrackNamespace::from_yams_stream("elsewhere", "demo"),
        "video",
    );
    assert_eq!(
        link.client
            .request_fill(link.now, &track, LocationFilter::None, None),
        None
    );
    link.exchange();
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    assert!(matches!(
        link.client.poll_events().as_slice(),
        [MoqClientEngineEvent::ProtocolError(_)]
    ));
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn unfinished_video_blocks_eof_until_fin() {
    let mut link = QuicLink::subscribed_video().await;
    let video = link.open_video(0);
    link.peer.send_stream(video).finish().unwrap();
    link.exchange();
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn reset_of_partial_video_is_not_clean_eof() {
    let mut link = QuicLink::subscribed_video().await;
    let video = link.open_video(0);
    let record = SubgroupObjectRecord {
        object_id_delta: 0,
        properties: Vec::new(),
        status: ObjectStatus::Normal,
        payload: make_synthetic_vp8_keyframe(),
    }
    .encode_with_to_bytes(true)
    .unwrap();
    link.write(video, record.slice(..record.len() - 1));
    link.exchange();
    let reason = VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap();
    link.peer.send_stream(video).reset(reason).unwrap();
    link.exchange();
    assert!(!link.client.can_accept_clean_upstream_eof());
    assert!(link.client.poll_events().iter().any(|event| matches!(
        event,
        MoqClientEngineEvent::MediaInterrupted {
            code: StreamResetErrorCode::DeliveryTimeout,
            needs_video_keyframe: true
        }
    )));
    link.send_keyframe(1);
    assert!(
        link.client.can_accept_clean_upstream_eof(),
        "a newer independent group restores live playback"
    );
}

#[tokio::test]
async fn damaged_video_is_an_explicit_gap_until_independent_recovery() {
    let mut link = QuicLink::subscribed_video().await;
    link.send_keyframe(0);
    let _ = link.client.poll_events();
    let stream = link.open_video(1);
    link.write(
        stream,
        SubgroupObjectRecord {
            object_id_delta: 0,
            properties: vec![LocProperty::Timestamp(33_000)],
            status: ObjectStatus::Normal,
            payload: Bytes::from_static(&[0x51, 0, 0, 0x55]),
        }
        .encode_with_to_bytes(true)
        .unwrap(),
    );
    link.peer.send_stream(stream).finish().unwrap();
    link.exchange();
    let events = link.client.poll_events();
    let [
        MoqClientEngineEvent::ObjectRejected {
            error,
            needs_video_keyframe: true,
        },
    ] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert!(matches!(error.as_ref(), ObjectFailure::Subscription(_)));
    let report = yams_diagnostics::DiagnosticReport::capture(error.as_ref());
    assert_eq!(report.code(), "vp8.truncated_partition");
    for part in ["moq.receive", "alias=2", "group=1", "object=0"] {
        assert!(report.to_string().contains(part), "{report}");
    }
    assert!(!link.client.can_accept_clean_upstream_eof());
    link.send_keyframe(2);
    assert!(link.client.can_accept_clean_upstream_eof());
    let _ = link.client.poll_events();

    // A fill can retry the undelivered Group 1. Its failure cannot
    // invalidate the newer recovery boundary already delivered in Group 2.
    let (request, request_id) = link.start_video_fill();
    link.accept_fill(
        request,
        Some(Location {
            group: GroupId(1),
            object: ObjectId(0),
        }),
    );
    let stream = link.open_fill(request_id);
    link.write(
        stream,
        fetch_records(&[video_record(1, 0, Bytes::from_static(&[0x51, 0, 0, 0x55]))]),
    );
    link.peer.send_stream(stream).finish().unwrap();
    link.exchange();
    let events = link.client.poll_events();
    let [
        MoqClientEngineEvent::ObjectRejected {
            error,
            needs_video_keyframe: false,
        },
    ] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert!(matches!(error.as_ref(), ObjectFailure::Fetch(_)));
    assert!(
        yams_diagnostics::DiagnosticReport::capture(error.as_ref())
            .to_string()
            .contains("standalone=false")
    );
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn late_reset_of_an_older_group_preserves_a_newer_recovery_boundary() {
    let mut link = QuicLink::subscribed_video().await;
    let stale = link.open_video(2);
    link.send_keyframe(3);
    assert!(!link.client.can_accept_clean_upstream_eof());
    let reason = VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap();
    link.peer.send_stream(stale).reset(reason).unwrap();
    link.exchange();
    assert!(link.client.can_accept_clean_upstream_eof());
    assert!(
        link.client.poll_events().iter().any(|event| matches!(
            event,
            MoqClientEngineEvent::MediaInterrupted {
                code: StreamResetErrorCode::DeliveryTimeout,
                needs_video_keyframe: false
            }
        )),
        "Ordered must still see the gap"
    );
}

const VIDEO_CATALOG: &[u8] = br#"{"version":"draft-02","tracks":[
    {"name":"video","isLive":true,"packaging":"loc","codec":"vp8","role":"video",
     "framerate":30,"bitrate":600000}]}"#;

fn catalog_record(group: u64, payload: Bytes) -> FetchObjectRecord {
    FetchObjectRecord::Object {
        group_id: GroupId(group),
        object_id: ObjectId(0),
        subgroup_id: Some(SubgroupId(0)),
        publisher_priority: PublisherPriority(0),
        properties: Vec::new(),
        payload,
    }
}

#[tokio::test]
async fn latest_group_waits_for_catalog_fin_then_pins_the_status_snapshot() {
    let mut link = QuicLink::before_setup_mode(latest_group("video")).await;
    link.complete_setup();
    let (control, RequestStreamMessage::Subscribe(sub)) = link.take_request() else {
        panic!("expected catalog SUBSCRIBE");
    };
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    link.write(
        control,
        RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: TrackAlias(1),
            parameters: vec![MessageParameter::LargestObject(Location::ZERO)],
            track_properties: vec![],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    let fill = link.open_fill(sub.request_id);
    link.write(
        fill,
        fetch_records(&[catalog_record(0, Bytes::from_static(VIDEO_CATALOG))]),
    );
    link.exchange();
    assert!(link.client.ingest.catalog().is_some());
    assert!(link.client.pending_setup().is_some());
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    link.peer.send_stream(fill).finish().unwrap();
    link.exchange();

    let (status, status_id) = link.take_status("video");
    // A newer catalog and an unrelated status cannot issue another query or FETCH.
    link.send_catalog_snapshot(GroupId(1), Bytes::from_static(VIDEO_CATALOG));
    link.client
        .accept_fetch_status(sub.request_id, Some(Location::ZERO));
    link.client.drive(link.now);
    link.exchange();
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    let at = |n| Location {
        group: GroupId(73),
        object: ObjectId(n),
    };
    link.finish_request_ok(status, Some(at(2)));
    let (stream, RequestStreamMessage::Fetch(fetch)) = link.take_request() else {
        panic!("expected FETCH");
    };
    assert_ne!(fetch.request_id, status_id);
    assert_eq!(
        fetch.filter(),
        LocationFilter::AbsoluteRange {
            start: at(0),
            end: at(2)
        }
    );
    assert_eq!(fetch.group_order(), GroupOrder::Descending);
    assert!(link.client.pending_setup().is_some());
    let _ = link.client.poll_events();

    // The group aged out between requests. Retain the raw suffix without
    // decoding it, even when the FETCH stream beats its own REQUEST_OK.
    let data = link.open_fill(fetch.request_id);
    let records = [
        FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::Gone,
            end: at(1),
        },
        video_record(73, 2, make_synthetic_vp8_keyframe()),
    ];
    link.write(data, fetch_records(&records));
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    assert!(link.client.poll_events().is_empty());
    link.finish_request_ok(stream, None);
    let events = link.client.poll_events();
    let [MoqClientEngineEvent::FetchCompleted(batch)] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(batch.objects.len(), records.len());
    assert_eq!(batch.objects[1].record, records[1]);
    assert!(matches!(
        batch.decode_result.as_ref().map_err(Arc::as_ref),
        Err(ObjectFailure::IncompleteRange {
            kind: FetchRangeKind::Gone,
            group: 73,
            object: 1
        })
    ));
    assert!(
        !batch
            .frame_prefix
            .iter()
            .any(|item| item.frame.is_video_key_frame())
    );
    assert!(link.client.pending_setup().is_none());
}

#[tokio::test]
async fn latest_catalog_only_decodes_the_history_stream() {
    let mut link = QuicLink::before_setup_mode(latest_group("catalog")).await;
    link.complete_setup();
    let (control, RequestStreamMessage::Subscribe(sub)) = link.take_request() else {
        panic!("expected catalog SUBSCRIBE");
    };
    assert!(sub.paused() && sub.fill_parameters().is_none());
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    link.write(
        control,
        RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: TrackAlias(1),
            parameters: vec![MessageParameter::LargestObject(Location::ZERO)],
            track_properties: vec![],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    let (status, _) = link.take_status("catalog");
    // A subscription object cannot poison the decoder or advance its cursor.
    link.send_catalog_snapshot(GroupId(90), Bytes::from_static(b"not a catalog"));
    assert!(link.client.ingest.catalog().is_none());
    let end = Location {
        group: GroupId(37),
        object: ObjectId(0),
    };
    link.finish_request_ok(status, Some(end));
    let (stream, RequestStreamMessage::Fetch(fetch)) = link.take_request() else {
        panic!("expected catalog FETCH");
    };
    assert_eq!(
        fetch.filter(),
        LocationFilter::AbsoluteRange { start: end, end }
    );
    link.finish_request_ok(stream, Some(end));
    let data = link.open_fill(fetch.request_id);
    let record = catalog_record(37, Bytes::from_static(VIDEO_CATALOG));
    link.write(data, fetch_records(std::slice::from_ref(&record)));
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    let events = link.client.poll_events();
    let [
        MoqClientEngineEvent::SetupCompleted { .. },
        MoqClientEngineEvent::FetchCompleted(batch),
    ] = events.as_slice()
    else {
        panic!("{events:?}");
    };
    assert_eq!(batch.objects.len(), 1);
    assert_eq!(batch.objects[0].record, record);
    assert_eq!(link.client.ingest.last_catalog_location(), Some(end));
    assert!(batch.frame_prefix.is_empty() && batch.decode_result.is_ok());
}

#[tokio::test]
async fn empty_or_rejected_status_stops_before_fetch_and_preserves_the_cause() {
    for rejected in [false, true] {
        let mut link = QuicLink::with_video_catalog_mode(latest_group("video"), vec![]).await;
        let (status, id) = link.take_status("video");
        let _ = link.client.poll_events();
        if rejected {
            link.write(
                status,
                RequestStreamMessage::RequestError(RequestErrorMessage {
                    error_code: RequestErrorCode::ExcessiveLoad,
                    retry_interval_ms: Some(1234),
                    reason_phrase: "private reason".into(),
                    details: vec![],
                })
                .encode_to_bytes()
                .unwrap(),
            );
            link.peer.send_stream(status).finish().unwrap();
            link.exchange();
            assert!(matches!(link.client.poll_events().as_slice(), [
                MoqClientEngineEvent::RequestRejected { request_id, code: RequestErrorCode::ExcessiveLoad, retry_after: Some(delay) }
            ] if *request_id == id && *delay == Duration::from_millis(1234)));
        } else {
            link.finish_request_ok(status, None);
            assert!(matches!(link.client.poll_events().as_slice(), [
                MoqClientEngineEvent::ObjectRejected { error, .. }
            ] if matches!(error.as_ref(), ObjectFailure::NoLargestObject)));
        }
        assert!(!link.client.fetches.pending());
        assert!(link.client.pending_setup().is_none());
        assert!(link.peer.streams().accept(Dir::Bi).is_none());
    }
}

#[tokio::test]
async fn latest_group_bounds_catalog_and_status_waits_and_cancels_before_fetch() {
    let mut missing = QuicLink::with_video_catalog_mode(latest_group("audio"), vec![]).await;
    assert!(missing.peer.streams().accept(Dir::Bi).is_none());
    assert!(missing.client.pending_setup().is_some());
    missing.now += MoqtEngineConfig::default().setup_timeout;
    missing.client.handle_timeout(missing.now);
    assert_eq!(
        missing.client.protocol_failure(),
        Some("FETCH catalog timeout")
    );
    assert!(!missing.client.fetches.pending());

    for cancelled in [false, true] {
        let mut link = QuicLink::with_video_catalog_mode(latest_group("video"), vec![]).await;
        let (status, _) = link.take_status("video");
        if cancelled {
            link.client.close(link.now, "cancelled");
        } else {
            link.now += MoqtEngineConfig::default().setup_timeout;
            link.finish_request_ok(status, Some(Location::ZERO));
            assert_eq!(
                link.client.protocol_failure(),
                Some("TRACK_STATUS response timeout")
            );
        }
        assert!(!link.client.fetches.pending());
        assert!(link.peer.streams().accept(Dir::Bi).is_none());
    }
}

#[tokio::test]
async fn fetch_data_fin_waits_for_request_ok() {
    let mut link = QuicLink::before_setup_mode(MoqSessionMode::PullFetch {
        track_name: "catalog".to_owned(),
        range: MoqFetchRange::Absolute(LocationFilter::None),
        group_order: GroupOrder::Ascending,
    })
    .await;
    link.complete_setup();
    let request = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Fetch(req) =
        RequestStreamMessage::decode_exact(link.received(request)).unwrap()
    else {
        panic!("expected FETCH")
    };
    let request_id = req.request_id;
    let header = UniStreamHeader::Fetch(FetchHeader { request_id });
    let data = link.peer.streams().open(Dir::Uni).unwrap();
    link.write(data, header.encode_to_bytes().unwrap());
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    assert!(
        !link
            .client
            .poll_events()
            .iter()
            .any(|e| matches!(e, MoqClientEngineEvent::FetchCompleted(_)))
    );

    link.finish_request_ok(request, Some(Location::ZERO));
    let events = link.client.poll_events();
    assert!(
        matches!(events.as_slice(), [MoqClientEngineEvent::FetchCompleted(batch)] if batch.objects.is_empty()),
        "{events:?}"
    );
}

#[tokio::test]
async fn unbounded_fetch_cannot_finish_without_its_snapshot() {
    let mut link = QuicLink::with_video_catalog_mode(
        MoqSessionMode::PullFetch {
            track_name: "video".to_owned(),
            range: MoqFetchRange::Absolute(LocationFilter::None),
            group_order: GroupOrder::Ascending,
        },
        Vec::new(),
    )
    .await;
    let request = link.peer.streams().accept(Dir::Bi).unwrap();
    let _ = link.received(request);
    let _ = link.client.poll_events();
    link.finish_request_ok(request, None);
    let events = link.client.poll_events();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, MoqClientEngineEvent::ProtocolError(_))),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, MoqClientEngineEvent::FetchCompleted(_)))
    );
}

#[tokio::test]
async fn standalone_fetch_keeps_raw_objects_and_stops_decoding_at_the_first_gap() {
    for early in [false, true] {
        let mut link = QuicLink::with_video_catalog_mode(
            MoqSessionMode::PullFetch {
                track_name: "video".to_owned(),
                range: MoqFetchRange::Absolute(LocationFilter::AbsoluteRange {
                    start: Location::ZERO,
                    end: Location {
                        group: GroupId(0),
                        object: ObjectId(2),
                    },
                }),
                group_order: GroupOrder::Ascending,
            },
            Vec::new(),
        )
        .await;
        let request = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Fetch(req) =
            RequestStreamMessage::decode_exact(link.received(request)).unwrap()
        else {
            panic!("expected FETCH")
        };
        let id = req.request_id;
        let _ = link.client.poll_events();
        if !early {
            link.finish_request_ok(request, None);
        }
        let stream = link.peer.streams().open(Dir::Uni).unwrap();
        link.write(
            stream,
            UniStreamHeader::Fetch(FetchHeader { request_id: id })
                .encode_to_bytes()
                .unwrap(),
        );
        let corrupt = Bytes::from_static(&[0x51, 0, 0, 0x55]);
        link.write(
            stream,
            fetch_records(&[
                video_record(0, 0, make_synthetic_vp8_keyframe()),
                video_record(0, 1, corrupt.clone()),
                video_record(0, 2, make_synthetic_vp8_keyframe()),
            ]),
        );
        link.peer.send_stream(stream).finish().unwrap();
        link.exchange();
        if early {
            assert!(link.client.poll_events().is_empty());
            link.finish_request_ok(request, None);
        }
        let events = link.client.poll_events();
        let [MoqClientEngineEvent::FetchCompleted(batch)] = events.as_slice() else {
            panic!("{events:?}")
        };
        assert_eq!(batch.objects.len(), 3);
        assert_eq!(batch.objects[1].track_name, req.track);
        assert!(
            matches!(&batch.objects[1].record, FetchObjectRecord::Object { payload, .. } if payload == &corrupt)
        );
        assert_eq!(
            batch
                .frame_prefix
                .iter()
                .filter(|item| item.frame.is_video_key_frame())
                .count(),
            1
        );
        let error = batch.decode_result.as_ref().unwrap_err();
        assert!(matches!(error.as_ref(), ObjectFailure::Fetch(_)));
        let client = MoqClientError::from(error.clone());
        let report = yams_diagnostics::DiagnosticReport::capture(&client);
        assert!(
            yams_diagnostics::find_source::<codec_vp8::errors::Vp8CodecError>(&client).is_some()
        );
        assert_eq!(report.code(), "vp8.truncated_partition");
        for part in [
            "moq.fetch_object",
            "request=2",
            "standalone=true",
            "subgroup=0",
            "object=1",
            "moq.decode_video",
            "codec=vp8",
        ] {
            assert!(report.to_string().contains(part), "{report}");
        }
    }
}

#[tokio::test]
async fn history_checks_the_range_even_after_decoding_has_stopped() {
    let at = |n| Location {
        group: GroupId(0),
        object: ObjectId(n),
    };
    let indicator = |kind, n| FetchObjectRecord::EndOfRange { kind, end: at(n) };
    // The accepted interval is (0,1)..=(0,2). Exercise both the requested
    // upper bound and a tighter bound imposed by the response snapshot.
    for early in [false, true] {
        for records in [
            vec![indicator(FetchRangeKind::NonExistent, 0)],
            vec![indicator(FetchRangeKind::NonExistent, 3)],
            vec![
                indicator(FetchRangeKind::Gone, 1),
                indicator(FetchRangeKind::TimedOut, 3),
            ],
            vec![
                indicator(FetchRangeKind::Gone, 1),
                video_record(0, 3, make_synthetic_vp8_keyframe()),
            ],
            vec![
                video_record(0, 1, Bytes::from_static(&[0x51, 0, 0, 0x55])),
                video_record(0, 3, make_synthetic_vp8_keyframe()),
            ],
        ] {
            let filter = LocationFilter::AbsoluteRange {
                start: at(1),
                end: at(if early { 4 } else { 2 }),
            };
            let mut link = QuicLink::with_video_catalog_mode(
                MoqSessionMode::PullFetch {
                    track_name: "video".into(),
                    range: MoqFetchRange::Absolute(filter),
                    group_order: GroupOrder::Ascending,
                },
                vec![],
            )
            .await;
            let (request, RequestStreamMessage::Fetch(fetch)) = link.take_request() else {
                panic!("expected FETCH")
            };
            let _ = link.client.poll_events();
            if !early {
                link.finish_request_ok(request, None);
            }
            let data = link.open_fill(fetch.request_id);
            link.write(data, fetch_records(&records));
            link.peer.send_stream(data).finish().unwrap();
            link.exchange();
            if early {
                assert!(link.client.poll_events().is_empty());
                link.finish_request_ok(request, Some(at(2)));
            }
            let events = link.client.poll_events();
            assert!(
                matches!(events.as_slice(), [MoqClientEngineEvent::ProtocolError(_)]),
                "early={early}, records={records:?}, events={events:?}"
            );
            assert_eq!(
                link.client.protocol_failure(),
                Some("FETCH record outside requested range")
            );
        }
    }
}

#[tokio::test]
async fn history_range_indicators_retain_the_raw_suffix_and_report_the_first_loss() {
    let mut link = QuicLink::with_video_catalog_mode(
        MoqSessionMode::PullFetch {
            track_name: "video".to_owned(),
            range: MoqFetchRange::Absolute(LocationFilter::None),
            group_order: GroupOrder::Ascending,
        },
        Vec::new(),
    )
    .await;
    let request = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Fetch(req) =
        RequestStreamMessage::decode_exact(link.received(request)).unwrap()
    else {
        panic!("expected FETCH");
    };
    let _ = link.client.poll_events();
    let loc = |n| Location {
        group: GroupId(0),
        object: ObjectId(n),
    };
    link.finish_request_ok(request, Some(loc(3)));
    let stream = link.open_fill(req.request_id);
    let records = [
        video_record(0, 0, make_synthetic_vp8_keyframe()),
        FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::Gone,
            end: loc(1),
        },
        FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::TimedOut,
            end: loc(2),
        },
        // A datagram-origin object is still carried here by standalone FETCH.
        FetchObjectRecord::Object {
            group_id: GroupId(0),
            subgroup_id: None,
            object_id: ObjectId(3),
            publisher_priority: Default::default(),
            properties: vec![LocProperty::Timestamp(99_000)],
            payload: make_synthetic_vp8_keyframe(),
        },
        FetchObjectRecord::EndOfGroup,
    ];
    link.write(stream, fetch_records(&records));
    link.peer.send_stream(stream).finish().unwrap();
    link.exchange();
    let events = link.client.poll_events();
    let [MoqClientEngineEvent::FetchCompleted(batch)] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(batch.objects.len(), records.len());
    for (actual, expected) in batch.objects.iter().zip(&records) {
        assert_eq!(&actual.record, expected);
    }
    let tapped: Vec<_> = link
        .client
        .tap()
        .snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind:
                    TapTransportKind::MoqObject {
                        request_id,
                        object_id,
                        delivery,
                        ..
                    },
                ..
            } if request_id == req.request_id.0 => Some((object_id, delivery)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tapped,
        [
            (
                0,
                TapMoqDelivery::Fetch {
                    subgroup_id: Some(0)
                }
            ),
            (3, TapMoqDelivery::Fetch { subgroup_id: None }),
        ]
    );
    assert_eq!(
        batch
            .frame_prefix
            .iter()
            .filter(|item| item.frame.is_video_key_frame())
            .count(),
        1
    );
    assert!(matches!(
        batch.decode_result.as_ref().unwrap_err().as_ref(),
        ObjectFailure::IncompleteRange {
            kind: FetchRangeKind::Gone,
            group: 0,
            object: 1
        }
    ));
}

#[tokio::test]
async fn fill_does_not_publish_a_frame_before_update_ok() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let (request, request_id) = link.start_video_fill();
    let header = UniStreamHeader::Fetch(FetchHeader { request_id });
    let data = link.peer.streams().open(Dir::Uni).unwrap();
    link.write(data, header.encode_to_bytes().unwrap());
    let object = fetch_records(&[video_record(0, 0, make_synthetic_vp8_keyframe())]);
    link.write(data, object);
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    assert!(!link.client.can_accept_clean_upstream_eof());
    assert!(
        link.client.poll_events().is_empty(),
        "unaccepted FETCH data leaked into the live sink"
    );
    link.accept_fill(request, Some(Location::ZERO));
    let samples = link.client.poll_events().into_iter().filter(|event|
        matches!(event, MoqClientEngineEvent::Frame(item) if item.frame.is_video_key_frame())
    ).count();
    assert_eq!(samples, 1);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn keepalive_cannot_leave_a_fill_response_pending_forever() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let _ = link.start_video_fill();
    link.now += MoqtEngineConfig::default().setup_timeout;
    link.client.handle_timeout(link.now);
    let events = link.client.poll_events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            MoqClientEngineEvent::Closed(_) | MoqClientEngineEvent::ProtocolError(_)
        )),
        "{events:?}"
    );
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn stalled_fill_stream_after_update_ok_times_out_and_cleans_up() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let (request, request_id) = link.start_video_fill();
    link.accept_fill(request, Some(Location::ZERO));
    assert!(link.client.fetches.pending());

    let setup_timeout = MoqtEngineConfig::default().setup_timeout;
    let data = link.peer.streams().open(Dir::Uni).unwrap();
    let header = UniStreamHeader::Fetch(FetchHeader { request_id });
    link.write(data, header.encode_to_bytes().unwrap());
    let object = fetch_records(&[video_record(0, 0, make_synthetic_vp8_keyframe())]);

    // Arrival of a FETCH object before deadline refreshes the stream completion timer.
    link.now += setup_timeout - Duration::from_secs(1);
    link.write(data, object);
    link.exchange();
    let _ = link.client.poll_events();
    assert!(link.client.protocol_failure().is_none());
    assert!(link.client.fetches.pending());

    // Stalling past the refreshed deadline cancels only this fill.
    link.now += setup_timeout;
    link.client.handle_timeout(link.now);
    let events = link.client.poll_events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, MoqClientEngineEvent::FillAborted {
        request_id: aborted, ..
    } if *aborted == request_id)),
        "{events:?}"
    );
    assert!(link.client.protocol_failure().is_none());
    link.send_keyframe(1);
    assert!(link.client.poll_events().iter().any(|e| matches!(e,
        MoqClientEngineEvent::Frame(item) if item.frame.is_video_key_frame())));
    assert!(!link.client.fetches.pending());
    assert!(
        !link
            .client
            .driver
            .moqt()
            .unwrap()
            .has_unsettled_pull_streams()
    );
}

#[tokio::test]
async fn headerless_reset_during_fill_cannot_be_confused_with_a_known_fill() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let (request, request_id) = link.start_video_fill();
    link.accept_fill(request, Some(Location::ZERO));
    assert!(link.client.fetches.pending());

    // Peer opens unidirectional stream for FETCH and immediately resets it (QUIC discards header!).
    let data = link.peer.streams().open(Dir::Uni).unwrap();
    let reason = VarInt::from_u64(StreamResetErrorCode::InternalError.to_code()).unwrap();
    link.peer.send_stream(data).reset(reason).unwrap();
    link.exchange();

    assert!(link.client.protocol_failure().is_none());
    assert!(link.client.fetches.pending());
    link.now += MoqtEngineConfig::default().setup_timeout;
    link.client.handle_timeout(link.now);
    assert!(link.client.poll_events().iter().any(|e| matches!(e,
        MoqClientEngineEvent::FillAborted { request_id: aborted, .. } if *aborted == request_id)));
    assert!(!link.client.fetches.pending());
    // A headerless reset might have been a live subgroup, so only a new
    // independent recovery point can make an upstream close clean.
    link.send_keyframe(1);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn runtime_layer_switch_to_unknown_or_unanswered_track_times_out_within_setup_timeout() {
    use moq_formats::msf::{MsfCatalog, MsfCatalogDocument, MsfPackaging};

    // 1. Unknown layer switch on video-only session emits VideoTrack { active: false } and fails at setup_timeout.
    {
        let mut link = QuicLink::subscribed_video().await;
        let _ = link.client.poll_events();
        let setup_timeout = MoqtEngineConfig::default().setup_timeout;

        link.client.select_video_track(link.now, "nonexistent_hd");
        assert!(!link.client.can_accept_clean_upstream_eof());
        let switch_evs = link.client.poll_events();
        assert!(
            switch_evs
                .iter()
                .any(|ev| matches!(ev, MoqClientEngineEvent::VideoTrack { active: false })),
            "{switch_evs:?}"
        );
        assert!(
            link.client
                .next_timeout(link.now)
                .is_some_and(|dl| dl <= link.now + setup_timeout)
        );

        link.now += setup_timeout;
        link.client.handle_timeout(link.now);
        let timeout_evs = link.client.poll_events();
        assert!(
            timeout_evs
                .iter()
                .any(|ev| matches!(ev, MoqClientEngineEvent::ProtocolError(_))),
            "{timeout_evs:?}"
        );
    }

    // 2. Runtime switch to a declared second rendition whose SUBSCRIBE_OK is withheld fails at setup_timeout,
    // and out-of-order FIN subgroup on cancelled track alias does not block clean UpstreamEnded EOF when accepted!
    {
        let mut link = QuicLink::subscribed_video().await;
        let _ = link.client.poll_events();

        // Push a two-layer catalog update (`video` + `video_hd`)
        let video = |name, width, height| MsfTrack {
            role: Some(MsfTrackRole::Video),
            codec: Some(WebCodecsCodec::Vp8),
            width: Some(width),
            height: Some(height),
            framerate: Some(30.0),
            bitrate: Some(600_000),
            timescale: Some(1_000_000),
            ..MsfTrack::new(name, MsfPackaging::Loc, true)
        };
        let two_layer = MsfCatalog {
            tracks: vec![video("video", 320, 180), video("video_hd", 1280, 720)],
            ..MsfCatalog::default()
        };
        let cat_json = Bytes::from(
            MsfCatalogDocument::Snapshot(two_layer)
                .to_json_vec()
                .unwrap(),
        );
        let cat_uni = link.peer.streams().open(Dir::Uni).unwrap();
        let mut cat_wire = UniStreamHeader::Subgroup(SubgroupHeader {
            track_alias: TrackAlias(1),
            group_id: GroupId(1),
            subgroup_id_mode: SubgroupIdMode::Zero,
            publisher_priority: Some(MoqStandardTrackKind::Catalog.default_publisher_priority()),
            has_properties: false,
            end_of_group_on_fin: true,
            first_object: false,
        })
        .encode_to_bytes()
        .unwrap()
        .to_vec();
        cat_wire.extend_from_slice(
            &SubgroupObjectRecord {
                object_id_delta: 0,
                properties: Vec::new(),
                status: ObjectStatus::Normal,
                payload: cat_json,
            }
            .encode_with_to_bytes(false)
            .unwrap(),
        );
        link.write(cat_uni, cat_wire.into());
        link.peer.send_stream(cat_uni).finish().unwrap();
        link.exchange();
        let _ = link.client.poll_events();

        // Switch to `video_hd` -> sends new SUBSCRIBE; server sends an out-of-order closed subgroup
        // on unconfirmed alias 88 before client switches back to `video`!
        link.client.select_video_track(link.now, "video_hd");
        link.exchange();
        let _hd_req_bi = link.peer.streams().accept(Dir::Bi).unwrap();

        let orphan_uni = link.peer.streams().open(Dir::Uni).unwrap();
        let mut orphan_wire = UniStreamHeader::Subgroup(SubgroupHeader {
            track_alias: TrackAlias(88),
            group_id: GroupId(0),
            subgroup_id_mode: SubgroupIdMode::Zero,
            publisher_priority: Some(MoqStandardTrackKind::Video.default_publisher_priority()),
            has_properties: false,
            end_of_group_on_fin: true,
            first_object: false,
        })
        .encode_to_bytes()
        .unwrap()
        .to_vec();
        orphan_wire.extend_from_slice(
            &SubgroupObjectRecord {
                object_id_delta: 0,
                properties: Vec::new(),
                status: ObjectStatus::Normal,
                payload: make_synthetic_vp8_keyframe(),
            }
            .encode_with_to_bytes(false)
            .unwrap(),
        );
        link.write(orphan_uni, orphan_wire.into());
        link.peer.send_stream(orphan_uni).finish().unwrap();
        link.exchange();

        // Switch back to `video`, cancelling `video_hd`; server accepts the new `video` SUBSCRIBE:
        link.client.select_video_track(link.now, "video");
        link.exchange();
        let back_bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Subscribe(back_req) =
            RequestStreamMessage::decode_exact(link.received(back_bi)).unwrap()
        else {
            panic!("expected SUBSCRIBE(video)");
        };
        assert_eq!(back_req.track.name, "video");
        link.write(
            back_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                track_properties: Vec::new(),
                track_alias: TrackAlias(2),
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        link.exchange();
        let _ = link.client.poll_events();
        assert!(
            link.client.can_accept_clean_upstream_eof(),
            "orphaned FIN subgroup from cancelled SUBSCRIBE must not block clean UpstreamEnded EOF"
        );

        // Now switch to `video_hd` again and withhold SUBSCRIBE_OK past setup_timeout -> must time out!
        let setup_timeout = MoqtEngineConfig::default().setup_timeout;
        link.client.select_video_track(link.now, "video_hd");
        link.exchange();
        let _ = link.client.poll_events();
        link.now += setup_timeout;
        link.client.handle_timeout(link.now);
        let evs = link.client.poll_events();
        assert!(
            evs.iter()
                .any(|ev| matches!(ev, MoqClientEngineEvent::ProtocolError(_))),
            "{evs:?}"
        );
    }
}

#[tokio::test]
async fn push_and_pull_fetch_remain_in_pending_setup_until_initial_admission() {
    // 1. Push (PublishNamespace): pending_setup stays Some until PUBLISH_NAMESPACE REQUEST_OK
    {
        let mut link = QuicLink::before_setup(MoqPublishMode::PublishNamespace).await;
        assert!(link.client.pending_setup().is_some());
        link.complete_setup();
        assert!(
            link.client.pending_setup().is_some(),
            "SETUP alone must not finish PublishNamespace setup before REQUEST_OK"
        );
        let ns_bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::PublishNamespace(ns_req) =
            RequestStreamMessage::decode_exact(link.received(ns_bi)).unwrap()
        else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        assert_eq!(ns_req.namespace, link.client.namespace);
        link.write(
            ns_bi,
            RequestStreamMessage::RequestOk(moq_formats::transport::messages::RequestOkMessage {
                track_properties: Vec::new(),
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        link.exchange();
        assert!(
            link.client.pending_setup().is_none(),
            "PublishNamespace setup completes on REQUEST_OK without waiting for subscribers"
        );
    }

    // 2. PullFetch: pending_setup stays Some until REQUEST_OK for FETCH and SUBSCRIBE_OK for the catalog
    {
        let mut link = QuicLink::before_setup_mode(MoqSessionMode::PullFetch {
            track_name: "video".to_owned(),
            range: MoqFetchRange::Absolute(LocationFilter::None),
            group_order: GroupOrder::Ascending,
        })
        .await;
        link.complete_setup();
        assert!(link.client.pending_setup().is_some());

        let bi0 = link.peer.streams().accept(Dir::Bi).unwrap();
        let bi1 = link.peer.streams().accept(Dir::Bi).unwrap();
        let msg0 = RequestStreamMessage::decode_exact(link.received(bi0)).unwrap();
        let msg1 = RequestStreamMessage::decode_exact(link.received(bi1)).unwrap();
        let ((cat_bi, cat_id), (fetch_bi, fetch_id)) = match (msg0, msg1) {
            (RequestStreamMessage::Subscribe(s), RequestStreamMessage::Fetch(f)) => {
                ((bi0, s.request_id), (bi1, f.request_id))
            }
            (RequestStreamMessage::Fetch(f), RequestStreamMessage::Subscribe(s)) => {
                ((bi1, s.request_id), (bi0, f.request_id))
            }
            other => panic!("unexpected PullFetch streams: {other:?}"),
        };

        assert_ne!(cat_id, fetch_id);
        link.finish_request_ok(fetch_bi, Some(Location::ZERO));
        assert!(
            link.client.pending_setup().is_some(),
            "PullFetch needing catalog must wait for catalog SUBSCRIBE_OK"
        );

        link.write(
            cat_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                track_properties: Vec::new(),
                track_alias: TrackAlias(1),
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        link.exchange();
        assert!(link.client.pending_setup().is_none());
    }
}

fn video_times(events: &[MoqClientEngineEvent]) -> Vec<u64> {
    events
        .iter()
        .filter_map(|event| match event {
            MoqClientEngineEvent::Frame(item) if item.frame.is_video_key_frame() => {
                Some(item.frame.get_presentation_timestamp_ns())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn initial_fill_splices_at_one_snapshot_across_both_reply_and_fin_orders() {
    for early_fin in [false, true] {
        let mut link = QuicLink::with_video_catalog().await;
        let (stream, id) = link.video_subscription();
        let _ = link.client.poll_events();
        let fill = link.open_fill(id);
        link.write(
            fill,
            fetch_records(&[video_record(0, 0, make_synthetic_vp8_keyframe())]),
        );
        if early_fin {
            link.peer.send_stream(fill).finish().unwrap();
        }
        link.exchange();
        // Stream order is independent of group order. A late subgroup at
        // the snapshot itself must not escape the Next Object boundary.
        for group in [2, 0, 1] {
            link.send_keyframe(group);
        }
        assert!(video_times(&link.client.poll_events()).is_empty());
        link.accept_video_at(stream, id, Some(Location::ZERO));
        let mut delivered = video_times(&link.client.poll_events());
        if !early_fin {
            assert_eq!(delivered, [0]);
            assert!(!link.client.can_accept_clean_upstream_eof());
            link.peer.send_stream(fill).finish().unwrap();
            link.exchange();
            delivered.extend(video_times(&link.client.poll_events()));
        }
        assert_eq!(delivered, [0, 33_000_000, 66_000_000]);
        assert!(link.client.can_accept_clean_upstream_eof());
        let tap = link.client.tap().snapshot();
        assert!(tap.iter().any(|(_, event)| matches!(event, TapEvent::TransportUnit {
            direction: TapDir::Rx, kind: TapTransportKind::MoqObject {
                request_id, delivery: TapMoqDelivery::Fill { subscription_id, subgroup_id: Some(0) },
                group_id: 0, object_id: 0, loc_header, ..
            }, payload, ..
        } if *request_id == id.0 && *subscription_id == id.0 && payload == &make_synthetic_vp8_keyframe() && !loc_header.is_empty())));
        assert!(
            tap.iter()
                .any(|(_, event)| matches!(event, TapEvent::TransportUnit {
            direction: TapDir::Rx, kind: TapTransportKind::MoqObject {
                request_id, delivery: TapMoqDelivery::Subgroup { track_alias: 2, subgroup_id: 0 }, group_id: 1, ..
            }, ..
        } if *request_id == id.0))
        );
    }
}

#[tokio::test]
async fn a_gone_fill_prefix_preserves_the_retained_tail_and_live_delivery() {
    let mut link = QuicLink::with_video_catalog().await;
    let (stream, id) = link.video_subscription();
    let largest = Location {
        group: GroupId(0),
        object: ObjectId(1),
    };
    link.accept_video_at(stream, id, Some(largest));
    let _ = link.client.poll_events();
    link.send_keyframe(2);
    assert!(video_times(&link.client.poll_events()).is_empty());
    let fill = link.open_fill(id);
    link.write(
        fill,
        fetch_records(&[
            FetchObjectRecord::EndOfRange {
                kind: FetchRangeKind::Gone,
                end: Location::ZERO,
            },
            video_record(0, 1, make_synthetic_vp8_keyframe()),
        ]),
    );
    link.peer.send_stream(fill).finish().unwrap();
    link.exchange();
    let events = link.client.poll_events();
    assert!(events.iter().any(|event| matches!(event,
    MoqClientEngineEvent::ObjectRejected {error, ..} if matches!(error.as_ref(),
        ObjectFailure::IncompleteRange {kind: FetchRangeKind::Gone, group: 0, object: 0}
    ))));
    assert_eq!(video_times(&events), [33_000_000, 66_000_000]);
    assert!(link.client.protocol_failure().is_none());
    assert!(link.client.can_accept_clean_upstream_eof());
    link.send_keyframe(3);
    assert_eq!(video_times(&link.client.poll_events()), [99_000_000]);
}

#[tokio::test]
async fn wiretap_keeps_nonminimal_property_bytes_for_both_subgroups_and_fills() {
    let mut link = QuicLink::subscribed_video().await;
    let payload = make_synthetic_vp8_keyframe();
    // Use non-minimal vi64 for the property length, Timestamp key and value.
    // The tap retains precisely the body bytes, without the length prefix.
    const BODY: &[u8] = &[0x80, 16, 0x80, 6];
    let send = |link: &mut QuicLink, stream, prefix: &[u8]| {
        let mut record = BytesMut::from(prefix);
        record.extend_from_slice(&[0x80, 4]);
        record.extend_from_slice(BODY);
        let mut writer = ByteWriter::new(&mut record);
        writer.write_vi64(payload.len() as u64);
        writer.write_slice(&payload);
        link.write(stream, record.freeze());
        link.peer.send_stream(stream).finish().unwrap();
        link.exchange();
    };
    let live = link.open_video(0);
    send(&mut link, live, &[0]);
    let (request, id) = link.start_video_fill();
    link.accept_fill(
        request,
        Some(Location {
            group: GroupId(1),
            object: ObjectId(0),
        }),
    );
    let fill = link.open_fill(id);
    // Explicit FETCH Group ID 1, Object ID 0 and priority 3. The datagram
    // flag removes the subgroup ID without changing the delivery to DATAGRAM.
    send(&mut link, fill, &[0x7c, 1, 0, 3]);
    let subscription_id = link.client.video_subscribe_request_id().unwrap().0;
    assert_ne!(id.0, subscription_id);
    let observed: Vec<_> = link
        .client
        .tap()
        .snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind:
                    TapTransportKind::MoqObject {
                        request_id,
                        delivery,
                        loc_header,
                        ..
                    },
                payload: data,
                ..
            } if data == payload => Some((request_id, delivery, loc_header)),
            _ => None,
        })
        .collect();
    assert_eq!(
        observed,
        [
            (
                subscription_id,
                TapMoqDelivery::Subgroup {
                    track_alias: 2,
                    subgroup_id: 0
                },
                Bytes::from_static(BODY)
            ),
            (
                id.0,
                TapMoqDelivery::Fill {
                    subscription_id,
                    subgroup_id: None
                },
                Bytes::from_static(BODY)
            )
        ]
    );
    assert!(link.client.protocol_failure().is_none());
}

#[tokio::test]
async fn wiretap_marks_live_datagrams_with_their_wire_alias() {
    use moq_formats::transport::data_streams::ObjectDatagram;

    let mut link = QuicLink::subscribed_video().await;
    let id = link.client.video_subscribe_request_id().unwrap();
    let datagram = ObjectDatagram {
        track_alias: TrackAlias(2),
        group_id: GroupId(0),
        object_id: Some(ObjectId(0)),
        publisher_priority: Some(PublisherPriority(3)),
        end_of_group: false,
        properties: vec![LocProperty::Timestamp(0)],
        status: ObjectStatus::Normal,
        payload: make_synthetic_vp8_keyframe(),
    };
    link.peer
        .datagrams()
        .send(datagram.encode_to_bytes().unwrap(), true)
        .unwrap();
    link.exchange();
    assert!(
        link.client
            .tap()
            .snapshot()
            .iter()
            .any(|(_, event)| matches!(
                event,
                TapEvent::TransportUnit {
                    direction: TapDir::Rx,
                    kind: TapTransportKind::MoqObject {
                        request_id, delivery: TapMoqDelivery::Datagram { track_alias: 2 }, ..
                    },
                    payload, ..
                } if *request_id == id.0 && *payload == datagram.payload
            ))
    );
}

#[tokio::test]
async fn concurrent_fill_reset_releases_only_its_own_barrier_and_live_continues() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let (stream, first) = link.start_video_fill();
    let (_, second) = link.start_video_fill();
    assert_ne!(first, second);
    link.accept_fill(stream, Some(Location::ZERO));
    link.accept_fill(stream, Some(Location::ZERO));
    let one = link.open_fill(first);
    let two = link.open_fill(second);
    link.send_keyframe(1);
    link.peer
        .send_stream(one)
        .reset(VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap())
        .unwrap();
    link.exchange();
    let events = link.client.poll_events();
    assert!(
        matches!(events.as_slice(), [MoqClientEngineEvent::FillAborted {
        request_id, subscription: RequestId(2),
    }] if *request_id == first),
        "{events:?}"
    );
    assert!(link.client.fetches.pending());
    link.write(
        two,
        fetch_records(&[video_record(0, 0, make_synthetic_vp8_keyframe())]),
    );
    link.peer.send_stream(two).finish().unwrap();
    link.exchange();
    link.send_keyframe(2);
    assert_eq!(
        video_times(&link.client.poll_events()),
        [0, 33_000_000, 66_000_000]
    );
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn duplicate_fill_does_not_hide_a_sparse_live_object() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    link.send_keyframe(0);
    assert_eq!(video_times(&link.client.poll_events()), [0]);
    let (stream, fill) = link.start_video_fill();
    link.accept_fill(stream, Some(Location::ZERO));
    let data = link.open_fill(fill);
    link.send_keyframe(1);
    link.write(
        data,
        fetch_records(&[video_record(0, 0, make_synthetic_vp8_keyframe())]),
    );
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    assert_eq!(video_times(&link.client.poll_events()), [33_000_000]);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn long_fill_reclaims_live_copies_and_suppresses_overlap_without_hiding_holes() {
    let end = MAX_PENDING_ACCEPT_EVENTS as u64 + 2;
    let hole = end / 2;
    for order in [GroupOrder::Ascending, GroupOrder::Descending] {
        let mut link = QuicLink::subscribed_video().await;
        let (bi, id) = link.start_video_fill_ordered(
            LocationFilter::AbsoluteStart {
                start: Location::ZERO,
            },
            order,
        );
        let _ = link.client.poll_events();
        link.accept_fill(
            bi,
            Some(Location {
                group: GroupId(end),
                object: ObjectId(0),
            }),
        );
        let stream = link.open_fill(id);
        let mut history: Vec<_> = (1..=end).filter(|&group| group != hole).collect();
        if order == GroupOrder::Descending {
            history.reverse();
        }
        let first = history[0];
        link.send_keyframe(hole);
        let mut state = FetchStreamState::new(order);
        for &group in &history {
            // More live duplicates than the entire queue. Each successful
            // Fill record must free the matching pending copy before FIN.
            link.send_keyframe(group);
            let mut bytes = BytesMut::new();
            state
                .encode(
                    &video_record(group, 0, make_synthetic_vp8_keyframe()),
                    &mut ByteWriter::new(&mut bytes),
                )
                .unwrap();
            link.write(stream, bytes.freeze());
        }
        link.exchange();
        let prefix = video_times(&link.client.poll_events());
        assert_eq!(prefix.len(), history.len());
        assert!(
            prefix
                .into_iter()
                .eq(history.iter().map(|g| g * 33_000_000))
        );
        assert!(!link.client.can_accept_clean_upstream_eof());
        link.peer.send_stream(stream).finish().unwrap();
        link.exchange();
        assert_eq!(video_times(&link.client.poll_events()), [hole * 33_000_000]);
        // Delayed duplicates on both sides of the hole must not reappear.
        link.send_keyframe(first);
        link.send_keyframe(hole);
        link.send_keyframe(end + 1);
        assert_eq!(
            video_times(&link.client.poll_events()),
            [(end + 1) * 33_000_000]
        );
        assert!(link.client.can_accept_clean_upstream_eof());
        let (bi, replacement) = link.resubscribe_video_with_id(RequestId(6));
        link.accept_video(bi, replacement);
        link.send_keyframe(first);
        assert_eq!(
            video_times(&link.client.poll_events()),
            [first * 33_000_000]
        );
    }
}

#[tokio::test]
async fn late_fill_rejection_cannot_terminate_a_replacement_subscription() {
    let mut link = QuicLink::subscribed_video().await;
    let (_, update) = link.start_video_fill();
    let (bi, replacement) = link.resubscribe_video_with_id(RequestId(6));
    link.accept_video(bi, replacement);
    link.client.process_moqt_event(
        link.now,
        MoqtSessionEvent::RequestRejected {
            request_id: update,
            error_code: RequestErrorCode::ExcessiveLoad,
            retry_after: None,
            reason_bytes: 0,
        },
    );
    link.send_keyframe(2);
    let events = link.client.poll_events();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::RequestRejected { .. }))
    );
    assert_eq!(video_times(&events), [66_000_000]);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn publish_done_discards_unconfirmed_fill_but_releases_the_last_live_object() {
    use moq_formats::transport::messages::PublishDoneMessage;
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let (stream, update) = link.start_video_fill();
    let fill = link.open_fill(update);
    link.write(
        fill,
        fetch_records(&[video_record(0, 0, make_synthetic_vp8_keyframe())]),
    );
    link.peer.send_stream(fill).finish().unwrap();
    link.exchange();
    link.send_keyframe(1);
    assert!(link.client.poll_events().is_empty());
    // The terminal response covers two streams, but no REQUEST_OK ever
    // authorized the pending fill. Only the live frame may reach the sink.
    link.write(
        stream,
        RequestStreamMessage::PublishDone(PublishDoneMessage {
            status_code: PublishDoneCode::TrackEnded,
            stream_count: 2,
            reason_phrase: String::new(),
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.peer.send_stream(stream).finish().unwrap();
    link.exchange();
    let events = link.client.poll_events();
    assert_eq!(video_times(&events), [33_000_000], "{events:?}");
    assert!(events.iter().any(|event| matches!(event,
        MoqClientEngineEvent::FillAborted { request_id, subscription: RequestId(2) }
        if *request_id == update)));
    assert!(matches!(
        events.last(),
        Some(MoqClientEngineEvent::PublishDone {
            status_code: PublishDoneCode::TrackEnded,
            stream_count: 2,
            ..
        })
    ));
    assert!(link.client.subscriptions_finished());
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn publish_done_waits_for_late_streams_and_only_track_end_is_clean() {
    use moq_formats::transport::messages::PublishDoneMessage;
    for status_code in [
        PublishDoneCode::TrackEnded,
        PublishDoneCode::ExpiredAuthToken,
    ] {
        let mut link = QuicLink::subscribed_video().await;
        let stream = link.video_stream.unwrap();
        let _ = link.client.poll_events();
        // A keyframe request can cross the publisher's final PUBLISH_DONE.
        // Waiting for its reply must not turn a clean FIN into a rejection
        // while the last announced media stream is still in flight.
        assert!(link.client.request_keyframe(link.now));
        link.exchange();
        assert!(matches!(
            RequestStreamMessage::decode_exact(link.received(stream)).unwrap(),
            RequestStreamMessage::RequestUpdate(_)
        ));
        link.write(
            stream,
            RequestStreamMessage::PublishDone(PublishDoneMessage {
                status_code,
                stream_count: 1,
                reason_phrase: "PRIVATE_TERMINATION".to_owned(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        link.peer.send_stream(stream).finish().unwrap();
        link.exchange();
        assert!(!link.client.subscriptions_finished());
        assert!(link.client.poll_events().is_empty());
        link.send_keyframe(3);
        let events = link.client.poll_events();
        assert_eq!(video_times(&events), [99_000_000]);
        assert!(
            matches!(events.last(), Some(MoqClientEngineEvent::PublishDone {
            request_id: RequestId(2), status_code: code, stream_count: 1
        }) if *code == status_code),
            "{events:?}"
        );
        assert!(!format!("{events:?}").contains("PRIVATE_TERMINATION"));
        assert_eq!(
            link.client.subscriptions_finished(),
            status_code == PublishDoneCode::TrackEnded
        );
        assert_eq!(
            link.client.protocol_failure().is_some(),
            status_code != PublishDoneCode::TrackEnded
        );
    }
}

#[tokio::test]
async fn catalog_fill_is_projected_and_namespace_scoped_credentials_never_follow_a_media_name() {
    let credential = AuthToken::UseValue {
        token_type: 42,
        token_value: Bytes::from_static(b"PRIVATE_CREDENTIAL"),
    };
    let mut link = QuicLink::connect(subscribe_mode(), false, Some(credential)).await;
    link.complete_setup();
    let control = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Subscribe(catalog) =
        RequestStreamMessage::decode_exact(link.received(control)).unwrap()
    else {
        panic!("expected catalog SUBSCRIBE")
    };
    assert!(
        catalog
            .parameters
            .iter()
            .any(|p| matches!(p, MessageParameter::AuthorizationToken(_)))
    );
    let id = catalog.request_id;
    let fill = link.open_fill(id);
    let raw = Bytes::from_static(
        br#"{"version":"draft-02","tracks":[
        {"name":"video","namespace":"foreign","isLive":true,"packaging":"loc","codec":"vp8",
         "role":"video","framerate":30,"bitrate":600000,"authInfo":{"cat":"PRIVATE_CATALOG"},
         "connectionURI":"moqt://PRIVATE_CATALOG"}]}"#,
    );
    let object = catalog_record(0, raw.clone());
    link.write(fill, fetch_records(&[object]));
    link.peer.send_stream(fill).finish().unwrap();
    link.exchange();
    assert!(link.client.ingest.catalog().is_none());
    link.write(
        control,
        RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: TrackAlias(1),
            parameters: vec![MessageParameter::LargestObject(Location::ZERO)],
            track_properties: Vec::new(),
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    let media = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Subscribe(video) =
        RequestStreamMessage::decode_exact(link.received(media)).unwrap()
    else {
        panic!("expected media SUBSCRIBE")
    };
    assert_ne!(video.track.namespace, catalog.track.namespace);
    assert_eq!(video.track.name_str(), Some("video"));
    assert!(
        !video
            .parameters
            .iter()
            .any(|p| matches!(p, MessageParameter::AuthorizationToken(_)))
    );
    let events = link.client.tap().snapshot();
    assert!(
        events
            .iter()
            .any(|(_, e)| matches!(e, TapEvent::TransportUnit {
        kind: TapTransportKind::MoqObject {
            request_id, delivery: TapMoqDelivery::Fill { subscription_id, subgroup_id: Some(0) }, ..
        }, payload, ..
    } if *request_id == id.0 && *subscription_id == id.0 && payload.is_empty()))
    );
    assert!(events.iter().any(|(_, e)| matches!(e, TapEvent::Signaling(
        TapSignalingEvent::MsfCatalog { direction: TapDir::Rx, raw_json, .. }
    ) if raw_json != &raw && !raw_json.windows(b"PRIVATE_CATALOG".len()).any(|w| w == b"PRIVATE_CATALOG"))));
}

#[tokio::test]
async fn reset_before_update_ok_releases_live_but_keeps_the_admission_deadline() {
    let mut link = QuicLink::subscribed_video().await;
    let _ = link.client.poll_events();
    let (stream, id) = link.start_video_fill();
    let fill = link.open_fill(id);
    link.send_keyframe(1);
    assert!(video_times(&link.client.poll_events()).is_empty());
    link.peer
        .send_stream(fill)
        .reset(VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap())
        .unwrap();
    link.exchange();
    let events = link.client.poll_events();
    assert_eq!(video_times(&events), [33_000_000]);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, MoqClientEngineEvent::FillAborted {
        request_id, ..
    } if *request_id == id))
    );
    assert!(!link.client.can_accept_clean_upstream_eof());
    link.accept_fill(stream, Some(Location::ZERO));
    assert!(link.client.can_accept_clean_upstream_eof());
    assert!(link.client.poll_events().is_empty());
}

#[tokio::test]
async fn request_error_preserves_retry_hint_and_omits_private_reason() {
    for retry_interval_ms in [None, Some(0), Some(1234)] {
        let mut link = QuicLink::with_video_catalog().await;
        let (stream, id) = link.video_subscription();
        link.write(
            stream,
            RequestStreamMessage::RequestError(RequestErrorMessage {
                error_code: RequestErrorCode::ExcessiveLoad,
                retry_interval_ms,
                reason_phrase: "PRIVATE_REQUEST_DETAIL".into(),
                details: vec![],
            })
            .encode_to_bytes()
            .unwrap(),
        );
        link.peer.send_stream(stream).finish().unwrap();
        link.exchange();
        let events = link.client.poll_events();
        assert!(events.iter().any(|event| matches!(event,
            MoqClientEngineEvent::RequestRejected {
                request_id,
                code: RequestErrorCode::ExcessiveLoad,
                retry_after,
            } if *request_id == id && *retry_after == retry_interval_ms.map(Duration::from_millis)
        )), "{events:?}");
        assert!(!format!("{events:?}").contains("PRIVATE_REQUEST_DETAIL"));
    }
}

#[tokio::test]
async fn object_streams_restore_media_order_and_keep_each_wire_source() {
    let mut link = QuicLink::subscribed_object_video().await;
    link.send_video_object(3, 1);
    assert!(video_times(&link.client.poll_events()).is_empty());
    assert!(!link.client.can_accept_clean_upstream_eof());
    link.send_video_object(3, 0);
    let events = link.client.poll_events();
    assert_eq!(video_times(&events), [0, 33_000_000], "{events:?}");
    assert!(link.client.can_accept_clean_upstream_eof());

    let tap = link.client.tap().snapshot();
    let sources: Vec<_> = tap
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                id,
                direction: TapDir::Rx,
                kind:
                    TapTransportKind::MoqObject {
                        delivery:
                            TapMoqDelivery::Subgroup {
                                track_alias: 2,
                                subgroup_id,
                            },
                        group_id: 3,
                        object_id,
                        ..
                    },
                ..
            } => {
                assert_eq!(subgroup_id, object_id);
                Some((*object_id, *id))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        sources
            .iter()
            .map(|(object, _)| *object)
            .collect::<Vec<_>>(),
        [1, 0]
    );
    for event in &events {
        if let MoqClientEngineEvent::Frame(item) = event
            && item.frame.is_video_key_frame()
        {
            let (object, unit) = sources
                .iter()
                .find(|(object, _)| {
                    *object * 33_000_000 == item.frame.get_presentation_timestamp_ns()
                })
                .unwrap();
            assert!(
                tap.iter().any(|(_, event)| matches!(
                    event, TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, units, .. })
                        if *frame_seq == item.frame_seq && units.as_slice() == [*unit]
                )),
                "incorrect source for object {object}"
            );
        }
    }
}

#[tokio::test]
async fn an_object_gap_precedes_the_next_group_and_a_mapping_change_retires_stale_samples() {
    for rebound in [false, true] {
        let mut link = QuicLink::subscribed_object_video().await;
        link.send_video_object(1, 1);
        assert!(link.client.poll_events().is_empty());
        if rebound {
            link.send_catalog_snapshot(GroupId(2), Bytes::from_static(VIDEO_CATALOG));
        }
        link.send_video_object(2, 0);
        let events = link.client.poll_events();
        let gap = events.iter().position(|event| matches!(event,
            MoqClientEngineEvent::ObjectRejected { error, .. }
                if matches!(error.as_ref(), ObjectFailure::ObjectGap { group: 1, object: 1 })
        )).unwrap();
        let frame = events
            .iter()
            .position(|event| {
                matches!(event, MoqClientEngineEvent::Frame(item)
            if item.frame.is_video_key_frame())
            })
            .unwrap();
        assert!(gap < frame, "{events:?}");
        assert_eq!(video_times(&events), [0]);
        assert!(link.client.fetches.order.is_empty());
    }
}

#[tokio::test]
async fn a_narrow_fill_cannot_erase_an_earlier_live_hole() {
    let mut link = QuicLink::subscribed_object_video().await;
    link.send_video_object(0, 1);
    assert!(link.client.poll_events().is_empty());
    let pos = Location {
        group: GroupId(0),
        object: ObjectId(2),
    };
    let (stream, update) = link.start_video_fill_with(LocationFilter::AbsoluteRange {
        start: pos,
        end: pos,
    });
    link.accept_fill(stream, Some(pos));
    let data = link.open_fill(update);
    link.write(
        data,
        fetch_records(&[video_record(0, 2, make_synthetic_vp8_keyframe())]),
    );
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    assert!(link.client.poll_events().is_empty());
    assert!(!link.client.can_accept_clean_upstream_eof());
    link.send_video_object(0, 0);
    let events = link.client.poll_events();
    assert_eq!(
        video_times(&events),
        [0, 33_000_000, 66_000_000],
        "{events:?}"
    );
    assert!(link.client.can_accept_clean_upstream_eof());
}
