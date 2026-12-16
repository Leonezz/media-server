//! Drive the client against a raw QUIC peer so a test can withhold individual
//! packets, choose the initial MOQT credit, or stop a partially received stream.
use moq_formats::{
    primitives::SubscriberPriority,
    transport::{
        data_streams::{SubgroupObjectRecord, UniStreamHeader},
        error_codes::StreamResetErrorCode,
        messages::{
            ControlStreamMessage, PublishOkMessage, RequestStreamMessage, SetupMessage,
            SubscribeRequest,
        },
        params::SetupOption,
    },
};
use quinn_proto::{Connection, Dir, ReadError, StreamId, VarInt};
use wire_codec::{WireDecode, WireDecodeWith, WireEncode, WireEncodeWith};

use super::*;
use crate::engine::PublishFailure;

struct PublishLink {
    now: Instant,
    client: MoqClientEngine<MemoryTap>,
    endpoint: Endpoint,
    handle: ConnectionHandle,
    peer: Connection,
}

impl PublishLink {
    async fn before_setup_mode(mode: MoqSessionMode) -> Self {
        let srv_cfg_raw = MoqServerConfig::default();
        let (quic_server_cfg, cert_resolver) =
            build_quic_server_config(&srv_cfg_raw).await.unwrap();
        let pinned_hashes = cert_resolver.hashes_handle().current_sha256_hashes();
        let quic_client_cfg = build_quic_client_config(
            &[ALPN_MOQT.to_vec()],
            MoqCertVerification::PinnedSha256Hex(pinned_hashes),
            Duration::from_secs(30),
            None,
        )
        .unwrap();
        let mut endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(quic_server_cfg)),
            true,
            None,
        );
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51020);
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
        let now = Instant::now();
        let mut client = MoqClientEngine::connect(
            now,
            quic_client_cfg,
            MoqClientEngineParams {
                local_addr: local,
                remote_addr: remote,
                server_name: "localhost".to_owned(),
                authority: "localhost:4443".to_owned(),
                transport_path: "/moq".to_owned(),
                namespace: TrackNamespace::from_yams_stream("live", "drain_test"),
                mode,
                auth: None,
                moqt_cfg: MoqtEngineConfig::default(),
            },
            MemoryTap::new(),
        )
        .unwrap();
        let mut buf = Vec::new();
        let (_, size) = client.poll_transmit(now, &mut buf).unwrap();
        let initial = BytesMut::from(&buf[..size]);
        buf.clear();
        let Some(DatagramEvent::NewConnection(incoming)) =
            endpoint.handle(now, local, Some(remote.ip()), None, initial, &mut buf)
        else {
            panic!("expected a QUIC Initial");
        };
        let (handle, peer) = endpoint.accept(incoming, now, &mut buf, None).unwrap();
        let mut link = Self {
            now,
            client,
            endpoint,
            handle,
            peer,
        };
        link.exchange();
        assert!(!link.client.is_setup_completed());
        link
    }

    async fn before_setup(mode: MoqPublishMode) -> Self {
        Self::before_setup_mode(MoqSessionMode::Push {
            publish_mode: mode,
            audio_over_datagram: false,
        })
        .await
    }

    fn complete_setup(&mut self, credit: RequestId) {
        let control = self.peer.streams().accept(Dir::Bi).unwrap();
        let setup = ControlStreamMessage::Setup(SetupMessage {
            options: vec![SetupOption::MaxRequestId(credit)],
        });
        self.write(control, setup.encode_to_bytes().unwrap());
        self.exchange();
        assert!(self.client.is_setup_completed());
    }

    fn write(&mut self, id: StreamId, bytes: Bytes) {
        assert_eq!(
            self.peer.send_stream(id).write(&bytes).unwrap(),
            bytes.len()
        );
    }

    fn deliver(&mut self, packet: BytesMut) {
        let Some(DatagramEvent::ConnectionEvent(handle, event)) = self.endpoint.handle(
            self.now,
            self.client.local_addr,
            Some(self.client.remote_addr.ip()),
            None,
            packet,
            &mut Vec::new(),
        ) else {
            panic!("established QUIC connection must receive the packet");
        };
        assert_eq!(handle, self.handle);
        self.peer.handle_event(event);
    }

    fn send_to_client(&mut self) -> bool {
        while let Some(event) = self.peer.poll_endpoint_events() {
            if let Some(reply) = self.endpoint.handle_event(self.handle, event) {
                self.peer.handle_event(reply);
            }
        }
        let mut sent = false;
        let mut buf = Vec::new();
        while let Some(tx) = self.peer.poll_transmit(self.now, 1, &mut buf) {
            self.client.handle_datagram(
                self.now,
                self.client.remote_addr,
                BytesMut::from(&buf[..tx.size]),
            );
            buf.clear();
            sent = true;
        }
        sent
    }

    fn exchange(&mut self) {
        let mut buf = Vec::new();
        for _ in 0..32 {
            while let Some((_, size)) = self.client.poll_transmit(self.now, &mut buf) {
                self.deliver(BytesMut::from(&buf[..size]));
            }
            if !self.send_to_client() {
                return;
            }
        }
        panic!("the in-memory QUIC link did not quiesce");
    }

    fn received(&mut self, id: StreamId) -> Bytes {
        let mut bytes = BytesMut::new();
        let mut stream = self.peer.recv_stream(id);
        let mut chunks = stream.read(true).unwrap();
        loop {
            match chunks.next(usize::MAX) {
                Ok(Some(chunk)) => bytes.extend_from_slice(&chunk.bytes),
                Ok(None) => break,
                Err(ReadError::Blocked) if id.dir() == Dir::Bi => break,
                Err(ReadError::Blocked) => panic!("missing FIN on media stream {id}"),
                Err(err) => panic!("unexpected read error on {id}: {err:?}"),
            }
        }
        let _ = chunks.finalize();
        bytes.freeze()
    }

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
async fn delayed_publish_ok_does_not_evict_queued_complete_gops() {
    let mut link = PublishLink::before_setup(MoqPublishMode::PublishTracks).await;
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
    let mut link = PublishLink::draining_video().await;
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
    let mut link = PublishLink::draining_video().await;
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

fn assert_setup_rejects_missing_credit(mut link: PublishLink) {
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
    let link = PublishLink::before_setup(MoqPublishMode::PublishNamespace).await;
    assert_setup_rejects_missing_credit(link);
}

#[tokio::test]
async fn track_publish_with_exhausted_credit_fails_without_waiting_for_an_unsent_request() {
    let mut link = PublishLink::before_setup(MoqPublishMode::PublishTracks).await;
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
    let mut link = PublishLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.push_config();
    assert_setup_rejects_missing_credit(link);
}

#[tokio::test]
async fn local_live_eviction_does_not_fail_publish_while_peer_stop_sending_fails_announce() {
    // 1. Live PublishTracks: when outbound QUIC packets are held back so multiple
    // video subgroups remain unfinished, exceeding max_pending_video_groups (2)
    // locally evicts the oldest group without emitting PublishFailed(StreamStopped).
    let mut link = PublishLink::before_setup(MoqPublishMode::PublishTracks).await;
    link.complete_setup(RequestId(256));
    link.push_config();
    link.accept_publish();
    let _catalog = link.peer.streams().accept(Dir::Uni).unwrap();

    link.client.push_frame(link.now, &keyframe(0, 256)).unwrap();
    link.accept_publish();
    let _g0 = link.peer.streams().accept(Dir::Uni).unwrap();

    // Hold outbound packets in flight while pushing 3 large GOPs so local live GOP
    // eviction resets stale group streams on the sender side.
    let mut held_packets = Vec::new();
    let mut buf = Vec::new();
    for ts in [33, 66, 99] {
        link.client
            .push_frame(link.now, &keyframe(ts, 4096))
            .unwrap();
        while let Some((_, size)) = link.client.poll_transmit(link.now, &mut buf) {
            held_packets.push(BytesMut::from(&buf[..size]));
        }
    }
    for pkt in held_packets {
        link.deliver(pkt);
    }
    link.exchange();
    let events = link.client.poll_events();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::PublishFailed(_))),
        "local live congestion eviction must not report peer STOP_SENDING failure: {events:?}"
    );
    while link.peer.streams().accept(Dir::Uni).is_some() {}
    link.client.begin_graceful_push_drain(link.now);
    link.now += Duration::from_millis(30);
    link.peer.handle_timeout(link.now);
    link.exchange();
    assert!(link.client.is_push_drain_complete());

    // 2. PublishNamespace: genuine peer STOP_SENDING on a subscribed media subgroup
    // before FIN ACK must fail the publication!
    let mut announce_link = PublishLink::before_setup(MoqPublishMode::PublishNamespace).await;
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
            let reason = VarInt::from_u64(StreamResetErrorCode::DeliveryTimeout.to_code()).unwrap();
            announce_link.peer.recv_stream(uni_id).stop(reason).unwrap();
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

#[tokio::test]
async fn multi_track_pending_accept_preserves_per_track_object_order() {
    let mut link = PublishLink::before_setup(MoqPublishMode::PublishTracks).await;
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
    let _catalog = link.peer.streams().accept(Dir::Uni).unwrap();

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
    link.now += Duration::from_millis(30);
    link.peer.handle_timeout(link.now);
    link.exchange();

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
async fn pull_subscribe_and_fetch_fail_on_missing_credit_and_gate_clean_upstream_eof() {
    // 1. PullSubscribe with 0 request credit fails immediately on SETUP.
    let mut sub_zero = PublishLink::before_setup_mode(MoqSessionMode::PullSubscribe {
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
    assert!(
        evs.iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::ProtocolError(_))),
        "{evs:?}"
    );

    // 2. PullFetch with 0 request credit fails immediately on SETUP.
    let mut fetch_zero = PublishLink::before_setup_mode(MoqSessionMode::PullFetch {
        track_name: "video".to_owned(),
        start: moq_formats::primitives::Location::ZERO,
        end: moq_formats::primitives::Location {
            group: GroupId(1),
            object: moq_formats::primitives::ObjectId(0),
        },
        group_order: GroupOrder::Ascending,
    })
    .await;
    fetch_zero.complete_setup(RequestId(0));
    let fetch_evs = fetch_zero.client.poll_events();
    assert!(
        fetch_evs
            .iter()
            .any(|ev| matches!(ev, MoqClientEngineEvent::ProtocolError(_))),
        "{fetch_evs:?}"
    );

    // 3. PullSubscribe gates is_subscribe_setup_completed & can_accept_clean_upstream_eof,
    // and fails with ProtocolError if credit allows "catalog" (id 0) but exhausts on "video" (id 2).
    for credit in [RequestId(2), RequestId(64)] {
        let mut link = PublishLink::before_setup_mode(MoqSessionMode::PullSubscribe {
            want_video: true,
            want_audio: false,
            filter: SubscriptionFilter::LatestObject,
            group_order: GroupOrder::Ascending,
        })
        .await;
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
            RequestStreamMessage::SubscribeOk(
                moq_formats::transport::messages::SubscribeOkMessage {
                    request_id: cat_req.request_id,
                    track_alias: moq_formats::primitives::TrackAlias(1),
                    parameters: Vec::new(),
                },
            )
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
        let mut cat_wire =
            UniStreamHeader::Subgroup(moq_formats::transport::data_streams::SubgroupHeader {
                track_alias: moq_formats::primitives::TrackAlias(1),
                group_id: cat_obj.group_id,
                subgroup_id_mode: moq_formats::transport::data_streams::SubgroupIdMode::Zero,
                publisher_priority: Some(
                    MoqStandardTrackKind::Catalog.default_publisher_priority(),
                ),
                has_properties: false,
                end_of_group_on_fin: true,
            })
            .encode_to_bytes()
            .unwrap()
            .to_vec();
        cat_wire.extend_from_slice(
            &SubgroupObjectRecord {
                object_id_delta: 0,
                properties: Vec::new(),
                status: moq_formats::transport::data_streams::ObjectStatus::Normal,
                payload: cat_obj.payload,
            }
            .encode_with_to_bytes(false)
            .unwrap(),
        );
        link.write(cat_uni, cat_wire.into());
        link.peer.send_stream(cat_uni).finish().unwrap();
        link.exchange();

        if credit == RequestId(2) {
            let credit_evs = link.client.poll_events();
            assert!(
                credit_evs
                    .iter()
                    .any(|ev| matches!(ev, MoqClientEngineEvent::ProtocolError(_))),
                "exhausted credit on post-catalog track SUBSCRIBE must fail explicitly: {credit_evs:?}"
            );
            continue;
        }

        // Catalog arrived and SUBSCRIBE("video") is in flight, awaiting SUBSCRIBE_OK:
        assert!(!link.client.is_subscribe_setup_completed());
        assert!(!link.client.can_accept_clean_upstream_eof());

        let vid_bi = link.peer.streams().accept(Dir::Bi).unwrap();
        let RequestStreamMessage::Subscribe(vid_req) =
            RequestStreamMessage::decode_exact(link.received(vid_bi)).unwrap()
        else {
            panic!("expected video SUBSCRIBE");
        };
        assert_eq!(vid_req.track.name, "video");
        link.write(
            vid_bi,
            RequestStreamMessage::SubscribeOk(
                moq_formats::transport::messages::SubscribeOkMessage {
                    request_id: vid_req.request_id,
                    track_alias: moq_formats::primitives::TrackAlias(2),
                    parameters: Vec::new(),
                },
            )
            .encode_to_bytes()
            .unwrap(),
        );
        link.exchange();
        assert!(link.client.is_subscribe_setup_completed());
        assert!(link.client.can_accept_clean_upstream_eof());

        // While an inbound video subgroup stream is open without FIN, UpstreamEnded is NOT clean!
        let vid_uni = link.peer.streams().open(Dir::Uni).unwrap();
        let vid_hdr =
            UniStreamHeader::Subgroup(moq_formats::transport::data_streams::SubgroupHeader {
                track_alias: moq_formats::primitives::TrackAlias(2),
                group_id: GroupId(0),
                subgroup_id_mode: moq_formats::transport::data_streams::SubgroupIdMode::Zero,
                publisher_priority: Some(MoqStandardTrackKind::Video.default_publisher_priority()),
                has_properties: false,
                end_of_group_on_fin: false,
            })
            .encode_to_bytes()
            .unwrap();
        link.write(vid_uni, vid_hdr);
        link.exchange();
        assert!(!link.client.can_accept_clean_upstream_eof());

        // Once the subgroup stream finishes cleanly, UpstreamEnded is accepted as clean EOF.
        link.peer.send_stream(vid_uni).finish().unwrap();
        link.exchange();
        assert!(link.client.can_accept_clean_upstream_eof());
    }
}
