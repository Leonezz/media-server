use moq_formats::{
    primitives::SubscriberPriority,
    transport::{
        data_streams::{SubgroupObjectRecord, UniStreamHeader},
        error_codes::StreamResetErrorCode,
        messages::{PublishOkMessage, RequestStreamMessage, SubscribeRequest},
    },
};
use quinn_proto::{Dir, VarInt};
use wire_codec::{WireDecode, WireDecodeWith, WireEncode};

use super::{transport::QuicLink, *};

impl QuicLink {
    fn accept_publish(&mut self) {
        self.exchange();
        let id = self.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Publish(request) =
            RequestStreamMessage::decode_exact(self.received(id)).unwrap()
        else {
            panic!("expected PUBLISH");
        };
        let ok = RequestStreamMessage::PublishOk(PublishOkMessage {
            request_id: request.request_id,
            forward: true,
            subscriber_priority: SubscriberPriority(32),
            group_order: GroupOrder::Ascending,
            filter: SubscriptionFilter::LatestObject,
            parameters: Vec::new(),
        });
        self.write(id, ok.encode_to_bytes().unwrap());
        self.exchange();
    }

    fn push_config(&mut self) {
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

    async fn draining_video() -> Self {
        let mut link = Self::before_setup(MoqPublishMode::PublishTracks).await;
        link.complete_setup(RequestId(256));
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
async fn local_datagram_rejection_stops_publication_and_preserves_the_quic_cause() {
    use moq_formats::transport::{data_streams::ObjectDatagram, error_codes::SessionErrorCode};
    use quinn_proto::SendDatagramError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let mut link = QuicLink::before_setup_mode(MoqSessionMode::Push {
        publish_mode: MoqPublishMode::PublishTracks,
        audio_over_datagram: true,
    })
    .await;
    link.complete_setup(RequestId(256));
    let audio = |timestamp, payload| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            timestamp,
        ),
        payload,
    };
    let first = Bytes::from_static(&[0x84, 1]);
    link.client
        .push_frame(link.now, &audio(0, first.clone()))
        .unwrap();
    link.accept_publish(); // Catalog
    link.accept_publish(); // Audio
    let accepted = ObjectDatagram::decode_exact(link.peer.datagrams().recv().unwrap()).unwrap();
    assert_eq!(accepted.payload, first);
    let _ = link.client.poll_events();

    // The peer supports DATAGRAM, but this object cannot fit on the local path.
    let oversized = audio(20_000_000, Bytes::from("PRIVATE_PAYLOAD".repeat(256)));
    let error = link.client.push_frame(link.now, &oversized).unwrap_err();
    let MoqClientError::PublishFailed(PublishFailure::Datagram(cause)) = &error else {
        panic!("expected a publication datagram failure, got {error:?}");
    };
    assert_eq!(
        find_source::<SendDatagramError>(&error),
        Some(&SendDatagramError::TooLarge)
    );
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "quic.datagram_too_large");
    assert_eq!(report.frames()[0].operation(), "moq.send_datagram");
    assert!(
        report.frames()[0]
            .location()
            .file()
            .ends_with("connection_driver.rs")
    );
    let text = report.to_string();
    assert!(text.contains(&format!("alias={}", accepted.track_alias.0)));
    assert!(text.contains("group_id=0 object_id=1"));
    assert!(text.contains("max_bytes=") && text.contains(" bytes="));
    assert!(!format!("{text} {error} {error:?}").contains("PRIVATE_PAYLOAD"));
    assert!(!link.client.can_accept_push_frame());
    assert!(matches!(
        link.client.push_frame(link.now, &oversized),
        Err(MoqClientError::PublishFailed(PublishFailure::Datagram(repeated)))
            if Arc::ptr_eq(cause, &repeated)
    ));
    link.client.begin_graceful_push_drain(link.now);
    assert!(!link.client.is_push_drain_complete());
    let events = link.client.poll_events();
    let [
        MoqClientEngineEvent::PublishFailed(failure),
        MoqClientEngineEvent::Closed(ConnectionClose::Local(code)),
    ] = events.as_slice()
    else {
        panic!("expected one publication failure followed by close, got {events:?}");
    };
    assert_eq!(*code, SessionErrorCode::InternalError.to_code());
    assert_eq!(DiagnosticReport::capture(failure), report);
    link.client.drive(link.now);
    assert!(link.client.poll_events().is_empty());
}

#[tokio::test]
async fn delayed_publish_ok_does_not_evict_queued_complete_gops() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup(RequestId(256));
    link.push_config();
    link.accept_publish();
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
    assert_eq!(groups, [GroupId(0), GroupId(1), GroupId(2)]);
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

fn assert_setup_rejects_missing_credit(mut link: QuicLink) {
    link.complete_setup(RequestId(0));
    assert!(!link.client.can_accept_push_frame());
    let events = link.client.poll_events();
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            MoqClientEngineEvent::PublishFailed(PublishFailure::RequestUnavailable)
        )),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::PublishReady))
    );
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
}

#[tokio::test]
async fn namespace_publish_with_zero_request_credit_cannot_silently_consume_input() {
    let link = QuicLink::before_setup(MoqPublishMode::PublishNamespace).await;
    assert_setup_rejects_missing_credit(link);
}

#[tokio::test]
async fn track_publish_with_exhausted_credit_fails_without_waiting_for_an_unsent_request() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    // The catalog consumes request 0. The video track needs request 2.
    link.complete_setup(RequestId(2));
    link.push_config();
    link.accept_publish();
    let result = link.client.push_frame(link.now, &keyframe(0, 256));
    assert!(
        matches!(
            result,
            Err(MoqClientError::PublishFailed(
                PublishFailure::RequestUnavailable
            ))
        ),
        "{result:?}"
    );
    assert!(!link.client.can_accept_push_frame());
    assert_eq!(
        link.client
            .publish_negotiation_deadline(Duration::from_secs(5))
            .unwrap(),
        None
    );
    link.exchange();
    assert!(link.peer.streams().accept(Dir::Bi).is_none());
}

#[tokio::test]
async fn queued_track_publish_reports_missing_credit_when_setup_completes() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.push_config();
    assert_setup_rejects_missing_credit(link);
}

#[tokio::test]
async fn local_live_eviction_does_not_fail_publish() {
    // QUIC grants no uni streams, so an older GOP must actually be evicted.
    let mut link = QuicLink::blocked_publisher().await;
    link.complete_setup(RequestId(256));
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
        announce_link.complete_setup(RequestId(256));
        let ns_req_id = announce_link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::PublishNamespace(ns_req) =
            RequestStreamMessage::decode_exact(announce_link.received(ns_req_id)).unwrap()
        else {
            panic!("expected PUBLISH_NAMESPACE");
        };
        announce_link.write(
            ns_req_id,
            RequestStreamMessage::RequestOk(moq_formats::transport::messages::RequestOkMessage {
                request_id: ns_req.request_id,
                parameters: Vec::new(),
            })
            .encode_to_bytes()
            .unwrap(),
        );
        announce_link.push_config();
        announce_link
            .client
            .push_frame(announce_link.now, &keyframe(0, 8192))
            .unwrap();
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
    link.complete_setup(RequestId(256));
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
    // holding back "audio" PUBLISH_OK, then push Audio(1) while "audio" is still PendingAccept!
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
        RequestStreamMessage::PublishOk(PublishOkMessage {
            request_id: video_req.request_id,
            forward: true,
            subscriber_priority: SubscriberPriority(32),
            group_order: GroupOrder::Ascending,
            filter: SubscriptionFilter::LatestObject,
            parameters: Vec::new(),
        })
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
        RequestStreamMessage::PublishOk(PublishOkMessage {
            request_id: audio_req.request_id,
            forward: true,
            subscriber_priority: SubscriberPriority(16),
            group_order: GroupOrder::Ascending,
            filter: SubscriptionFilter::LatestObject,
            parameters: Vec::new(),
        })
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
    link.complete_setup(RequestId(256));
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

    // AudioConfig emits GroupEnded(Catalog, 0) + Object(Catalog, 1); coalescing must succeed.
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

    link.accept_publish(); // Accepts "catalog".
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
    assert_eq!(catalogs[0].0, GroupId(1));
    let names: Vec<&str> = catalogs[0]
        .1
        .tracks
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, ["video", "audio"]);
}

#[tokio::test]
async fn publish_tracks_waits_for_catalog_accept_and_sends_catalog_before_media() {
    let mut link = QuicLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup(RequestId(256));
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
        RequestStreamMessage::PublishOk(PublishOkMessage {
            request_id: audio_req.request_id,
            forward: true,
            subscriber_priority: SubscriberPriority(16),
            group_order: GroupOrder::Ascending,
            filter: SubscriptionFilter::LatestObject,
            parameters: Vec::new(),
        })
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
        "media must not transmit before catalog PUBLISH_OK"
    );

    // Now accept "catalog" (and "video" so drain can FIN all open subgroups) and verify
    // "catalog" transmits first, followed by ordered audio objects.
    for (bi, req_id, prio) in [
        (cat_bi, cat_req.request_id, 0),
        (video_bi, video_req.request_id, 32),
    ] {
        link.write(
            bi,
            RequestStreamMessage::PublishOk(PublishOkMessage {
                request_id: req_id,
                forward: true,
                subscriber_priority: SubscriberPriority(prio),
                group_order: GroupOrder::Ascending,
                filter: SubscriptionFilter::LatestObject,
                parameters: Vec::new(),
            })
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
    assert_eq!(uni_streams[0].1, GroupId(1));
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
    link.complete_setup(RequestId(256));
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

    // Queue 2 video frames and 1 audio frame before PUBLISH_OK arrives.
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
    // Neither track has received PUBLISH_OK yet -> zero frames published.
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

    // Accept audio with forward = false: dropped queue must not count as published.
    link.write(
        audio_bi,
        RequestStreamMessage::PublishOk(PublishOkMessage {
            request_id: audio_req.request_id,
            forward: false,
            subscriber_priority: SubscriberPriority(16),
            group_order: GroupOrder::Ascending,
            filter: SubscriptionFilter::LatestObject,
            parameters: Vec::new(),
        })
        .encode_to_bytes()
        .unwrap(),
    );
    link.exchange();
    assert_eq!(link.client.frames_published(), 0);

    // Accept video with forward = true: both queued GOP keyframes are replayed and counted.
    link.write(
        video_bi,
        RequestStreamMessage::PublishOk(PublishOkMessage {
            request_id: video_req.request_id,
            forward: true,
            subscriber_priority: SubscriberPriority(32),
            group_order: GroupOrder::Ascending,
            filter: SubscriptionFilter::LatestObject,
            parameters: Vec::new(),
        })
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
    announce.complete_setup(RequestId(256));
    let ns_bi = announce.peer.streams().accept(Dir::Bi).unwrap();
    let RequestStreamMessage::PublishNamespace(ns_req) =
        RequestStreamMessage::decode_exact(announce.received(ns_bi)).unwrap()
    else {
        panic!("expected PUBLISH_NAMESPACE");
    };
    announce.write(
        ns_bi,
        RequestStreamMessage::RequestOk(moq_formats::transport::messages::RequestOkMessage {
            request_id: ns_req.request_id,
            parameters: Vec::new(),
        })
        .encode_to_bytes()
        .unwrap(),
    );
    announce.exchange();
    announce.push_config();
    // Push a 3-frame GOP: (group 0, object 0), (0, 1), (0, 2).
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

    // 1) Peer standalone FETCH for (0, 0)..=(0, 0) publishes object (0, 0) once via fulfill_fetch.
    let fetch_bi = announce.peer.streams().open(Dir::Bi).unwrap();
    announce.write(
        fetch_bi,
        RequestStreamMessage::Fetch(FetchRequest {
            request_id: RequestId::SERVER_INITIAL,
            subscriber_priority: SubscriberPriority(32),
            group_order: GroupOrder::Ascending,
            mode: FetchMode::Standalone {
                track: FullTrackName::new(announce.client.namespace.clone(), "video"),
                start: Location::ZERO,
                end: Location::ZERO,
            },
            parameters: Vec::new(),
        })
        .encode_to_bytes()
        .unwrap(),
    );
    announce.exchange();
    assert_eq!(announce.client.frames_published(), 1);

    // 2) First SUBSCRIBE starts at (0, 1) via AbsoluteStart -> sends (0, 1) and (0, 2) -> total 3.
    let sub1_bi = announce.peer.streams().open(Dir::Bi).unwrap();
    announce.write(
        sub1_bi,
        RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: RequestId(3),
            track: FullTrackName::new(announce.client.namespace.clone(), "video"),
            parameters: vec![MessageParameter::SubscriptionFilter(
                SubscriptionFilter::AbsoluteStart {
                    start: Location {
                        group: GroupId(0),
                        object: ObjectId(1),
                    },
                },
            )],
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
    // A second subscription replays the open group from zero. The default
    // two-group budget cannot admit a third simultaneous video stream.
    for (req_id, params) in [
        (
            RequestId(5),
            vec![MessageParameter::SubscriptionFilter(
                SubscriptionFilter::AbsoluteRange {
                    start: Location::ZERO,
                    end_group: GroupId(0),
                },
            )],
        ),
        (RequestId(7), Vec::new()),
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
        match (req_id, reply) {
            (RequestId(5), RequestStreamMessage::SubscribeOk(ok)) => {
                assert_ne!(ok.track_alias, first.track_alias);
                aliases.push(ok.track_alias);
            }
            (RequestId(7), RequestStreamMessage::RequestError(error)) => {
                assert_eq!(
                    error.error_code,
                    moq_formats::transport::error_codes::RequestErrorCode::NotSupported
                );
            }
            other => panic!("unexpected overlapping subscription response: {other:?}"),
        }
        assert_eq!(announce.client.frames_published(), 3);
    }
    // Replaying the current GOP for another subscription must leave live delivery usable.
    announce
        .client
        .push_frame(announce.now, &delta_video(99))
        .unwrap();
    announce.exchange();
    assert_eq!(announce.client.frames_published(), 4);
    // Only the open-ended subscription covers the next GOP.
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
    assert_eq!(streams.len(), 3);
    assert!(streams.contains(&(first.track_alias, GroupId(1), vec![ObjectId(0)])));
    for (alias, start) in aliases.into_iter().zip([1, 0]) {
        assert!(streams.contains(&(alias, GroupId(0), (start..=3).map(ObjectId).collect())));
    }
}
