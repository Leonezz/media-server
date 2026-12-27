use moq_formats::transport::{
    data_streams::{
        FetchHeader, FetchObjectRecord, SubgroupHeader, SubgroupIdMode, SubgroupObjectRecord,
        UniStreamHeader,
    },
    error_codes::StreamResetErrorCode,
    messages::{FetchOkMessage, RequestStreamMessage, SubscribeOkMessage},
};
use quinn_proto::{Dir, StreamId, VarInt};
use wire_codec::{WireDecode, WireEncode, WireEncodeWith};

use super::{transport::QuicLink, *};

impl QuicLink {
    async fn with_video_catalog(credit: RequestId) -> Self {
        Self::with_video_catalog_mode(
            credit,
            MoqSessionMode::PullSubscribe {
                want_video: true,
                want_audio: false,
                filter: SubscriptionFilter::LatestObject,
                group_order: GroupOrder::Ascending,
            },
        )
        .await
    }

    async fn with_video_catalog_mode(credit: RequestId, mode: MoqSessionMode) -> Self {
        let mut link = QuicLink::before_setup_mode(mode).await;
        link.complete_setup(credit);
        assert!(!link.client.is_subscribe_setup_completed());
        assert!(!link.client.can_accept_clean_upstream_eof());

        // Accept SUBSCRIBE("catalog") on request 0 and deliver MSF catalog snapshot.
        let cat_bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Subscribe(cat_req) =
            RequestStreamMessage::decode_exact(link.received(cat_bi)).unwrap()
        else {
            panic!("expected catalog SUBSCRIBE");
        };
        assert_eq!(cat_req.track.name, "catalog");
        link.write(
            cat_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                request_id: cat_req.request_id,
                track_alias: TrackAlias(1),
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );

        let mut egress = MoqEgressEngine::new(2);
        let _ = egress
            .push_frame(&MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            })
            .unwrap();
        let cat_obj = egress
            .latest_cached_group(MoqStandardTrackKind::Catalog)
            .into_iter()
            .next()
            .unwrap();
        let cat_uni = link.peer.streams().open(Dir::Uni).unwrap();
        let mut cat_wire = UniStreamHeader::Subgroup(SubgroupHeader {
            track_alias: TrackAlias(1),
            group_id: cat_obj.group_id,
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
                payload: cat_obj.payload,
            }
            .encode_with_to_bytes(false)
            .unwrap(),
        );
        link.write(cat_uni, cat_wire.into());
        link.peer.send_stream(cat_uni).finish().unwrap();
        link.exchange();

        link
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
        assert_eq!(vid_req.track.name, "video");
        (vid_bi, vid_req.request_id)
    }

    async fn subscribed_video(credit: RequestId) -> Self {
        let mut link = Self::with_video_catalog(credit).await;
        let (vid_bi, video_id) = link.video_subscription();
        link.accept_video(vid_bi, video_id);
        assert!(link.client.is_subscribe_setup_completed());
        assert!(link.client.can_accept_clean_upstream_eof());
        link
    }

    fn accept_video(&mut self, vid_bi: StreamId, video_id: RequestId) {
        self.write(
            vid_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                request_id: video_id,
                track_alias: TrackAlias(2),
                parameters: Vec::new(),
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

    fn start_video_fetch(&mut self) -> (StreamId, RequestId) {
        let mode = FetchMode::Standalone {
            track: FullTrackName::new(self.client.namespace.clone(), "video"),
            start: Location::ZERO,
            end: Location::ZERO,
        };
        let request_id = self
            .client
            .send_fetch(self.now, mode, GroupOrder::Ascending)
            .unwrap();
        self.exchange();
        let request = self.peer.streams().accept(Dir::Bi).unwrap();
        (request, request_id)
    }

    fn accept_join(
        &mut self,
        request: StreamId,
        request_id: RequestId,
        order: GroupOrder,
        end: u64,
    ) {
        self.write(
            request,
            RequestStreamMessage::FetchOk(FetchOkMessage {
                request_id,
                group_order: order,
                end_of_track: false,
                end_location: Location {
                    group: GroupId(end),
                    object: ObjectId(0),
                },
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        self.peer.send_stream(request).finish().unwrap();
        self.exchange();
    }

    fn write_fetched_keyframe(&mut self, data: StreamId, group: u64) {
        self.write(
            data,
            FetchObjectRecord {
                group_id: GroupId(group),
                subgroup_id: SubgroupId(0),
                object_id: ObjectId(0),
                publisher_priority: Default::default(),
                properties: vec![LocProperty::Timestamp(group * 33_000)],
                status: ObjectStatus::Normal,
                payload: make_synthetic_vp8_keyframe(),
            }
            .encode_to_bytes()
            .unwrap(),
        );
    }

    fn accept_fetch(&mut self, request: StreamId, request_id: RequestId) {
        self.write(
            request,
            RequestStreamMessage::FetchOk(FetchOkMessage {
                request_id,
                group_order: GroupOrder::Ascending,
                end_of_track: true,
                end_location: Location::ZERO,
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        self.peer.send_stream(request).finish().unwrap();
        assert!(self.send_to_client());
        self.exchange();
    }
}

#[tokio::test]
async fn joining_fetch_uses_the_acknowledged_media_request_on_the_wire() {
    use crate::engine::JoiningFetch;
    for start in [
        JoiningFetch::Relative { start_offset: 1 },
        JoiningFetch::Absolute {
            start_group: GroupId(0),
        },
    ] {
        let mut link = QuicLink::with_video_catalog(RequestId(64)).await;
        let (video, id) = link.video_subscription();
        link.client.arm_joining_fetch(start);
        assert!(link.client.joining_fetch_mode(start).is_none());
        link.accept_video(video, id);
        let expected = match start {
            JoiningFetch::Relative { .. } => FetchMode::RelativeJoining {
                joining_request_id: id,
                joining_start_offset: 1,
            },
            JoiningFetch::Absolute { .. } => FetchMode::AbsoluteJoining {
                joining_request_id: id,
                joining_start_group: GroupId(0),
            },
        };
        link.exchange();
        let stream = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Fetch(request) =
            RequestStreamMessage::decode_exact(link.received(stream)).unwrap()
        else {
            panic!("expected joining FETCH")
        };
        assert_ne!(request.request_id, id);
        assert_eq!(request.mode, expected);
    }
}

#[tokio::test]
async fn resubscribe_drops_old_partial_group_and_replays_new_early_group_only_after_accept() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
    let control = link.peer.streams().accept(Dir::Bi).unwrap();
    // MAX_REQUEST_ID with a complete but overlong payload.
    link.write(control, Bytes::from_static(&[0x15, 0, 2, 5, 6]));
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
    assert_eq!(report.code(), "moq.protocol_violation");
    assert_eq!(report.frames()[0].operation(), "moq.control");
    assert!(yams_diagnostics::find_source::<moq_formats::errors::MoqFormatError>(&error).is_some());
    link.client.drive(link.now);
    assert!(link.client.poll_events().is_empty());
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn only_the_agreed_success_close_can_finish_a_ready_stream() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
async fn a_peer_close_keeps_the_number_and_discards_the_phrase() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
async fn expired_fetch_cannot_be_revived_by_late_response_or_final_data() {
    for response_pending in [true, false] {
        let mut link = QuicLink::subscribed_video(RequestId(64)).await;
        let _ = link.client.poll_events();
        let (bi, id) = link.start_video_fetch();
        if !response_pending {
            link.accept_fetch(bi, id);
        }
        link.now += MoqtEngineConfig::default().setup_timeout + Duration::from_millis(1);
        if response_pending {
            link.accept_fetch(bi, id);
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
        assert_eq!(
            link.client.protocol_failure(),
            Some("FETCH response timeout")
        );
        assert!(!link.client.fetches.pending());
        assert!(
            !link
                .client
                .driver
                .moqt()
                .unwrap()
                .has_unsettled_pull_streams()
        );
        assert!(!link.client.can_accept_clean_upstream_eof());
    }
}

fn is_credit_error(event: &MoqClientEngineEvent) -> bool {
    matches!(event, MoqClientEngineEvent::ProtocolError(cause)
        if matches!(cause.as_ref(), MoqProtoError::RequestUnavailable))
}

#[tokio::test]
async fn pull_subscribe_and_fetch_fail_on_missing_credit() {
    // 1. PullSubscribe with 0 request credit fails immediately on SETUP.
    let mut sub_zero = QuicLink::before_setup_mode(MoqSessionMode::PullSubscribe {
        want_video: true,
        want_audio: true,
        filter: SubscriptionFilter::LatestObject,
        group_order: GroupOrder::Ascending,
    })
    .await;
    assert!(!sub_zero.client.is_subscribe_setup_completed());
    assert!(!sub_zero.client.can_accept_clean_upstream_eof());
    sub_zero.complete_setup(RequestId(0));
    let evs = sub_zero.client.poll_events();
    assert!(evs.iter().any(is_credit_error), "{evs:?}");

    // 2. PullFetch with 0 request credit fails immediately on SETUP.
    let mut fetch_zero = QuicLink::before_setup_mode(MoqSessionMode::PullFetch {
        track_name: "video".to_owned(),
        start: Location::ZERO,
        end: Location {
            group: GroupId(1),
            object: ObjectId(0),
        },
        group_order: GroupOrder::Ascending,
    })
    .await;
    fetch_zero.complete_setup(RequestId(0));
    let fetch_evs = fetch_zero.client.poll_events();
    assert!(fetch_evs.iter().any(is_credit_error), "{fetch_evs:?}");

    let mut link = QuicLink::with_video_catalog(RequestId(2)).await;
    let credit_evs = link.client.poll_events();
    assert!(
        credit_evs.iter().any(is_credit_error),
        "exhausted credit on post-catalog track SUBSCRIBE must fail explicitly: {credit_evs:?}"
    );

    assert!(!link.client.is_subscribe_setup_completed());
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn request_fin_before_subscribe_ok_cannot_complete_setup_or_eof() {
    let mut link = QuicLink::with_video_catalog(RequestId(4)).await;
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
async fn exhausted_credit_for_in_session_fetch_is_explicit() {
    let mut link = QuicLink::subscribed_video(RequestId(4)).await;
    let _ = link.client.poll_events();
    let mode = FetchMode::Standalone {
        track: FullTrackName::new(link.client.namespace.clone(), "video"),
        start: Location::ZERO,
        end: Location::ZERO,
    };
    let _ = link
        .client
        .send_fetch(link.now, mode, GroupOrder::Ascending);
    link.exchange();
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    let events = link.client.poll_events();
    assert!(events.iter().any(is_credit_error), "{events:?}");
    assert!(!link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn unfinished_video_blocks_eof_until_fin() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
    let video = link.open_video(0);
    link.peer.send_stream(video).finish().unwrap();
    link.exchange();
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn reset_of_partial_video_is_not_clean_eof() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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

    // A late historical error is still reported to ordered consumers.
    // It cannot invalidate a keyframe already received in group 2.
    let (request, request_id) = link.start_video_fetch();
    link.accept_fetch(request, request_id);
    let stream = link.peer.streams().open(Dir::Uni).unwrap();
    link.write(
        stream,
        UniStreamHeader::Fetch(FetchHeader { request_id })
            .encode_to_bytes()
            .unwrap(),
    );
    link.write(
        stream,
        FetchObjectRecord {
            group_id: GroupId(0),
            subgroup_id: SubgroupId(0),
            object_id: ObjectId(0),
            publisher_priority: Default::default(),
            properties: vec![LocProperty::Timestamp(0)],
            status: ObjectStatus::Normal,
            payload: Bytes::from_static(&[0x51, 0, 0, 0x55]),
        }
        .encode_to_bytes()
        .unwrap(),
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
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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

#[tokio::test]
async fn fetch_data_fin_waits_for_fetch_ok() {
    let mut link = QuicLink::before_setup_mode(MoqSessionMode::PullFetch {
        track_name: "catalog".to_owned(),
        start: Location::ZERO,
        end: Location::ZERO,
        group_order: GroupOrder::Ascending,
    })
    .await;
    link.complete_setup(RequestId(4));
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

    link.accept_fetch(request, request_id);
    let events = link.client.poll_events();
    assert!(
        matches!(events.as_slice(), [MoqClientEngineEvent::FetchCompleted(batch)] if batch.objects.is_empty()),
        "{events:?}"
    );
}

#[tokio::test]
async fn standalone_fetch_keeps_raw_objects_and_stops_decoding_at_the_first_gap() {
    for early in [false, true] {
        let mut link = QuicLink::with_video_catalog_mode(
            RequestId(64),
            MoqSessionMode::PullFetch {
                track_name: "video".to_owned(),
                start: Location::ZERO,
                end: Location {
                    group: GroupId(0),
                    object: ObjectId(2),
                },
                group_order: GroupOrder::Ascending,
            },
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
            link.accept_fetch(request, id);
        }
        let stream = link.peer.streams().open(Dir::Uni).unwrap();
        link.write(
            stream,
            UniStreamHeader::Fetch(FetchHeader { request_id: id })
                .encode_to_bytes()
                .unwrap(),
        );
        let corrupt = Bytes::from_static(&[0x51, 0, 0, 0x55]);
        for (i, payload) in [
            make_synthetic_vp8_keyframe(),
            corrupt.clone(),
            make_synthetic_vp8_keyframe(),
        ]
        .into_iter()
        .enumerate()
        {
            link.write(
                stream,
                FetchObjectRecord {
                    group_id: GroupId(0),
                    subgroup_id: SubgroupId(0),
                    object_id: ObjectId(i as u64),
                    publisher_priority: Default::default(),
                    properties: vec![LocProperty::Timestamp(i as u64 * 33_000)],
                    status: ObjectStatus::Normal,
                    payload,
                }
                .encode_to_bytes()
                .unwrap(),
            );
        }
        link.peer.send_stream(stream).finish().unwrap();
        link.exchange();
        if early {
            assert!(link.client.poll_events().is_empty());
            link.accept_fetch(request, id);
        }
        let events = link.client.poll_events();
        let [MoqClientEngineEvent::FetchCompleted(batch)] = events.as_slice() else {
            panic!("{events:?}")
        };
        assert_eq!(batch.objects.len(), 3);
        assert_eq!(batch.objects[1].payload, corrupt);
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
            "object=1",
            "moq.decode_video",
            "codec=vp8",
        ] {
            assert!(report.to_string().contains(part), "{report}");
        }
    }
}

#[tokio::test]
async fn in_session_fetch_does_not_publish_a_frame_before_fetch_ok() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
    let _ = link.client.poll_events();
    let (request, request_id) = link.start_video_fetch();
    let header = UniStreamHeader::Fetch(FetchHeader { request_id });
    let data = link.peer.streams().open(Dir::Uni).unwrap();
    link.write(data, header.encode_to_bytes().unwrap());
    let object = FetchObjectRecord {
        group_id: GroupId(0),
        subgroup_id: SubgroupId(0),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![LocProperty::Timestamp(0)],
        status: ObjectStatus::Normal,
        payload: make_synthetic_vp8_keyframe(),
    }
    .encode_to_bytes()
    .unwrap();
    link.write(data, object);
    link.peer.send_stream(data).finish().unwrap();
    link.exchange();
    assert!(!link.client.can_accept_clean_upstream_eof());
    assert!(
        link.client.poll_events().is_empty(),
        "unaccepted FETCH data leaked into the live sink"
    );
    link.accept_fetch(request, request_id);
    let samples = link.client.poll_events().into_iter().filter(|event|
        matches!(event, MoqClientEngineEvent::Frame(item) if item.frame.is_video_key_frame())
    ).count();
    assert_eq!(samples, 1);
    assert!(link.client.can_accept_clean_upstream_eof());
}

#[tokio::test]
async fn keepalive_cannot_leave_an_in_session_fetch_response_pending_forever() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
    let _ = link.client.poll_events();
    let _ = link.start_video_fetch();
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
async fn stalled_in_session_fetch_stream_after_fetch_ok_times_out_and_cleans_up() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
    let _ = link.client.poll_events();
    let (request, request_id) = link.start_video_fetch();
    link.accept_fetch(request, request_id);
    assert!(link.client.fetches.pending());

    let setup_timeout = MoqtEngineConfig::default().setup_timeout;
    let data = link.peer.streams().open(Dir::Uni).unwrap();
    let header = UniStreamHeader::Fetch(FetchHeader { request_id });
    link.write(data, header.encode_to_bytes().unwrap());
    let object = FetchObjectRecord {
        group_id: GroupId(0),
        subgroup_id: SubgroupId(0),
        object_id: ObjectId(0),
        publisher_priority: Default::default(),
        properties: vec![LocProperty::Timestamp(0)],
        status: ObjectStatus::Normal,
        payload: make_synthetic_vp8_keyframe(),
    }
    .encode_to_bytes()
    .unwrap();

    // Arrival of a FETCH object before deadline refreshes the stream completion timer.
    link.now += setup_timeout - Duration::from_secs(1);
    link.write(data, object);
    link.exchange();
    let _ = link.client.poll_events();
    assert!(link.client.protocol_failure().is_none());
    assert!(link.client.fetches.pending());

    // Stalling without FIN past the refreshed deadline fails and cleans up unsettled FETCH state.
    link.now += setup_timeout;
    link.client.handle_timeout(link.now);
    let events = link.client.poll_events();
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::ProtocolError(_))),
        "{events:?}"
    );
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
async fn headerless_reset_stream_during_in_session_fetch_cleans_up_unsettled_fetch_state() {
    let mut link = QuicLink::subscribed_video(RequestId(64)).await;
    let _ = link.client.poll_events();
    let (request, request_id) = link.start_video_fetch();
    link.accept_fetch(request, request_id);
    assert!(link.client.fetches.pending());

    // Peer opens unidirectional stream for FETCH and immediately resets it (QUIC discards header!).
    let data = link.peer.streams().open(Dir::Uni).unwrap();
    let reason = VarInt::from_u64(StreamResetErrorCode::InternalError.to_code()).unwrap();
    link.peer.send_stream(data).reset(reason).unwrap();
    link.exchange();

    let events = link.client.poll_events();
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::ProtocolError(_))),
        "{events:?}"
    );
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
async fn runtime_layer_switch_to_unknown_or_unanswered_track_times_out_within_setup_timeout() {
    use moq_formats::msf::{MSF_CATALOG_VERSION, MsfCatalog, MsfCatalogDocument, MsfPackaging};

    // 1. Unknown layer switch on video-only session emits VideoTrack { active: false } and fails at setup_timeout.
    {
        let mut link = QuicLink::subscribed_video(RequestId(64)).await;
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
        let mut link = QuicLink::subscribed_video(RequestId(64)).await;
        let _ = link.client.poll_events();

        // Push a two-layer catalog update (`video` + `video_hd`)
        let two_layer = MsfCatalog {
            version: MSF_CATALOG_VERSION,
            generated_at: None,
            is_complete: Some(true),
            tracks: vec![
                MsfTrack {
                    namespace: None,
                    name: "video".to_owned(),
                    packaging: MsfPackaging::Loc,
                    role: Some(MsfTrackRole::Video),
                    is_live: true,
                    stream_mapping: None,
                    codec: Some(WebCodecsCodec::Vp8),
                    width: Some(320),
                    height: Some(180),
                    framerate: Some(30.0),
                    bitrate: None,
                    timescale: Some(1_000_000),
                    samplerate: None,
                    channel_config: None,
                    init_data: None,
                    sframe: None,
                    render_group: None,
                    alt_group: None,
                    depends: Vec::new(),
                },
                MsfTrack {
                    namespace: None,
                    name: "video_hd".to_owned(),
                    packaging: MsfPackaging::Loc,
                    role: Some(MsfTrackRole::Video),
                    is_live: true,
                    stream_mapping: None,
                    codec: Some(WebCodecsCodec::Vp8),
                    width: Some(1280),
                    height: Some(720),
                    framerate: Some(30.0),
                    bitrate: None,
                    timescale: Some(1_000_000),
                    samplerate: None,
                    channel_config: None,
                    init_data: None,
                    sframe: None,
                    render_group: None,
                    alt_group: None,
                    depends: Vec::new(),
                },
            ],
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
        link.write(
            back_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                request_id: back_req.request_id,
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
        link.complete_setup(RequestId(16));
        assert!(
            link.client.pending_setup().is_some(),
            "SERVER_SETUP alone must not finish PublishNamespace setup before REQUEST_OK"
        );
        let ns_bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::PublishNamespace(ns_req) =
            RequestStreamMessage::decode_exact(link.received(ns_bi)).unwrap()
        else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        link.write(
            ns_bi,
            RequestStreamMessage::RequestOk(moq_formats::transport::messages::RequestOkMessage {
                request_id: ns_req.request_id,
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

    // 2. PullFetch: pending_setup stays Some until FETCH_OK + catalog SUBSCRIBE_OK
    {
        let mut link = QuicLink::before_setup_mode(MoqSessionMode::PullFetch {
            track_name: "video".to_owned(),
            start: Location::ZERO,
            end: Location::ZERO,
            group_order: GroupOrder::Ascending,
        })
        .await;
        link.complete_setup(RequestId(16));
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

        link.accept_fetch(fetch_bi, fetch_id);
        assert!(
            link.client.pending_setup().is_some(),
            "PullFetch needing catalog must wait for catalog SUBSCRIBE_OK"
        );

        link.write(
            cat_bi,
            RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
                request_id: cat_id,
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

#[tokio::test]
async fn joining_fetch_splices_overlap_once_even_with_early_live_and_reordered_fin() {
    use crate::engine::JoiningFetch;
    for (early_ok, empty) in [(true, false), (false, false), (false, true)] {
        let mut link = QuicLink::with_video_catalog(RequestId(64)).await;
        let (video, id) = link.video_subscription();
        link.client
            .arm_joining_fetch(JoiningFetch::Relative { start_offset: 1 });
        link.send_keyframe(2);
        link.accept_video(video, id);
        let bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Fetch(fetch) =
            RequestStreamMessage::decode_exact(link.received(bi)).unwrap()
        else {
            panic!("expected joining FETCH")
        };
        let request_id = fetch.request_id;
        let accept =
            |link: &mut QuicLink| link.accept_join(bi, request_id, GroupOrder::Ascending, 2);
        if early_ok {
            accept(&mut link);
        }
        link.send_keyframe(4);
        link.send_keyframe(3);
        let events = link.client.poll_events();
        assert!(
            !events.iter().any(
                |e| matches!(e, MoqClientEngineEvent::Frame(f) if f.frame.is_video_key_frame())
            ),
            "{events:?}"
        );
        let data = link.peer.streams().open(Dir::Uni).unwrap();
        link.write(
            data,
            UniStreamHeader::Fetch(FetchHeader { request_id })
                .encode_to_bytes()
                .unwrap(),
        );
        if !empty {
            for group in 1..=2 {
                link.write_fetched_keyframe(data, group);
            }
        }
        link.exchange();
        let mut events = link.client.poll_events();
        if early_ok && !empty {
            assert!(
                events.iter().any(
                    |e| matches!(e, MoqClientEngineEvent::Frame(f) if f.frame.is_video_key_frame())
                ),
                "FETCH_OK must allow historical delivery before FIN"
            );
        } else {
            assert!(events.is_empty());
        }
        link.peer.send_stream(data).finish().unwrap();
        link.exchange();
        if !early_ok {
            assert!(link.client.poll_events().is_empty());
            accept(&mut link);
        }
        link.send_keyframe(2);
        events.extend(link.client.poll_events());
        let times: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                MoqClientEngineEvent::Frame(f) if f.frame.is_video_key_frame() => {
                    Some(f.frame.get_presentation_timestamp_ns())
                }
                _ => None,
            })
            .collect();
        assert_eq!(times.len(), if empty { 3 } else { 4 }, "{events:?}");
        assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
        assert!(link.client.can_accept_clean_upstream_eof(), "{events:?}");
    }
}

#[tokio::test]
async fn long_join_suppresses_overlap_before_and_after_fin_without_filling_sparse_holes() {
    use crate::engine::JoiningFetch;
    let end = MAX_PENDING_ACCEPT_EVENTS as u64 + 2;
    let hole = end / 2;
    for order in [GroupOrder::Descending, GroupOrder::Ascending] {
        let mut link = QuicLink::with_video_catalog_mode(
            RequestId(64),
            MoqSessionMode::PullSubscribe {
                want_video: true,
                want_audio: false,
                filter: SubscriptionFilter::LatestObject,
                group_order: order,
            },
        )
        .await;
        let (video, id) = link.video_subscription();
        link.client.arm_joining_fetch(JoiningFetch::Absolute {
            start_group: GroupId(1),
        });
        let mut history: Vec<_> = (1..=end).filter(|&g| g != hole).collect();
        if order == GroupOrder::Descending {
            history.reverse();
        }
        // The first historical object may arrive on the live path before SUBSCRIBE_OK.
        let first = history[0];
        link.send_keyframe(first);
        link.accept_video(video, id);
        let bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Fetch(fetch) =
            RequestStreamMessage::decode_exact(link.received(bi)).unwrap()
        else {
            panic!("expected joining FETCH")
        };
        let request_id = fetch.request_id;
        link.accept_join(bi, request_id, order, end);
        link.send_keyframe(hole);
        let data = link.peer.streams().open(Dir::Uni).unwrap();
        link.write(
            data,
            UniStreamHeader::Fetch(FetchHeader { request_id })
                .encode_to_bytes()
                .unwrap(),
        );
        for &group in &history {
            if order == GroupOrder::Ascending && group != first {
                // More overlaps than the entire pending queue. History must
                // release each live copy before FIN to keep making progress.
                link.send_keyframe(group);
            }
            link.write_fetched_keyframe(data, group);
        }
        link.exchange();
        let pictures = |link: &mut QuicLink| {
            link.client
                .poll_events()
                .into_iter()
                .filter_map(|event| match event {
                    MoqClientEngineEvent::Frame(item) if item.frame.is_video_key_frame() => {
                        Some(item.frame.get_presentation_timestamp_ns())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let prefix = pictures(&mut link);
        assert_eq!(prefix.len(), history.len());
        assert!(
            prefix
                .iter()
                .copied()
                .eq(history.iter().map(|g| g * 33_000_000))
        );
        assert!(!link.client.can_accept_clean_upstream_eof());
        link.peer.send_stream(data).finish().unwrap();
        link.exchange();
        assert_eq!(pictures(&mut link), [hole * 33_000_000]);
        link.send_keyframe(first);
        link.send_keyframe(hole);
        link.send_keyframe(end + 1);
        assert_eq!(pictures(&mut link), [(end + 1) * 33_000_000]);
        assert!(link.client.can_accept_clean_upstream_eof());
        // A new request may legitimately reuse the same track, alias, and locations.
        let (bi, replacement) = link.resubscribe_video_with_id(RequestId(6));
        link.accept_video(bi, replacement);
        link.send_keyframe(first);
        assert_eq!(pictures(&mut link), [first * 33_000_000]);
    }
}

#[tokio::test]
async fn late_join_rejection_cannot_terminate_a_replacement_subscription() {
    use crate::engine::JoiningFetch;
    let mut link = QuicLink::with_video_catalog(RequestId(64)).await;
    let (video, id) = link.video_subscription();
    link.client
        .arm_joining_fetch(JoiningFetch::Relative { start_offset: 1 });
    link.accept_video(video, id);
    let stream = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Fetch(fetch) =
        RequestStreamMessage::decode_exact(link.received(stream)).unwrap()
    else {
        panic!("expected joining FETCH")
    };
    let _ = link.client.poll_events();
    let (bi, replacement) = link.resubscribe_video_with_id(RequestId(6));
    link.accept_video(bi, replacement);
    link.client.process_moqt_event(
        link.now,
        MoqtSessionEvent::RequestRejected {
            request_id: fetch.request_id,
            error_code: RequestErrorCode::TrackDoesNotExist,
            reason_bytes: 0,
        },
    );
    link.send_keyframe(2);
    let events = link.client.poll_events();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::RequestRejected { .. })),
        "{events:?}"
    );
    assert!(
        events.iter().any(
            |ev| matches!(ev, MoqClientEngineEvent::Frame(item) if item.frame.is_video_key_frame())
        ),
        "{events:?}"
    );
    assert!(link.client.can_accept_clean_upstream_eof());
}
