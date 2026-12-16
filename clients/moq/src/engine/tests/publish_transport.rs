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
use wire_codec::{WireDecode, WireDecodeWith, WireEncode};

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
    async fn before_setup(mode: MoqPublishMode) -> Self {
        let (now, local, remote, mut client, mut endpoint) =
            publisher_and_server(mode, None, MemoryTap::new()).await;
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
