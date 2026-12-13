use super::*;
use crate::{events::SubscribeRequest, stream_source::PlayProtocol};

use crate::{control::OpaqueControl, gop::MediaFrame};

#[derive(Debug, PartialEq, Eq)]
struct CustomProtoFeedback(u32);

#[tokio::test]
async fn test_reverse_control_channel_and_throttling() {
    let (hub, _layer) = ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(hub.clone());
    let tx = center.handle();
    let handle = tokio::spawn(async move {
        let _ = center.run().await;
    });

    let stream_id = source_id("test");

    let mut pub_res = tx
        .publish(PublishRequest {
            endpoint: EndpointInfo::new(Some("whip-sess-1".into()), None),
            ..PublishRequest::new(PublishProtocol::WebRTC, stream_id.clone())
        })
        .await
        .unwrap();
    let sub_res = tx
        .subscribe(SubscribeRequest {
            endpoint: EndpointInfo::new(Some("whep-sess-1".into()), None),
            ..SubscribeRequest::current(PlayProtocol::WebRTC, stream_id.clone(), Default::default())
        })
        .await
        .unwrap();

    // Verify StreamNode topology reflects publisher + subscriber session_ids!
    let stream_report = hub
        .get_node(Some("stream"), "live/test", false)
        .expect("active StreamNode registered");
    assert_eq!(
        stream_report.snapshot["topology"]["publisher"]["session_id"],
        "whip-sess-1"
    );
    assert_eq!(
        stream_report.snapshot["topology"]["subscribers"][0]["session_id"],
        "whep-sess-1"
    );

    // First RequestKeyFrame should be forwarded; immediate duplicate should be throttled
    sub_res.request_keyframe().unwrap();
    sub_res.request_keyframe().unwrap();

    // Opaque protocol-specific control should always pass through untouched
    sub_res
        .try_control(StreamControl::Opaque(OpaqueControl::new(
            "webrtc",
            CustomProtoFeedback(42),
        )))
        .unwrap();

    let first = pub_res.recv_control().await.unwrap();
    assert!(matches!(first, StreamControl::RequestKeyFrame));

    let second = pub_res.recv_control().await.unwrap();
    match second {
        StreamControl::Opaque(ctrl) => {
            assert_eq!(ctrl.domain, "webrtc");
            assert_eq!(
                ctrl.downcast_ref::<CustomProtoFeedback>(),
                Some(&CustomProtoFeedback(42))
            );
        }
        other => panic!(
            "expected Opaque control (second RequestKeyFrame should be throttled), got {:?}",
            other
        ),
    }

    pub_res.close().await.unwrap();
    assert!(hub.get_node(Some("stream"), "live/test", false).is_none());
    assert!(matches!(
        hub.get_node(Some("stream"), "live/test", true).unwrap().lifecycle,
        observability::NodeLifecycle::Closed { reason, .. } if reason == "unpublished"
    ));
    handle.abort();
}

use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
        SampleRate,
    },
    video::{H264VideoConfig, VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use tokio_util::bytes::Bytes;

fn make_vconfig(ts_ms: u64, layer: &str) -> MediaFrame {
    MediaFrame::VideoConfig {
        timestamp_nano: ts_ms * 1_000_000,
        config: Box::new(VideoConfig::from(H264VideoConfig {
            sps: None,
            pps: None,
            sps_ext: None,
            avc_decoder_configuration_record: None,
        })),
        layer_id: Some(layer.to_string()),
    }
}
fn make_vframe(ts_ms: u64, is_key: bool, layer: &str) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_ms(ts_ms),
        )
        .with_layer(Some(layer.to_string())),
        payload: VideoFrameUnit::H264 {
            nal_units: Vec::new(),
        },
    }
}
#[tokio::test]
async fn test_simulcast_multi_layer_gop_and_keyframe_gated_switch() {
    let make_aframe = |ts_ms: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
    };

    let mut center = StreamCenter::new();
    let tx = center.handle();
    let handle = tokio::spawn(async move {
        let _ = center.run().await;
    });

    let stream_id = source_id("sim");

    let mut pub_res = tx
        .publish(PublishRequest {
            protocol: PublishProtocol::WebRTC,
            stream_id: stream_id.clone(),
            endpoint: EndpointInfo::new(Some("whip-sim".into()), None),
            attributes: Default::default(),
            track_ids: StreamTrackIds {
                simulcast_rids: vec!["h".into(), "m".into(), "l".into()],
                ..Default::default()
            },
        })
        .await
        .unwrap();

    // Seed initial configs + keyframes for `h` and `l`, plus audio so MixQueue flushes immediately
    pub_res
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        })
        .await
        .unwrap();
    pub_res.send(make_vconfig(0, "h")).await.unwrap();
    pub_res.send(make_vconfig(0, "l")).await.unwrap();
    pub_res.send(make_vframe(0, true, "h")).await.unwrap();
    pub_res.send(make_vframe(0, true, "l")).await.unwrap();
    pub_res.send(make_aframe(0)).await.unwrap();
    pub_res.send(make_aframe(20)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    // 1. Default subscriber (`auto`) gets `h`; explicit `?layer=l` subscriber gets `l`
    let mut sub_auto = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            stream_id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    assert_eq!(sub_auto.available_layers(), vec!["h", "m", "l"]);

    let low_options = stream_types::PlaybackOptions::new(
        Default::default(),
        Default::default(),
        stream_types::LayerSelection::Fixed(stream_types::LayerId::new("l".into()).unwrap()),
    )
    .unwrap();
    let mut sub_low = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            stream_id.clone(),
            low_options,
        ))
        .await
        .unwrap();
    assert_eq!(sub_low.selected_layer(), Some("l"));

    // Initial replay is available before either layer produces another packet.
    assert!(!sub_auto.is_empty());
    assert!(!sub_low.is_empty());
    pub_res.send(make_vframe(20, false, "h")).await.unwrap();
    pub_res.send(make_vframe(20, false, "l")).await.unwrap();
    pub_res.send(make_aframe(25)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    let mut auto_layers = Vec::new();
    while let Ok(Some(f)) = sub_auto.try_recv() {
        if f.is_video() {
            auto_layers.push((
                f.video_layer().map(str::to_owned),
                f.is_sequence_header(),
                f.is_video_key_frame(),
            ));
        }
    }
    assert!(
        auto_layers
            .iter()
            .all(|(l, _, _)| l.as_deref() == Some("h")),
        "auto subscriber must only receive `h` GOP frames, got {:?}",
        auto_layers
    );
    assert!(auto_layers.iter().any(|(_, sh, _)| *sh));
    assert!(auto_layers.iter().any(|(_, _, kf)| *kf));

    let mut low_layers = Vec::new();
    while let Ok(Some(f)) = sub_low.try_recv() {
        if f.is_video() {
            low_layers.push(f.video_layer().map(str::to_owned));
        }
    }
    assert!(
        !low_layers.is_empty() && low_layers.iter().all(|l| l.as_deref() == Some("l")),
        "layer=l subscriber must only receive `l` GOP frames, got {:?}",
        low_layers
    );

    // 2. Invalid layer selection must fail with `InvalidLayer`

    assert!(matches!(
        sub_auto.select_layer(Some("nonexistent".into())).await,
        Err(StreamCenterError::InvalidLayer(_))
    ));

    // 3. Switch `sub_auto` to `"l"`: must request keyframe for `"l"` and hold `"h"` until `"l"` IDR arrives!

    let sel_info = sub_auto.select_layer(Some("l".into())).await.unwrap();
    assert_eq!(sel_info.active_layer.as_deref(), Some("h"));
    assert_eq!(sel_info.target_layer.as_deref(), Some("l"));
    assert_eq!(sel_info.switch_count, 0);

    let ctrl = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        pub_res.recv_control(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        ctrl,
        StreamControl::RequestLayerKeyFrame { ref layer_id } if layer_id == "l"
    ));

    // Send non-keyframe P-frame on `"l"` + P-frame on `"h"`: `"l"` P-frame MUST NOT leak before IDR!
    pub_res.send(make_vframe(40, false, "l")).await.unwrap();
    pub_res.send(make_vframe(40, false, "h")).await.unwrap();
    pub_res.send(make_aframe(40)).await.unwrap();
    pub_res.send(make_aframe(50)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    while let Ok(Some(f)) = sub_auto.try_recv() {
        if f.is_video() {
            assert_eq!(
                f.video_layer(),
                Some("h"),
                "pending switch must stay on `h` until `l` keyframe arrives"
            );
        }
    }

    // Now send `"l"` IDR KeyFrame: `sub_auto` must receive `"l"` VideoConfig + `"l"` KeyFrame!
    pub_res.send(make_vframe(60, true, "l")).await.unwrap();
    pub_res.send(make_vframe(60, false, "h")).await.unwrap();
    pub_res.send(make_aframe(60)).await.unwrap();
    pub_res.send(make_aframe(80)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    let mut switched_video = Vec::new();
    while let Ok(Some(f)) = sub_auto.try_recv() {
        if f.is_video() {
            switched_video.push((
                f.video_layer().map(str::to_owned),
                f.is_sequence_header(),
                f.is_video_key_frame(),
            ));
        }
    }
    assert!(
        switched_video
            .iter()
            .any(|(l, sh, _)| l.as_deref() == Some("l") && *sh),
        "target layer VideoConfig must precede switched IDR, got {:?}",
        switched_video
    );
    assert!(
        switched_video
            .iter()
            .any(|(l, _, kf)| l.as_deref() == Some("l") && *kf),
        "target layer IDR keyframe must be delivered, got {:?}",
        switched_video
    );

    let after_switch = sub_auto.select_layer(Some("l".into())).await.unwrap();
    assert_eq!(after_switch.active_layer.as_deref(), Some("l"));
    assert_eq!(after_switch.switch_count, 1);

    handle.abort();
}

#[tokio::test]
async fn stalled_source_requests_do_not_block_another_publication() {
    let mut center = StreamCenter::new();
    let slow = source_id("slow");
    let fast = source_id("fast");
    let publish = |center: &mut StreamCenter, id: &StreamIdentifier| {
        let (reply, mut result) = oneshot::channel();
        center.process_publish_event(
            PublishRequest::new(PublishProtocol::WebRTC, id.clone()),
            reply,
        );
        result.try_recv().unwrap().unwrap()
    };
    let slow_publication = publish(&mut center, &slow);
    let _fast_publication = publish(&mut center, &fast);
    // Hold only the first source's mailbox. It cannot answer a single request.
    let (signals, mut blocked) = mpsc::channel(4);
    let previous = std::mem::replace(
        &mut center.streams.get_mut(&slow).unwrap().signal_sender,
        signals,
    );
    let (describe_tx, mut description) = oneshot::channel();
    let (subscribe_tx, mut subscription) = oneshot::channel();
    let (select_tx, mut selection) = oneshot::channel();
    let (other_tx, other) = oneshot::channel();
    let removed = [
        SubscriptionId::new(),
        SubscriptionId::new(),
        SubscriptionId::new(),
    ];
    let (busy_tx, busy) = oneshot::channel();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        for event in [
            StreamCenterEvent::Describe {
                preferred_layer: None,
                stream_id: slow.clone(),
                result_sender: describe_tx,
            },
            StreamCenterEvent::Subscribe {
                request: SubscribeRequest::current(
                    PlayProtocol::WebRTC,
                    slow.clone(),
                    Default::default(),
                ),
                result_sender: subscribe_tx,
            },
            StreamCenterEvent::SelectLayer {
                key: slow_publication.key().clone(),
                subscribe_id: SubscriptionId::new(),
                target_layer: None,
                result_sender: select_tx,
            },
            StreamCenterEvent::Unsubscribe {
                key: slow_publication.key().clone(),
                id: removed[0],
            },
            StreamCenterEvent::Unsubscribe {
                key: slow_publication.key().clone(),
                id: removed[1],
            },
            StreamCenterEvent::Unsubscribe {
                key: slow_publication.key().clone(),
                id: removed[2],
            },
            StreamCenterEvent::Describe {
                preferred_layer: None,
                stream_id: slow.clone(),
                result_sender: busy_tx,
            },
            StreamCenterEvent::Describe {
                preferred_layer: None,
                stream_id: fast.clone(),
                result_sender: other_tx,
            },
        ] {
            center.process_event(event);
        }
        assert_eq!(other.await.unwrap().unwrap().stream_id, fast);
        assert!(matches!(busy.await.unwrap(), Err(StreamCenterError::Busy)));
    })
    .await
    .expect("one stalled source blocked the registry");
    assert!(matches!(
        description.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        subscription.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        selection.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        blocked.try_recv(),
        Ok(StreamSignal::Describe { .. })
    ));
    assert!(matches!(
        blocked.try_recv(),
        Ok(StreamSignal::Subscribe { .. })
    ));
    assert!(matches!(
        blocked.try_recv(),
        Ok(StreamSignal::SelectLayer { .. })
    ));
    for expected in removed {
        let signal = tokio::time::timeout(std::time::Duration::from_secs(2), blocked.recv())
            .await
            .unwrap();
        assert!(matches!(signal, Some(StreamSignal::Unsubscribe(id)) if id == expected));
    }
    center.streams.get_mut(&slow).unwrap().signal_sender = previous;
    center.shutdown().await;
}

#[tokio::test]
async fn layer_activation_needs_config_and_space_for_the_complete_keyframe_pair() {
    use crate::{
        obs::{StreamNode, StreamSourceObs},
        signal::StreamSignal,
        stream_source::{StreamSource, SubscribeHandler},
    };
    use std::sync::Arc;
    use tokio::sync::mpsc;

    let id = source_id("layer");
    let node = Arc::new(StreamNode::new(
        id.app().to_owned(),
        id.stream_name().to_owned(),
        Default::default(),
    ));
    let obs = StreamSourceObs::new(
        node.clone(),
        id.to_string(),
        PublishProtocol::WebRTC,
        EndpointInfo::default(),
    );
    let (frames, data) = mpsc::channel(8);
    let (signals, commands) = mpsc::channel(8);
    let mut source = StreamSource::new(
        id,
        data,
        commands,
        mpsc::channel(1).1,
        mpsc::channel(1).0,
        Default::default(),
        obs,
    )
    .with_simulcast_rids(vec!["low".into()]);
    let task = tokio::spawn(async move { source.run().await.unwrap() });

    let mut receivers = Vec::new();
    for capacity in [1, 2] {
        let (data_sender, receiver) = mpsc::channel(capacity);
        let (responder, reply) = oneshot::channel();
        signals
            .send(StreamSignal::Subscribe {
                handler: Box::new(SubscribeHandler {
                    id: SubscriptionId::new(),
                    negotiation: None,
                    _on_remove: tokio_util::sync::CancellationToken::new().drop_guard(),
                    endpoint: Default::default(),
                    attributes: Default::default(),
                    options: Default::default(),
                    data_sender,
                    stat: Default::default(),
                    play_protocol: PlayProtocol::WebRTC,
                    layer_state: Default::default(),
                }),
                responder,
            })
            .await
            .unwrap();
        reply.await.unwrap().unwrap();
        receivers.push(receiver);
    }
    // Reject the initial delta. The first keyframe has no config, so only
    // the second one can activate the layer.
    for frame in [
        make_vframe(0, false, "low"),
        make_vframe(10, true, "low"),
        make_vconfig(0, "low"),
        make_vframe(40, true, "low"),
    ] {
        frames.send(frame).await.unwrap();
    }
    signals.send(StreamSignal::Stop).await.unwrap();
    task.await.unwrap();
    assert!(
        receivers[0].recv().await.is_none(),
        "partial switch reached a slow subscriber"
    );
    assert!(matches!(
        receivers[1].recv().await,
        Some(MediaFrame::VideoConfig { .. })
    ));
    let first = receivers[1].recv().await.unwrap();
    assert!(first.is_video_key_frame());
    assert_eq!(first.get_decode_timestamp_ms(), 40);
    assert!(receivers[1].recv().await.is_none());
    assert_eq!(
        node.gop_and_sync.get_cloned().unwrap().non_keyframe_drops,
        1
    );
}

fn source_id(name: &str) -> StreamIdentifier {
    StreamIdentifier::new("live".into(), name.into()).unwrap()
}

fn local_publish(center: &mut StreamCenter, id: &StreamIdentifier) -> Publication {
    let (tx, mut rx) = oneshot::channel();
    center.process_publish_event(PublishRequest::new(PublishProtocol::RTMP, id.clone()), tx);
    rx.try_recv().unwrap().unwrap()
}

#[tokio::test]
async fn stale_shutdown_cannot_close_a_reused_name() {
    let mut center = StreamCenter::new();
    let id = source_id("reused");
    let a = local_publish(&mut center, &id);
    let key = a.key().clone();
    let old_task = center.streams[&id].task_id;
    let (ack, mut done) = oneshot::channel();
    center.process_event(StreamCenterEvent::Unpublish {
        key: key.clone(),
        writer: a.frames.clone(),
        result_sender: ack,
    });
    assert!(matches!(
        done.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let (tx, mut rx) = oneshot::channel();
    center.process_publish_event(PublishRequest::new(PublishProtocol::RTMP, id.clone()), tx);
    assert!(matches!(
        rx.try_recv(),
        Ok(Err(StreamCenterError::DuplicateStream(_)))
    ));
    // The registry can still process unrelated publications while this one drains.
    let _other = local_publish(&mut center, &source_id("other"));
    drop(a);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false);
    done.await.unwrap().unwrap();
    let b = local_publish(&mut center, &id);
    assert_ne!(key.id, b.id());
    for _ in 0..2 {
        let (ack, done) = oneshot::channel();
        center.process_event(StreamCenterEvent::Unpublish {
            key: key.clone(),
            writer: mpsc::channel(1).0,
            result_sender: ack,
        });
        done.await.unwrap().unwrap();
        center.finish_source(Ok((old_task, Ok(()))), false);
    }
    assert_eq!(center.streams[&id].publication_id, b.id());
    assert!(!b.is_closed(), "A's late cleanup stopped B");
    center.shutdown().await;
    assert!(center.source_keys.is_empty() && center.streams.is_empty());
    assert!(matches!(b.close().await, Err(StreamCenterError::Closed)));
}

#[tokio::test]
async fn publication_cancellation_before_delivery_and_after_reply_releases_the_name() {
    let id = source_id("cancel");
    let mut center = StreamCenter::new();
    let (tx, rx) = oneshot::channel();
    drop(rx);
    center.process_publish_event(PublishRequest::new(PublishProtocol::RTMP, id.clone()), tx);
    assert!(center.streams.is_empty());
    let (tx, rx) = oneshot::channel();
    center.process_publish_event(PublishRequest::new(PublishProtocol::RTMP, id.clone()), tx);
    assert!(center.streams.contains_key(&id));
    drop(rx);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false);
    assert!(center.streams.is_empty());
    let publisher = local_publish(&mut center, &id);
    let mut close = Box::pin(publisher.close());
    assert!(futures::poll!(&mut close).is_pending());
    let event = center.event_receiver.try_recv().unwrap();
    // A queued close holds the sole writer until the registry marks it closing.
    assert!(!center.streams[&id].clean_exit.load(Ordering::Acquire));
    assert!(
        matches!(&event, StreamCenterEvent::Unpublish { writer, .. } if writer.strong_count() == 1)
    );
    center.process_event(event);
    drop(close);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false);
    let _replacement = local_publish(&mut center, &id);
    center.shutdown().await;
}

#[tokio::test]
async fn aborted_source_reports_a_single_error_before_eof_and_releases_the_name() {
    let id = source_id("aborted");
    let mut center = StreamCenter::new();
    let publisher = local_publish(&mut center, &id);
    let (tx, rx) = oneshot::channel();
    center.process_subscribe_event(
        SubscribeRequest::current(PlayProtocol::WebRTC, id.clone(), Default::default()),
        tx,
    );
    let mut sub = rx.await.unwrap().unwrap();
    center.sources.abort_all();
    let joined = center.sources.join_next_with_id().await.unwrap();
    assert!(joined.is_err());
    center.finish_source(joined, false);
    assert!(publisher.is_closed());
    assert!(matches!(
        sub.recv().await,
        Err(StreamCenterError::SourceFailed)
    ));
    assert!(sub.recv().await.unwrap().is_none());
    assert!(sub.try_recv().unwrap().is_none());
    let b = local_publish(&mut center, &id);
    let mut close = Box::pin(publisher.close());
    assert!(futures::poll!(&mut close).is_pending());
    let event = center.event_receiver.try_recv().unwrap();
    center.process_event(event);
    assert!(matches!(close.await, Err(StreamCenterError::SourceFailed)));
    drop(sub);
    assert!(center.event_receiver.is_empty());
    assert_eq!(center.streams[&id].publication_id, b.id());
    center.shutdown().await;
}

#[tokio::test]
async fn late_whep_controls_distinguish_a_missing_source_from_a_replacement() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let id = source_id("late-control");
    let publish = || handle.publish(PublishRequest::new(PublishProtocol::WebRTC, id.clone()));
    let publisher = publish().await.unwrap();
    let sub = handle
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    publisher.close().await.unwrap();
    assert!(
        matches!(sub.select_layer(None).await, Err(StreamCenterError::StreamNotFound(name)) if name == id)
    );
    assert!(
        matches!(sub.begin_validate(true, false).unwrap().await, Err(StreamCenterError::StreamNotFound(name)) if name == id)
    );
    let next = publish().await.unwrap();
    assert!(matches!(
        sub.select_layer(None).await,
        Err(StreamCenterError::PublicationChanged)
    ));
    assert!(matches!(
        sub.begin_validate(true, false).unwrap().await,
        Err(StreamCenterError::PublicationChanged)
    ));
    next.close().await.unwrap();
    task.abort();
}

#[tokio::test]
async fn subscription_close_transfers_cleanup_once_even_when_cancelled() {
    let mut center = StreamCenter::new();
    let id = source_id("quiet");
    let _publisher = local_publish(&mut center, &id);
    let (tx, rx) = oneshot::channel();
    center.process_subscribe_event(
        SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default()),
        tx,
    );
    let sub = rx.await.unwrap().unwrap();
    let mut close = Box::pin(sub.close());
    assert!(futures::poll!(&mut close).is_pending());
    drop(close);
    let event = center.event_receiver.try_recv().unwrap();
    center.process_event(event);
    let (tx, rx) = oneshot::channel();
    center.process_describe_event(id, None, tx);
    assert!(rx.await.unwrap().unwrap().subscribers.is_empty());
    assert!(center.event_receiver.is_empty());
    center.shutdown().await;
}

#[tokio::test]
async fn subscription_close_waits_for_release_when_publication_is_closing() {
    for close_first in [true, false] {
        let mut center = StreamCenter::new();
        let id = source_id("simultaneous-close");
        let publisher = local_publish(&mut center, &id);
        let (tx, rx) = oneshot::channel();
        center.process_subscribe_event(
            SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default()),
            tx,
        );
        let sub = rx.await.unwrap().unwrap();

        // Keep the source alive and its unsubscribe command undelivered.
        // In both orders only the source exiting can release this handler.
        let (blocked_tx, blocked) = mpsc::channel(4);
        let _source = std::mem::replace(
            &mut center.streams.get_mut(&id).unwrap().signal_sender,
            blocked_tx,
        );
        let (tx, ack) = oneshot::channel();
        let stop = StreamCenterEvent::Unpublish {
            key: publisher.key().clone(),
            writer: publisher.frames.clone(),
            result_sender: tx,
        };
        let mut close = Box::pin(sub.close());
        assert!(futures::poll!(&mut close).is_pending());
        let remove = center.event_receiver.try_recv().unwrap();
        let events = if close_first {
            [stop, remove]
        } else {
            [remove, stop]
        };
        for event in events {
            center.process_event(event);
        }
        assert_eq!(blocked.len(), usize::from(!close_first));
        assert!(futures::poll!(&mut close).is_pending());

        drop(publisher);
        let joined = center.sources.join_next_with_id().await.unwrap();
        center.finish_source(joined, false);
        ack.await.unwrap().unwrap();
        assert!(matches!(
            futures::poll!(&mut close),
            std::task::Poll::Ready(Ok(()))
        ));
    }
}

#[tokio::test]
async fn cancelled_registration_does_not_request_a_keyframe_or_register() {
    let mut center = StreamCenter::new();
    let id = source_id("cancel-before-registration");
    let (tx, rx) = oneshot::channel();
    let mut request = PublishRequest::new(PublishProtocol::WebRTC, id.clone());
    request.track_ids.simulcast_rids = vec!["high".into()];
    center.process_publish_event(request, tx);
    let mut publisher = rx.await.unwrap().unwrap();

    let (blocked_tx, mut blocked) = mpsc::channel(4);
    let source = std::mem::replace(
        &mut center.streams.get_mut(&id).unwrap().signal_sender,
        blocked_tx,
    );
    let (tx, rx) = oneshot::channel();
    center.process_subscribe_event(
        SubscribeRequest::current(PlayProtocol::WebRTC, id.clone(), Default::default()),
        tx,
    );
    let mut signal = blocked.recv().await.unwrap();
    drop(rx);
    let StreamSignal::Subscribe { responder, .. } = &mut signal else {
        unreachable!()
    };
    responder.closed().await;

    // Deliver the cancelled subscribe before its queued cleanup. Describe is
    // a barrier on the same FIFO, so any registration or PLI is observable.
    source.send(signal).await.unwrap();
    let (responder, info) = oneshot::channel();
    source
        .send(StreamSignal::Describe {
            preferred_layer: None,
            responder,
        })
        .await
        .unwrap();
    assert!(info.await.unwrap().unwrap().subscribers.is_empty());
    assert!(matches!(
        publisher.control.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    center.streams.get_mut(&id).unwrap().signal_sender = source;
    center.shutdown().await;
}
