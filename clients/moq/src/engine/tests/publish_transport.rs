use moq_formats::transport::{
    data_streams::{FetchRangeKind, FetchStreamState, SubgroupObjectRecord, UniStreamHeader},
    error_codes::StreamResetErrorCode,
    messages::{
        PublishRequest, RequestOkMessage, RequestStreamMessage, RequestUpdateMessage,
        SubscribeRequest, TrackStatusRequest,
    },
};
use moq_quinn_proto::{Dir, VarInt};
use wire_codec::{WireDecode, WireDecodeWith, WireEncode};

use super::{transport::QuicLink, *};

impl QuicLink {
    fn accept_publish(&mut self) -> PublishRequest {
        self.exchange();
        let id = self.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Publish(request) =
            RequestStreamMessage::decode_exact(self.received(id)).unwrap()
        else {
            panic!("expected PUBLISH");
        };
        assert_eq!(request.track.namespace, self.client.namespace);
        let ok = RequestStreamMessage::RequestOk(RequestOkMessage::default());
        self.write(id, ok.encode_to_bytes().unwrap());
        self.exchange();
        request
    }

    fn video_status(&mut self) -> Location {
        let status = self.peer.streams().open(Dir::Bi).unwrap();
        self.write(
            status,
            RequestStreamMessage::TrackStatus(TrackStatusRequest {
                request_id: RequestId::SERVER_INITIAL,
                track: FullTrackName::new(self.client.namespace.clone(), "video"),
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        self.exchange();
        let RequestStreamMessage::RequestOk(ok) =
            RequestStreamMessage::decode_exact(self.received(status)).unwrap()
        else {
            panic!("expected track status OK");
        };
        assert!(ok.properties().unwrap().dynamic_groups);
        ok.largest_object().unwrap()
    }

    fn received_fetch(&mut self, id: RequestId, order: GroupOrder) -> Vec<FetchObjectRecord> {
        let uni = self
            .peer
            .streams()
            .accept(Dir::Uni)
            .expect("missing FETCH stream");
        let (UniStreamHeader::Fetch(header), rest) =
            UniStreamHeader::decode_prefix(self.received(uni)).unwrap()
        else {
            panic!("expected a FETCH stream");
        };
        assert_eq!(header.request_id, id);
        let mut data = BytesMut::from(rest.as_ref());
        let mut decoder = FetchStreamState::new(order);
        let mut records = Vec::new();
        while !data.is_empty() {
            records.push(
                decoder
                    .try_decode(&mut data)
                    .unwrap()
                    .expect("complete FETCH record"),
            );
        }
        records
    }

    fn push_config(&mut self) {
        // Supply the frame rate up front so measuring the video cadence
        // does not add a catalog stream among the video GOPs.
        self.client
            .push_frame(
                self.now,
                &MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(media_core::StreamMetadata {
                        frame_rate: Some(30.0),
                        ..Default::default()
                    }),
                },
            )
            .unwrap();
        self.client
            .push_frame(
                self.now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Default::default())),
                    layer_id: None,
                },
            )
            .unwrap();
    }

    async fn announced_video(groups: u64) -> Self {
        let mut link = Self::before_setup(MoqPublishMode::PublishNamespace).await;
        link.complete_setup();
        let ns = link.peer.streams().accept(Dir::Bi).unwrap();
        assert!(matches!(
            RequestStreamMessage::decode_exact(link.received(ns)).unwrap(),
            RequestStreamMessage::PublishNamespace(_)
        ));
        link.write(
            ns,
            RequestStreamMessage::RequestOk(RequestOkMessage::default())
                .encode_to_bytes()
                .unwrap(),
        );
        link.exchange();
        link.push_config();
        for ts in (0..groups).map(|n| n * 33) {
            link.client
                .push_frame(link.now, &keyframe(ts, 256))
                .unwrap();
        }
        link.exchange();

        link
    }

    async fn draining_video() -> Self {
        let mut link = Self::before_setup(MoqPublishMode::PublishTracks).await;
        link.complete_setup();
        link.push_config();
        link.accept_publish();
        link.client.push_frame(link.now, &keyframe(0, 256)).unwrap();
        link.accept_publish();
        // Account for the catalog and first GOP before dropping any tail data.
        while link.peer.streams().accept(Dir::Uni).is_some() {}
        link.now += Duration::from_millis(30);
        link.peer.handle_timeout(link.now);
        link.exchange();
        link.client
            .push_frame(link.now, &keyframe(33, 8192))
            .unwrap();
        link.client.begin_graceful_push_drain(link.now);
        assert!(!link.client.is_push_drain_complete());
        link
    }
}

fn keyframe(timestamp_ms: u64, size: usize) -> MediaFrame {
    let mut vp8 = make_synthetic_vp8_keyframe().to_vec();
    vp8.resize(size, 0x44);
    MediaFrame::Video {
        frame_info: codec_common::video::VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            codec_common::MediaFrameTimestamp::with_timestamp_ms(timestamp_ms),
        ),
        payload: codec_common::video::VideoFrameUnit::Vp8 { frame: vp8.into() },
    }
}

#[tokio::test]
async fn restarting_the_same_publication_advances_every_track_past_the_last_group() {
    async fn publish() -> (TrackNamespace, GroupId, GroupId) {
        let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
        link.complete_setup();
        link.push_config();
        link.accept_publish();
        for ts in [0, 33, 66] {
            link.client
                .push_frame(link.now, &keyframe(ts, 256))
                .unwrap();
        }
        link.accept_publish();
        link.client.begin_graceful_push_drain(link.now);
        link.exchange();
        let mut groups = Vec::new();
        while let Some(id) = link.peer.streams().accept(Dir::Uni) {
            let (UniStreamHeader::Subgroup(header), bytes) =
                UniStreamHeader::decode_prefix(link.received(id)).unwrap()
            else {
                panic!("expected a subgroup");
            };
            SubgroupObjectRecord::decode_with_exact(bytes, header.has_properties).unwrap();
            groups.push(header.group_id);
        }
        let [catalog, first, second, last] = groups[..] else {
            panic!("expected one Catalog and three video groups, got {groups:?}");
        };
        assert_eq!(catalog, first);
        assert_eq!(second.0, first.0 + 1);
        assert_eq!(last.0, second.0 + 1);
        (link.client.namespace, first, last)
    }

    let (namespace, _, last) = publish().await;
    let (restarted, first, _) = publish().await;
    assert_eq!(namespace, restarted);
    assert!(first > last, "restarted at {first:?} after {last:?}");
}

#[tokio::test]
async fn opus_delivery_matches_the_catalog_group_mapping_even_above_path_mtu() {
    use moq_formats::msf::{MsfCatalogDocument, MsfStreamMapping};

    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    let payload = Bytes::from(vec![0x84; 4096]);
    let audio = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            0,
        ),
        payload: payload.clone(),
    };
    link.client.push_frame(link.now, &audio).unwrap();
    link.accept_publish();
    let catalog = link.peer.streams().accept(Dir::Uni).unwrap();
    let (UniStreamHeader::Subgroup(header), bytes) =
        UniStreamHeader::decode_prefix(link.received(catalog)).unwrap()
    else {
        panic!("expected a Catalog subgroup");
    };
    let obj = SubgroupObjectRecord::decode_with_exact(bytes, header.has_properties).unwrap();
    let MsfCatalogDocument::Snapshot(snapshot) =
        MsfCatalogDocument::from_json_slice(&obj.payload).unwrap()
    else {
        panic!("expected a Catalog snapshot");
    };
    let track = &snapshot.tracks[0];
    assert_eq!(track.name, "audio");
    assert_eq!(track.stream_mapping().unwrap(), MsfStreamMapping::Group);

    link.accept_publish();
    link.client.begin_graceful_push_drain(link.now);
    link.exchange();
    assert!(link.peer.datagrams().recv().is_none());
    let media = link
        .peer
        .streams()
        .accept(Dir::Uni)
        .expect("missing audio subgroup");
    let (UniStreamHeader::Subgroup(audio), bytes) =
        UniStreamHeader::decode_prefix(link.received(media)).unwrap()
    else {
        panic!("expected an audio subgroup");
    };
    assert_eq!(audio.group_id, header.group_id);
    assert_eq!(audio.resolved_subgroup_id(None).0, 0);
    let obj = SubgroupObjectRecord::decode_with_exact(bytes, audio.has_properties).unwrap();
    assert_eq!(obj.payload, payload);
    assert!(link.peer.streams().accept(Dir::Uni).is_none());
}

#[tokio::test]
async fn delayed_publish_acceptance_does_not_evict_queued_complete_gops() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    link.push_config();
    let first = link.accept_publish().largest_object().unwrap().group;
    let _catalog = link.peer.streams().accept(Dir::Uni).unwrap();

    // More complete GOPs than the default two unfinished groups can accumulate
    // during negotiation, even when the peer reads without any backpressure.
    for ts in [0, 33, 66] {
        link.client
            .push_frame(link.now, &keyframe(ts, 256))
            .unwrap();
    }
    link.accept_publish();
    link.client.begin_graceful_push_drain(link.now);
    link.exchange();
    link.now += Duration::from_millis(30);
    link.peer.handle_timeout(link.now);
    link.exchange();
    let mut groups = Vec::new();
    while let Some(id) = link.peer.streams().accept(Dir::Uni) {
        let (UniStreamHeader::Subgroup(header), bytes) =
            UniStreamHeader::decode_prefix(link.received(id)).unwrap()
        else {
            panic!("expected a video subgroup");
        };
        let object = SubgroupObjectRecord::decode_with_exact(bytes, header.has_properties).unwrap();
        assert_eq!(object.payload.len(), 256);
        groups.push(header.group_id);
    }
    assert_eq!(groups, [first, first.next(), first.next().next()]);
    assert!(
        link.client.is_push_drain_complete(),
        "{:?}",
        link.client.poll_events()
    );
}

#[tokio::test]
async fn stop_sending_for_partial_video_does_not_acknowledge_fin() {
    let mut link = QuicLink::draining_video().await;
    let mut buf = Vec::new();
    let mut stopped = false;
    let mut dropped = 0;
    while let Some((_, size)) = link.client.poll_transmit(link.now, &mut buf) {
        if stopped {
            dropped += 1;
            continue;
        }
        link.deliver(BytesMut::from(&buf[..size]));
        if let Some(id) = link.peer.streams().accept(Dir::Uni) {
            let reason = VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap();
            link.peer.recv_stream(id).stop(reason).unwrap();
            stopped = true;
        }
    }
    assert!(stopped && dropped > 0);
    link.now += Duration::from_millis(30);
    link.peer.handle_timeout(link.now);
    assert!(link.send_to_client());
    assert!(
        !link.client.is_push_drain_complete(),
        "STOP_SENDING is not a FIN ACK"
    );
    let events = link.client.poll_events();
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            MoqClientEngineEvent::PublishFailed(PublishFailure::StreamStopped {
                code: StreamResetErrorCode::DeliveryTimeout,
                ..
            })
        )),
        "{events:?}"
    );
}

#[tokio::test]
async fn rejected_subscriptions_cannot_extend_a_stalled_media_drain() {
    let mut link = QuicLink::draining_video().await;
    let idle = Duration::from_millis(1200);
    let deadline = link.client.drain_deadline(link.now, idle).unwrap().unwrap();
    assert_eq!(deadline, link.now + idle);
    let mut request_id = RequestId::SERVER_INITIAL;
    let mut buf = Vec::new();
    // Drop every outbound packet. Only the peer's independent SUBSCRIBE requests
    // get through, and the client must still respond with REQUEST_ERROR.
    for _ in 0..4 {
        while link.client.poll_transmit(link.now, &mut buf).is_some() {}
        link.now += Duration::from_millis(500);
        link.client.handle_timeout(link.now);
        let id = link.peer.streams().open(Dir::Bi).unwrap();
        let request = RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id,
            track: FullTrackName::new(link.client.namespace.clone(), "video"),
            parameters: Vec::new(),
        });
        link.write(id, request.encode_to_bytes().unwrap());
        assert!(link.send_to_client());
        assert_eq!(
            link.client.drain_deadline(link.now, idle).unwrap(),
            Some(deadline),
            "rejecting control request {request_id} must not count as media progress"
        );
        request_id = request_id.next_id().unwrap();
    }
    let rejections = link
        .client
        .tap()
        .snapshot()
        .into_iter()
        .filter(|(_, event)| {
            matches!(
                event,
                TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                    direction: TapDir::Tx,
                    msg_kind: "REQUEST_ERROR",
                    ..
                })
            )
        })
        .count();
    assert_eq!(rejections, 4);
    assert!(link.now >= deadline);
    assert!(!link.client.is_push_drain_complete());
}

#[tokio::test]
async fn queued_publisher_uses_independent_request_streams_and_typed_track_properties() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.push_config();
    link.client.push_frame(link.now, &keyframe(0, 256)).unwrap();
    link.complete_setup();
    for (id, kind) in [
        (0, MoqStandardTrackKind::Catalog),
        (2, MoqStandardTrackKind::Video),
    ] {
        let stream = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Publish(request) =
            RequestStreamMessage::decode_exact(link.received(stream)).unwrap()
        else {
            panic!("expected PUBLISH")
        };
        assert_eq!(request.request_id, RequestId(id));
        assert_eq!(
            request.track,
            FullTrackName::new(link.client.namespace.clone(), kind.track_name())
        );
        assert_eq!(request.track_properties, kind.track_properties(true));
        assert_eq!(
            request.properties().unwrap().dynamic_groups,
            kind == MoqStandardTrackKind::Video
        );
        link.write(
            stream,
            RequestStreamMessage::RequestOk(RequestOkMessage::default())
                .encode_to_bytes()
                .unwrap(),
        );
    }
    link.exchange();
    assert!(link.client.pending_setup().is_none());
    assert_eq!(link.client.frames_published(), 1);
    let tap = link.client.tap().snapshot();
    assert!(tap.iter().any(|(_, event)| matches!(event,
        TapEvent::Signaling(TapSignalingEvent::MsfCatalog { direction: TapDir::Tx, raw_json, .. })
            if !raw_json.is_empty()
    )));
    assert!(tap.iter().any(|(_, event)| matches!(event,
        TapEvent::TransportUnit {
            direction: TapDir::Tx,
            kind: TapTransportKind::MoqObject { request_id: 0, delivery: TapMoqDelivery::Subgroup { subgroup_id: 0, .. }, .. },
            payload, ..
        } if payload.is_empty()
    )));
}

#[tokio::test]
async fn track_status_and_update_use_one_snapshot_for_pause_fill_and_new_group() {
    let mut link = QuicLink::announced_video(2).await;
    let video = FullTrackName::new(link.client.namespace.clone(), "video");
    let largest = link.video_status();
    assert_eq!(largest.object, ObjectId(0));
    let first = largest.group.0 - 1;

    let sub = link.peer.streams().open(Dir::Bi).unwrap();
    let fill = MessageParameter::FillParameters(vec![
        MessageParameter::LocationFilter(LocationFilter::RelativeStart { groups: 2 }),
        MessageParameter::GroupOrder(GroupOrder::Descending),
    ]);
    link.write(
        sub,
        RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: RequestId(3),
            track: video,
            parameters: vec![
                MessageParameter::Paused(true),
                MessageParameter::LocationFilter(LocationFilter::NextObject),
                MessageParameter::NewGroupRequest(0),
                fill.clone(),
            ],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    let RequestStreamMessage::SubscribeOk(ok) =
        RequestStreamMessage::decode_exact(link.received(sub)).unwrap()
    else {
        panic!("expected subscription OK");
    };
    assert_eq!(ok.largest_object(), Some(largest));
    assert!(link.peer.streams().accept(Dir::Uni).is_none());
    let requests = |events: Vec<MoqClientEngineEvent>| {
        events
            .iter()
            .filter(|event| matches!(event, MoqClientEngineEvent::KeyframeRequested))
            .count()
    };
    assert_eq!(requests(link.client.poll_events()), 1);

    for (id, parameters) in [
        (
            5,
            vec![
                MessageParameter::Paused(false),
                MessageParameter::NewGroupRequest(largest.group.0),
            ],
        ),
        (
            7,
            vec![MessageParameter::NewGroupRequest(largest.group.0 + 1), fill],
        ),
    ] {
        link.write(
            sub,
            RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
                request_id: RequestId(id),
                parameters,
            })
            .encode_to_bytes()
            .unwrap(),
        );
        link.exchange();
        let RequestStreamMessage::RequestOk(ok) =
            RequestStreamMessage::decode_exact(link.received(sub)).unwrap()
        else {
            panic!("expected update OK");
        };
        assert_eq!(ok.largest_object(), Some(largest));
        assert_eq!(requests(link.client.poll_events()), usize::from(id == 7));
        if id == 5 {
            // FILL_PARAMETERS is one-shot, even if the first request was paused.
            assert!(link.peer.streams().accept(Dir::Uni).is_none());
        }
    }

    let records = link.received_fetch(RequestId(7), GroupOrder::Descending);
    assert!(matches!(
        records.as_slice(),
        [
            FetchObjectRecord::Object {
                group_id: newest,
                ..
            },
            FetchObjectRecord::Object {
                group_id: oldest,
                ..
            },
            FetchObjectRecord::EndOfGroup,
        ] if *newest == largest.group && oldest.0 == first
    ));
    let tapped: Vec<_> = link
        .client
        .tap()
        .snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                direction: TapDir::Tx,
                kind:
                    TapTransportKind::MoqObject {
                        request_id: 7,
                        delivery:
                            TapMoqDelivery::Fill {
                                subscription_id: 3,
                                subgroup_id: Some(0),
                            },
                        group_id,
                        ..
                    },
                ..
            } => Some(group_id),
            _ => None,
        })
        .collect();
    assert_eq!(tapped, [largest.group.0, first]);
    assert_eq!(link.client.frames_published(), 2);
    assert!(link.peer.streams().accept(Dir::Uni).is_none());

    link.client.begin_graceful_push_drain(link.now);
    assert!(!link.client.is_push_drain_complete());
    link.grant_uni_credit();
    let RequestStreamMessage::PublishDone(done) =
        RequestStreamMessage::decode_exact(link.received(sub)).unwrap()
    else {
        panic!("expected a terminal PUBLISH_DONE");
    };
    assert_eq!(done.status_code, PublishDoneCode::TrackEnded);
    assert_eq!(done.stream_count, 1, "only the update opened a fill");
}

#[tokio::test]
async fn future_only_subscriber_receives_publish_done_without_any_media_streams() {
    let mut link = QuicLink::announced_video(1).await;
    let sub = link.peer.streams().open(Dir::Bi).unwrap();
    link.write(
        sub,
        RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: RequestId::SERVER_INITIAL,
            track: FullTrackName::new(link.client.namespace.clone(), "video"),
            parameters: vec![MessageParameter::LocationFilter(LocationFilter::NextObject)],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    assert!(matches!(
        RequestStreamMessage::decode_exact(link.received(sub)).unwrap(),
        RequestStreamMessage::SubscribeOk(_)
    ));
    link.client.begin_graceful_push_drain(link.now);
    assert!(!link.client.is_push_drain_complete());
    link.grant_uni_credit();
    assert!(
        matches!(RequestStreamMessage::decode_exact(link.received(sub)).unwrap(),
        RequestStreamMessage::PublishDone(done) if done.status_code == PublishDoneCode::TrackEnded && done.stream_count == 0)
    );
    assert!(link.peer.streams().accept(Dir::Uni).is_none());
    assert_eq!(link.client.frames_published(), 0);
}

#[tokio::test]
async fn an_eof_waiting_for_publish_accept_replies_to_pipelined_updates_before_done() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    link.push_config();
    link.accept_publish(); // catalog
    let video = link.peer.streams().accept(Dir::Bi).unwrap();
    assert!(
        matches!(RequestStreamMessage::decode_exact(link.received(video)).unwrap(),
        RequestStreamMessage::Publish(req) if req.track.name_str() == Some("video"))
    );
    link.client.begin_graceful_push_drain(link.now);
    assert!(!link.client.is_push_drain_complete());
    let mut replies = RequestStreamMessage::RequestOk(RequestOkMessage::default())
        .encode_to_bytes()
        .unwrap()
        .to_vec();
    for (request_id, paused) in [(RequestId::SERVER_INITIAL, true), (RequestId(3), false)] {
        replies.extend_from_slice(
            &RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
                request_id,
                parameters: vec![MessageParameter::Paused(paused)],
            })
            .encode_to_bytes()
            .unwrap(),
        );
    }
    link.write(video, Bytes::from(replies));
    link.grant_uni_credit();
    let (first, tail) = RequestStreamMessage::decode_prefix(link.received(video)).unwrap();
    let (second, tail) = RequestStreamMessage::decode_prefix(tail).unwrap();
    assert!(matches!(first, RequestStreamMessage::RequestOk(_)));
    assert!(matches!(second, RequestStreamMessage::RequestOk(_)));
    assert!(matches!(RequestStreamMessage::decode_exact(tail).unwrap(),
        RequestStreamMessage::PublishDone(done) if done.status_code == PublishDoneCode::TrackEnded && done.stream_count == 0));
}

#[tokio::test]
async fn rejected_update_retires_a_local_publish_without_reopening_its_alias() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    link.push_config();
    link.accept_publish();
    let _catalog = link.peer.streams().accept(Dir::Uni).unwrap();
    link.client.push_frame(link.now, &keyframe(0, 256)).unwrap();
    link.exchange();
    let sub = link.peer.streams().accept(Dir::Bi).unwrap();
    assert!(
        matches!(RequestStreamMessage::decode_exact(link.received(sub)).unwrap(),
        RequestStreamMessage::Publish(req) if req.track.name == "video")
    );
    let mut ack = RequestStreamMessage::RequestOk(RequestOkMessage::default())
        .encode_to_bytes()
        .unwrap()
        .to_vec();
    // Narrow to future objects before the first pending GOP can replay.
    ack.extend_from_slice(
        &RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId::SERVER_INITIAL,
            parameters: vec![MessageParameter::LocationFilter(LocationFilter::NextObject)],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.write(sub, Bytes::from(ack));
    link.exchange();
    assert!(matches!(
        RequestStreamMessage::decode_exact(link.received(sub)).unwrap(),
        RequestStreamMessage::RequestOk(_)
    ));
    assert!(link.peer.streams().accept(Dir::Uni).is_none());

    // An update cannot expand the previously admitted range.
    link.write(
        sub,
        RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId(3),
            parameters: vec![MessageParameter::LocationFilter(LocationFilter::None)],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    let (error, tail) = RequestStreamMessage::decode_prefix(link.received(sub)).unwrap();
    assert!(matches!(error, RequestStreamMessage::RequestError(error)
        if error.error_code == RequestErrorCode::Unauthorized));
    assert!(matches!(RequestStreamMessage::decode_exact(tail).unwrap(),
        RequestStreamMessage::PublishDone(done) if done.status_code == PublishDoneCode::UpdateFailed));
    link.client
        .push_frame(link.now, &keyframe(33, 256))
        .unwrap();
    link.client.begin_graceful_push_drain(link.now);
    link.grant_uni_credit();
    assert!(link.peer.streams().accept(Dir::Uni).is_none());
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
    assert_eq!(link.client.frames_published(), 0);
}

#[tokio::test]
async fn audio_subgroup_is_preserved_in_fetch_fill_and_wiretap() {
    use moq_formats::transport::messages::FetchRequest;
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    let payload = Bytes::from_static(&[0x84, 1]);
    link.client
        .push_frame(
            link.now,
            &MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    0,
                ),
                payload: payload.clone(),
            },
        )
        .unwrap();
    link.accept_publish(); // catalog
    let _ = link.peer.streams().accept(Dir::Uni).unwrap();
    let audio = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Publish(request) =
        RequestStreamMessage::decode_exact(link.received(audio)).unwrap()
    else {
        panic!("expected audio publication");
    };
    assert_eq!(request.track.name_str(), Some("audio"));
    link.write(
        audio,
        RequestStreamMessage::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap(),
    );
    link.exchange();
    assert!(link.peer.datagrams().recv().is_none());
    let live = link.peer.streams().accept(Dir::Uni).unwrap();
    let subscription_id = request.request_id.0;
    assert!(link.client.tap().snapshot().iter().any(|(_, event)| matches!(
        event,
        TapEvent::TransportUnit {
            direction: TapDir::Tx,
            kind: TapTransportKind::MoqObject {
                request_id, delivery: TapMoqDelivery::Subgroup { track_alias, subgroup_id: 0 }, ..
            },
            payload: bytes, ..
        } if *request_id == subscription_id && *track_alias == request.track_alias.0 && *bytes == payload
    )));

    let fetch = link.peer.streams().open(Dir::Bi).unwrap();
    for (stream, request) in [
        (
            fetch,
            RequestStreamMessage::Fetch(FetchRequest {
                request_id: RequestId::SERVER_INITIAL,
                track: request.track,
                parameters: Vec::new(),
            }),
        ),
        (
            audio,
            RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
                request_id: RequestId(3),
                parameters: vec![MessageParameter::FillParameters(vec![
                    MessageParameter::LocationFilter(LocationFilter::None),
                ])],
            }),
        ),
    ] {
        let (id, expected) = if stream == fetch {
            (
                RequestId::SERVER_INITIAL,
                TapMoqDelivery::Fetch {
                    subgroup_id: Some(0),
                },
            )
        } else {
            (
                RequestId(3),
                TapMoqDelivery::Fill {
                    subscription_id,
                    subgroup_id: Some(0),
                },
            )
        };
        assert_ne!(id.0, subscription_id);
        link.write(stream, request.encode_to_bytes().unwrap());
        link.exchange();
        assert!(matches!(
            RequestStreamMessage::decode_exact(link.received(stream)).unwrap(),
            RequestStreamMessage::RequestOk(_)
        ));
        let records = link.received_fetch(id, GroupOrder::Ascending);
        assert!(
            matches!(records.last(), Some(FetchObjectRecord::Object { subgroup_id: Some(SubgroupId(0)), payload: bytes, .. }) if *bytes == payload)
        );
        assert!(
            link.client
                .tap()
                .snapshot()
                .iter()
                .any(|(_, event)| matches!(event,
            TapEvent::TransportUnit {
                direction: TapDir::Tx,
                kind: TapTransportKind::MoqObject {
                    request_id, delivery, ..
                },
                payload: bytes,
                ..
            } if *request_id == id.0 && *delivery == expected && *bytes == payload))
        );
    }
    link.client.begin_graceful_push_drain(link.now);
    link.exchange();
    let (UniStreamHeader::Subgroup(header), bytes) =
        UniStreamHeader::decode_prefix(link.received(live)).unwrap()
    else {
        panic!("expected an audio subgroup");
    };
    assert_eq!(header.track_alias, request.track_alias);
    assert_eq!(header.resolved_subgroup_id(None), SubgroupId(0));
    let obj = SubgroupObjectRecord::decode_with_exact(bytes, header.has_properties).unwrap();
    assert_eq!(obj.payload, payload);
    assert_eq!(link.client.frames_published(), 1);
}

#[tokio::test]
async fn idle_publisher_expires_history_but_reports_the_last_assigned_location() {
    use moq_adapter::egress::MAX_CACHED_MEDIA_AGE;
    use moq_formats::transport::messages::FetchRequest;

    let mut link = QuicLink::announced_video(1).await;
    let largest = link.video_status();
    assert_eq!(largest.object, ObjectId(0));
    let deadline = link.client.publisher.deadline().expect("media timer armed");
    assert_eq!(link.client.next_deadline(None), Some(deadline));
    assert!(deadline <= link.now + MAX_CACHED_MEDIA_AGE);
    link.client.drive(deadline - Duration::from_nanos(1));
    assert_eq!(link.client.publisher.deadline(), Some(deadline));
    link.now = deadline;
    link.client.drive(link.now);
    assert_eq!(link.client.publisher.deadline(), None);
    assert_eq!(link.client.next_deadline(None), None);

    let fetch = link.peer.streams().open(Dir::Bi).unwrap();
    link.write(
        fetch,
        RequestStreamMessage::Fetch(FetchRequest {
            request_id: RequestId(3),
            track: FullTrackName::new(link.client.namespace.clone(), "video"),
            parameters: Vec::new(),
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    assert!(matches!(
        RequestStreamMessage::decode_exact(link.received(fetch)).unwrap(),
        RequestStreamMessage::RequestOk(ok) if ok.largest_object() == Some(largest)
    ));
    assert!(matches!(
        link.received_fetch(RequestId(3), GroupOrder::Ascending)
            .as_slice(),
        [FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::Gone,
            end
        }] if *end == largest
    ));
    assert_eq!(link.client.frames_published(), 0);
}

#[tokio::test]
async fn evicted_prefix_is_gone_and_retained_history_precedes_live_delivery() {
    use moq_formats::transport::messages::FetchRequest;
    let mut link = QuicLink::announced_video(6).await;
    let video = FullTrackName::new(link.client.namespace.clone(), "video");
    let fetch = link.peer.streams().open(Dir::Bi).unwrap();
    link.write(
        fetch,
        RequestStreamMessage::Fetch(FetchRequest {
            request_id: RequestId::SERVER_INITIAL,
            track: video.clone(),
            parameters: Vec::new(),
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    let RequestStreamMessage::RequestOk(ok) =
        RequestStreamMessage::decode_exact(link.received(fetch)).unwrap()
    else {
        panic!("expected successful FETCH");
    };
    let largest = ok.largest_object().unwrap();
    assert_eq!(largest.object, ObjectId(0));
    let first = largest.group.0 - 5;
    let history = link.received_fetch(RequestId::SERVER_INITIAL, GroupOrder::Ascending);
    assert!(matches!(
        history.first(),
        Some(FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::Gone,
            end: Location {
                group,
                object: ObjectId(0)
            },
        }) if group.0 == first + 1
    ));
    let retained: Vec<_> = history
        .iter()
        .filter_map(|record| match record {
            FetchObjectRecord::Object { group_id, .. } => Some(group_id.0),
            _ => None,
        })
        .collect();
    assert_eq!(retained, [2, 3, 4, 5].map(|offset| first + offset));
    assert_eq!(
        history
            .iter()
            .filter(|r| matches!(r, FetchObjectRecord::EndOfGroup))
            .count(),
        3
    );
    assert_eq!(link.client.frames_published(), 4);

    let sub = link.peer.streams().open(Dir::Bi).unwrap();
    link.write(
        sub,
        RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: RequestId(3),
            track: video,
            parameters: vec![
                MessageParameter::LocationFilter(LocationFilter::NextObject),
                MessageParameter::FillParameters(vec![MessageParameter::LocationFilter(
                    LocationFilter::None,
                )]),
            ],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    let RequestStreamMessage::SubscribeOk(ok) =
        RequestStreamMessage::decode_exact(link.received(sub)).unwrap()
    else {
        panic!("unavailable history cannot reject a live subscription");
    };
    assert_eq!(ok.largest_object(), Some(largest));
    let fill = link.received_fetch(RequestId(3), GroupOrder::Ascending);
    assert_eq!(fill, history);
    assert_eq!(link.client.frames_published(), 4);
    link.client
        .push_frame(link.now, &keyframe(198, 256))
        .unwrap();
    link.client.begin_graceful_push_drain(link.now);
    link.grant_uni_credit();
    let live = link.peer.streams().accept(Dir::Uni).unwrap();
    let (UniStreamHeader::Subgroup(header), _) =
        UniStreamHeader::decode_prefix(link.received(live)).unwrap()
    else {
        panic!("expected continuing live delivery");
    };
    assert_eq!(header.track_alias, ok.track_alias);
    assert_eq!(header.group_id, largest.group.next());
    assert_eq!(link.client.frames_published(), 5);
}

#[tokio::test]
async fn local_live_eviction_does_not_fail_publish() {
    // QUIC grants only the control stream, so an older GOP must actually be evicted.
    let mut link = QuicLink::blocked_publisher().await;
    link.complete_setup();
    link.push_config();
    link.accept_publish();
    link.client.push_frame(link.now, &keyframe(0, 256)).unwrap();
    link.accept_publish();
    for ts in [33, 66, 99] {
        link.client
            .push_frame(link.now, &keyframe(ts, 4096))
            .unwrap();

        link.exchange();
    }
    assert!(link.peer.streams().accept(Dir::Uni).is_none());
    assert!(link.client.driver.moqt().unwrap().groups_reset_dropped() > 0);
    let events = link.client.poll_events();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::PublishFailed(_))),
        "local live congestion eviction must not report peer STOP_SENDING failure: {events:?}"
    );
    link.client.begin_graceful_push_drain(link.now);
    link.grant_uni_credit();
}

#[tokio::test]
async fn peer_stop_sending_fails_announce_even_with_concurrent_unsubscribe() {
    for cancel in [false, true] {
        let mut buf = Vec::new();
        let mut announce_link = QuicLink::before_setup(MoqPublishMode::PublishNamespace).await;
        announce_link.complete_setup();
        let ns_req_id = announce_link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::PublishNamespace(ns_req) =
            RequestStreamMessage::decode_exact(announce_link.received(ns_req_id)).unwrap()
        else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        announce_link.write(
            ns_req_id,
            RequestStreamMessage::RequestOk(RequestOkMessage::default())
                .encode_to_bytes()
                .unwrap(),
        );
        assert_eq!(ns_req.namespace, announce_link.client.namespace);
        announce_link.push_config();
        let sub_bi = announce_link.peer.streams().open(Dir::Bi).unwrap();
        announce_link.write(
            sub_bi,
            RequestStreamMessage::Subscribe(SubscribeRequest {
                request_id: RequestId::SERVER_INITIAL,
                track: FullTrackName::new(announce_link.client.namespace.clone(), "video"),
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        assert!(announce_link.send_to_client());
        announce_link
            .client
            .push_frame(announce_link.now, &keyframe(0, 8192))
            .unwrap();
        announce_link
            .client
            .begin_graceful_push_drain(announce_link.now);

        let mut stopped = false;
        while let Some((_, size)) = announce_link
            .client
            .poll_transmit(announce_link.now, &mut buf)
        {
            if stopped {
                continue;
            }
            announce_link.deliver(BytesMut::from(&buf[..size]));
            if let Some(uni_id) = announce_link.peer.streams().accept(Dir::Uni) {
                let reason =
                    VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap();
                announce_link.peer.recv_stream(uni_id).stop(reason).unwrap();

                if cancel {
                    announce_link.peer.send_stream(sub_bi).finish().unwrap();
                }
                stopped = true;
            }
        }
        assert!(stopped);
        announce_link.now += Duration::from_millis(30);
        announce_link.peer.handle_timeout(announce_link.now);
        assert!(announce_link.send_to_client());
        assert!(!announce_link.client.is_push_drain_complete());
        let announce_events = announce_link.client.poll_events();
        assert!(
            announce_events.iter().any(|ev| matches!(
                ev,
                MoqClientEngineEvent::PublishFailed(PublishFailure::StreamStopped {
                    code: StreamResetErrorCode::DeliveryTimeout,
                    ..
                })
            )),
            "{announce_events:?}"
        );
    }
}

#[tokio::test]
async fn multi_track_pending_accept_preserves_per_track_object_order() {
    let mut link = QuicLink::blocked_publisher().await;
    link.complete_setup();
    link.push_config();
    link.client
        .push_frame(
            link.now,
            &MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            },
        )
        .unwrap();
    // Accept "catalog" first.
    link.accept_publish();
    // Queue multiple video GOPs so accepting "video" leaves overflow in publisher.queued
    // when the video group window (2) fills, AND push Audio(0) so "audio" enters PendingAccept.
    for ts in [0, 33, 66] {
        link.client
            .push_frame(link.now, &keyframe(ts, 2048))
            .unwrap();
    }
    let audio_frame = |ts_ns: u64, marker: u8| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from(vec![0x84, marker]),
    };
    link.client
        .push_frame(link.now, &audio_frame(20_000_000, 1))
        .unwrap();

    // Read both PUBLISH requests ("video" and "audio"), accept "video" first while
    // holding back REQUEST_OK for audio. Push Audio(1) while audio is still PendingAccept.
    link.exchange();
    let video_bi = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Publish(video_req) =
        RequestStreamMessage::decode_exact(link.received(video_bi)).unwrap()
    else {
        panic!("expected video PUBLISH");
    };
    assert_eq!(video_req.track.name, "video");

    let audio_bi = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Publish(audio_req) =
        RequestStreamMessage::decode_exact(link.received(audio_bi)).unwrap()
    else {
        panic!("expected audio PUBLISH");
    };
    assert_eq!(audio_req.track.name, "audio");

    link.write(
        video_bi,
        RequestStreamMessage::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap(),
    );
    assert!(link.send_to_client());

    assert!(link.client.driver.is_video_group_window_full());
    assert!(!link.client.can_accept_push_frame());
    // Push second audio object in the same audio group while "audio" is still PendingAccept.
    link.client
        .push_frame(link.now, &audio_frame(40_000_000, 2))
        .unwrap();

    // Now accept "audio" and drain everything!
    link.write(
        audio_bi,
        RequestStreamMessage::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap(),
    );
    link.client.begin_graceful_push_drain(link.now);
    link.exchange();

    assert!(link.peer.streams().accept(Dir::Uni).is_none());
    link.grant_uni_credit();
    let mut audio_markers = Vec::new();
    while let Some(id) = link.peer.streams().accept(Dir::Uni) {
        let (UniStreamHeader::Subgroup(header), mut rest) =
            UniStreamHeader::decode_prefix(link.received(id)).unwrap()
        else {
            panic!("expected subgroup stream");
        };
        if header.track_alias == audio_req.track_alias {
            while !rest.is_empty() {
                let (obj, tail) =
                    SubgroupObjectRecord::decode_with_prefix(rest, header.has_properties).unwrap();
                audio_markers.push(obj.payload[1]);
                rest = tail;
            }
        }
    }
    assert_eq!(
        audio_markers,
        [1, 2],
        "PendingAccept replay must preserve strict chronological order within the audio track"
    );
}

#[tokio::test]
async fn catalog_coalesces_at_pending_limit_and_skips_catalog_group_ended() {
    use moq_formats::msf::MsfCatalogDocument;

    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    link.push_config(); // Queues Catalog #0 in PendingAccept (1 event).
    link.client.push_frame(link.now, &keyframe(0, 64)).unwrap();

    let inter = |timestamp_ms: u64| MediaFrame::Video {
        frame_info: codec_common::video::VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::CodedFrames,
            codec_common::MediaFrameTimestamp::with_timestamp_ms(timestamp_ms),
        ),
        payload: codec_common::video::VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[0x31, 0x00, 0x00, 0xAA, 0xBB]),
        },
    };
    // Fill to MAX_PENDING_ACCEPT_EVENTS (1 Catalog + 1 keyframe + 1022 interframes = 1024).
    for i in 1..=(MAX_PENDING_ACCEPT_EVENTS - 2) {
        link.client
            .push_frame(link.now, &inter(i as u64 * 33))
            .unwrap();
    }
    assert!(matches!(
        link.client
            .push_frame(link.now, &inter(MAX_PENDING_ACCEPT_EVENTS as u64 * 33)),
        Err(MoqClientError::PublishFailed(PublishFailure::QueueFull))
    ));

    // AudioConfig closes the first Catalog group and replaces its queued object.
    link.client
        .push_frame(
            link.now,
            &MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            },
        )
        .unwrap();

    let first = link.accept_publish().largest_object().unwrap().group;
    let mut catalogs = Vec::new();
    while let Some(id) = link.peer.streams().accept(Dir::Uni) {
        let (UniStreamHeader::Subgroup(header), bytes) =
            UniStreamHeader::decode_prefix(link.received(id)).unwrap()
        else {
            panic!("expected subgroup stream");
        };
        let obj = SubgroupObjectRecord::decode_with_exact(bytes, header.has_properties).unwrap();
        let MsfCatalogDocument::Snapshot(snap) =
            MsfCatalogDocument::from_json_slice(&obj.payload).unwrap()
        else {
            panic!("expected MSF catalog snapshot");
        };
        catalogs.push((header.group_id, snap));
    }
    assert_eq!(catalogs.len(), 1);
    assert_eq!(catalogs[0].0, first.next());
    let names: Vec<&str> = catalogs[0]
        .1
        .tracks
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, ["video", "audio"]);
}

#[tokio::test]
async fn configuration_opens_empty_publication_before_and_after_setup() {
    for before_setup in [true, false] {
        let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
        if before_setup {
            link.push_config();
        }
        link.complete_setup();
        if !before_setup {
            link.push_config();
        }
        link.exchange();
        let catalog = link.peer.streams().accept(Dir::Bi).unwrap();
        let video = link.peer.streams().accept(Dir::Bi).unwrap();
        assert!(
            matches!(RequestStreamMessage::decode_exact(link.received(catalog)).unwrap(),
            RequestStreamMessage::Publish(req) if req.track.name_str() == Some("catalog"))
        );
        let RequestStreamMessage::Publish(request) =
            RequestStreamMessage::decode_exact(link.received(video)).unwrap()
        else {
            panic!("expected a separate PUBLISH for configured video");
        };
        assert_eq!(
            request.track,
            FullTrackName::new(link.client.namespace.clone(), "video")
        );
        assert_eq!(request.largest_object(), None);
        link.push_config();
        link.client.begin_graceful_push_drain(link.now);
        let ok = RequestStreamMessage::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap();
        link.write(catalog, ok.clone());
        link.exchange();
        assert!(!link.client.is_push_drain_complete());
        assert!(!link.client.publish_setup_completed);
        assert!(link.peer.streams().accept(Dir::Bi).is_none());
        link.write(video, ok);
        link.grant_uni_credit();
        assert!(link.client.publish_setup_completed);
        assert_eq!(link.client.frames_published(), 0);
        assert!(
            matches!(RequestStreamMessage::decode_exact(link.received(video)).unwrap(),
            RequestStreamMessage::PublishDone(done) if done.status_code == PublishDoneCode::TrackEnded && done.stream_count == 0)
        );
    }
}

#[tokio::test]
async fn publish_tracks_waits_for_catalog_accept_and_sends_catalog_before_media() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    link.push_config();
    link.client
        .push_frame(
            link.now,
            &MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            },
        )
        .unwrap();
    link.client.push_frame(link.now, &keyframe(0, 128)).unwrap();
    let audio = |ts_ns: u64, marker: u8| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from(vec![0x84, marker]),
    };
    link.client.push_frame(link.now, &audio(0, 1)).unwrap();

    link.exchange();
    let mut reqs = std::collections::HashMap::new();
    while let Some(bi) = link.peer.streams().accept(Dir::Bi) {
        let RequestStreamMessage::Publish(req) =
            RequestStreamMessage::decode_exact(link.received(bi)).unwrap()
        else {
            panic!("expected PUBLISH");
        };
        reqs.insert(req.track.name_str().unwrap().to_owned(), (bi, req));
    }
    let (cat_bi, cat_req) = reqs.remove("catalog").unwrap();
    let (video_bi, video_req) = reqs.remove("video").unwrap();
    let (audio_bi, audio_req) = reqs.remove("audio").unwrap();

    // Accept "audio" while withholding "catalog" and push Audio(1).
    link.write(
        audio_bi,
        RequestStreamMessage::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap(),
    );
    assert!(link.send_to_client());
    link.client
        .push_frame(link.now, &audio(20_000_000, 2))
        .unwrap();
    link.exchange();
    assert!(
        link.peer.streams().accept(Dir::Uni).is_none(),
        "media must not transmit before REQUEST_OK for the catalog publication"
    );

    // Now accept "catalog" (and "video" so drain can FIN all open subgroups) and verify
    // "catalog" transmits first, followed by ordered audio objects.
    for bi in [cat_bi, video_bi] {
        link.write(
            bi,
            RequestStreamMessage::RequestOk(RequestOkMessage::default())
                .encode_to_bytes()
                .unwrap(),
        );
    }
    link.client.begin_graceful_push_drain(link.now);
    link.exchange();

    let mut uni_streams = Vec::new();
    while let Some(id) = link.peer.streams().accept(Dir::Uni) {
        let (UniStreamHeader::Subgroup(header), mut rest) =
            UniStreamHeader::decode_prefix(link.received(id)).unwrap()
        else {
            panic!("expected subgroup stream");
        };
        let mut markers = Vec::new();
        while !rest.is_empty() {
            let (obj, tail) =
                SubgroupObjectRecord::decode_with_prefix(rest, header.has_properties).unwrap();
            if header.track_alias == audio_req.track_alias {
                markers.push(obj.payload[1]);
            }
            rest = tail;
        }
        uni_streams.push((header.track_alias, header.group_id, markers));
    }
    assert_eq!(uni_streams[0].0, cat_req.track_alias);
    assert_eq!(
        uni_streams[0].1,
        cat_req.largest_object().unwrap().group.next()
    );
    assert!(
        uni_streams
            .iter()
            .any(|(alias, ..)| *alias == video_req.track_alias)
    );
    let audio_stream = uni_streams
        .iter()
        .find(|(alias, ..)| *alias == audio_req.track_alias)
        .expect("missing audio subgroup stream");
    assert_eq!(audio_stream.2, vec![1, 2]);
}

#[tokio::test]
async fn frames_published_counts_only_submitted_media_objects() {
    use media_core::StreamMetadata;

    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    link.client
        .push_frame(
            link.now,
            &MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::new(StreamMetadata::default()),
            },
        )
        .unwrap();
    link.push_config();
    link.client
        .push_frame(
            link.now,
            &MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            },
        )
        .unwrap();
    // Accept "catalog": catalog transmission must not count as media frames_published.
    link.accept_publish();
    assert_eq!(link.client.frames_published(), 0);

    // Queue 2 video frames and 1 audio frame before REQUEST_OK arrives.
    link.client.push_frame(link.now, &keyframe(0, 512)).unwrap();
    link.client
        .push_frame(link.now, &keyframe(33, 512))
        .unwrap();
    link.client
        .push_frame(
            link.now,
            &MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    20_000_000,
                ),
                payload: Bytes::from_static(&[0x84, 0x01]),
            },
        )
        .unwrap();
    link.exchange();
    // Neither track has received REQUEST_OK yet -> zero frames published.
    assert_eq!(link.client.frames_published(), 0);

    let video_bi = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Publish(video_req) =
        RequestStreamMessage::decode_exact(link.received(video_bi)).unwrap()
    else {
        panic!("expected video PUBLISH");
    };
    let audio_bi = link.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::Publish(audio_req) =
        RequestStreamMessage::decode_exact(link.received(audio_bi)).unwrap()
    else {
        panic!("expected audio PUBLISH");
    };

    // Pause audio in the same read as its acceptance, before replay.
    assert_eq!(audio_req.track.name, "audio");
    let mut reply = RequestStreamMessage::RequestOk(RequestOkMessage::default())
        .encode_to_bytes()
        .unwrap()
        .to_vec();
    reply.extend_from_slice(
        &RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId::SERVER_INITIAL,
            parameters: vec![MessageParameter::Paused(true)],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.write(audio_bi, Bytes::from(reply));
    link.exchange();
    assert_eq!(link.client.frames_published(), 0);

    // Both queued video GOPs are replayed and counted.
    assert_eq!(video_req.track.name, "video");
    link.write(
        video_bi,
        RequestStreamMessage::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap(),
    );
    link.exchange();
    assert_eq!(link.client.frames_published(), 2);

    // PublishNamespace: unsubscribed frames stay at 0; multi-frame GOP overlapping SUBSCRIBEs and
    // peer FETCH neither regress `submitted_tail` nor double-count or miss objects.
    use moq_formats::transport::{messages::FetchRequest, params::MessageParameter};

    let delta_video = |ts_ms: u64| MediaFrame::Video {
        frame_info: codec_common::video::VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::CodedFrames,
            codec_common::MediaFrameTimestamp::with_timestamp_ms(ts_ms),
        ),
        payload: codec_common::video::VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[0x11, 0x00, 0x00, 0xaa, 0xbb]),
        },
    };

    let mut announce = QuicLink::before_setup(MoqPublishMode::PublishNamespace).await;
    announce.complete_setup();
    let ns_bi = announce.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::PublishNamespace(ns_req) =
        RequestStreamMessage::decode_exact(announce.received(ns_bi)).unwrap()
    else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    assert_eq!(ns_req.namespace, announce.client.namespace);
    announce.write(
        ns_bi,
        RequestStreamMessage::RequestOk(RequestOkMessage::default())
            .encode_to_bytes()
            .unwrap(),
    );
    announce.exchange();
    announce.push_config();
    // Push three objects in the first GOP.
    announce
        .client
        .push_frame(announce.now, &keyframe(0, 512))
        .unwrap();
    announce
        .client
        .push_frame(announce.now, &delta_video(33))
        .unwrap();
    announce
        .client
        .push_frame(announce.now, &delta_video(66))
        .unwrap();
    announce.exchange();
    assert_eq!(announce.client.frames_published(), 0);

    // Use the actual first group signaled by this publisher. A standalone
    // FETCH of object zero counts exactly once.
    let largest = announce.video_status();
    assert_eq!(largest.object, ObjectId(2));
    let start = Location {
        group: largest.group,
        object: ObjectId(0),
    };
    let fetch_bi = announce.peer.streams().open(Dir::Bi).unwrap();
    announce.write(
        fetch_bi,
        RequestStreamMessage::Fetch(FetchRequest {
            request_id: RequestId(3),
            track: FullTrackName::new(announce.client.namespace.clone(), "video"),
            parameters: vec![MessageParameter::LocationFilter(
                LocationFilter::AbsoluteRange { start, end: start },
            )],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    announce.exchange();
    assert_eq!(announce.client.frames_published(), 1);

    // Subscribe from object one to fill the remaining two objects.
    let sub1_bi = announce.peer.streams().open(Dir::Bi).unwrap();
    announce.write(
        sub1_bi,
        RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: RequestId(5),
            track: FullTrackName::new(announce.client.namespace.clone(), "video"),
            parameters: vec![
                MessageParameter::FillParameters(Vec::new()),
                MessageParameter::LocationFilter(LocationFilter::AbsoluteStart {
                    start: Location {
                        group: start.group,
                        object: ObjectId(1),
                    },
                }),
            ],
        })
        .encode_to_bytes()
        .unwrap(),
    );
    announce.exchange();
    assert_eq!(announce.client.frames_published(), 3);

    let RequestStreamMessage::SubscribeOk(first) =
        RequestStreamMessage::decode_exact(announce.received(sub1_bi)).unwrap()
    else {
        panic!("expected first subscription");
    };
    let mut aliases = vec![first.track_alias];
    // The second subscription fills the current group. A third one joins
    // live even when the per-alias video window is only two groups.
    for (req_id, params) in [
        (
            RequestId(7),
            vec![
                MessageParameter::FillParameters(Vec::new()),
                MessageParameter::LocationFilter(LocationFilter::AbsoluteGroupRange {
                    start,
                    end_group: start.group,
                }),
            ],
        ),
        (RequestId(9), Vec::new()),
    ] {
        let sub_bi = announce.peer.streams().open(Dir::Bi).unwrap();
        announce.write(
            sub_bi,
            RequestStreamMessage::Subscribe(SubscribeRequest {
                request_id: req_id,
                track: FullTrackName::new(announce.client.namespace.clone(), "video"),
                parameters: params,
            })
            .encode_to_bytes()
            .unwrap(),
        );
        announce.exchange();
        let reply = RequestStreamMessage::decode_exact(announce.received(sub_bi)).unwrap();
        let RequestStreamMessage::SubscribeOk(ok) = reply else {
            panic!("unexpected subscription response for {req_id:?}: {reply:?}");
        };
        assert!(!aliases.contains(&ok.track_alias));
        aliases.push(ok.track_alias);
        assert_eq!(announce.client.frames_published(), 3);
    }
    // Replaying the current GOP for another subscription must leave live delivery usable.
    announce
        .client
        .push_frame(announce.now, &delta_video(99))
        .unwrap();
    announce.exchange();
    assert_eq!(announce.client.frames_published(), 4);
    // Both open-ended subscriptions cover the next GOP, counted once as a source frame.
    announce
        .client
        .push_frame(announce.now, &keyframe(132, 512))
        .unwrap();
    announce.exchange();
    assert_eq!(announce.client.frames_published(), 5);
    announce.client.begin_graceful_push_drain(announce.now);
    announce.exchange();
    let mut streams = Vec::new();
    while let Some(id) = announce.peer.streams().accept(Dir::Uni) {
        let (header, mut rest) = UniStreamHeader::decode_prefix(announce.received(id)).unwrap();
        let UniStreamHeader::Subgroup(header) = header else {
            continue;
        }; // standalone FETCH
        let mut objects = Vec::new();
        while !rest.is_empty() {
            let (record, tail) =
                SubgroupObjectRecord::decode_with_prefix(rest, header.has_properties).unwrap();
            objects.push(record.object_id(objects.last().copied()).unwrap());
            rest = tail;
        }
        streams.push((header.track_alias, header.group_id, objects));
    }
    assert_eq!(streams.len(), 5);
    for alias in [aliases[0], aliases[2]] {
        assert!(streams.contains(&(alias, start.group.next(), vec![ObjectId(0)])));
    }
    // Only object 3 was published live. All earlier records arrived on
    // separate FETCH streams and must never reappear in these subgroups.
    for alias in aliases {
        assert!(streams.contains(&(alias, start.group, vec![ObjectId(3)])));
    }
}

#[tokio::test]
async fn discovery_requests_are_explicitly_rejected_without_affecting_the_session() {
    use moq_formats::transport::messages::{SubscribeNamespaceRequest, SubscribeTracksRequest};
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup();
    let prefix = link.client.namespace.clone();
    for message in [
        RequestStreamMessage::SubscribeNamespace(SubscribeNamespaceRequest {
            request_id: RequestId::SERVER_INITIAL,
            namespace_prefix: prefix.clone(),
            parameters: vec![],
        }),
        RequestStreamMessage::SubscribeTracks(SubscribeTracksRequest {
            request_id: RequestId(3),
            namespace_prefix: prefix,
            parameters: vec![],
        }),
    ] {
        let stream = link.peer.streams().open(Dir::Bi).unwrap();
        link.write(stream, message.encode_to_bytes().unwrap());
        link.exchange();
        assert!(matches!(
            RequestStreamMessage::decode_exact(link.received(stream)).unwrap(),
            RequestStreamMessage::RequestError(error) if error.error_code == RequestErrorCode::NotSupported && error.retry_interval_ms.is_none()
        ));
        assert!(link.client.protocol_failure().is_none());
    }
    link.push_config();
    link.accept_publish();
    link.accept_publish();
    assert!(link.client.pending_setup().is_none());
}
