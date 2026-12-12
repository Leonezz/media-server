use super::*;
use crate::{control::OpaqueControl, gop::MediaFrame};

#[derive(Debug, PartialEq, Eq)]
struct CustomProtoFeedback(u32);

#[tokio::test]
async fn test_reverse_control_channel_and_throttling() {
    let (hub, _layer) = ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(hub.clone());
    let tx = center.get_event_sender();
    let handle = tokio::spawn(async move {
        let _ = center.run().await;
    });

    let stream_id = StreamIdentifier {
        app: "live".to_string(),
        stream_name: "test".to_string(),
    };

    let mut pub_res = StreamCenter::publish_with_endpoint(
        &tx,
        PublishProtocol::WebRTC,
        &stream_id,
        EndpointInfo::new(Some("whip-sess-1".into()), None),
        &HashMap::new(),
    )
    .await
    .unwrap();

    let sub_res = StreamCenter::subscribe_with_endpoint(
        &tx,
        PlayProtocol::WebRTC,
        &stream_id,
        EndpointInfo::new(Some("whep-sess-1".into()), None),
        &HashMap::new(),
    )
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
    sub_res
        .control_sender
        .send(StreamControl::RequestKeyFrame)
        .await
        .unwrap();
    sub_res
        .control_sender
        .send(StreamControl::RequestKeyFrame)
        .await
        .unwrap();

    // Opaque protocol-specific control should always pass through untouched
    sub_res
        .control_sender
        .send(StreamControl::Opaque(OpaqueControl::new(
            "webrtc",
            CustomProtoFeedback(42),
        )))
        .await
        .unwrap();

    let first = pub_res.control_receiver.recv().await.unwrap();
    assert!(matches!(first, StreamControl::RequestKeyFrame));

    let second = pub_res.control_receiver.recv().await.unwrap();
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

    StreamCenter::unpublish(&tx, &stream_id).await.unwrap();
    assert!(hub.get_node(Some("stream"), "live/test", false).is_none());
    assert!(hub.get_node(Some("stream"), "live/test", true).is_some());
    handle.abort();
}

#[tokio::test]
async fn test_simulcast_multi_layer_gop_and_keyframe_gated_switch() {
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
        video::{H264VideoConfig, VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use tokio_util::bytes::Bytes;

    let make_vconfig = |ts_ms: u64, layer: &str| MediaFrame::VideoConfig {
        timestamp_nano: ts_ms * 1_000_000,
        config: Box::new(VideoConfig::from(H264VideoConfig {
            sps: None,
            pps: None,
            sps_ext: None,
            avc_decoder_configuration_record: None,
        })),
        layer_id: Some(layer.to_string()),
    };
    let make_vframe = |ts_ms: u64, is_key: bool, layer: &str| MediaFrame::Video {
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
    };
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
    let tx = center.get_event_sender();
    let handle = tokio::spawn(async move {
        let _ = center.run().await;
    });

    let stream_id = StreamIdentifier {
        app: "live".to_string(),
        stream_name: "sim".to_string(),
    };

    let (pub_tx, pub_rx) = oneshot::channel();
    tx.send(StreamCenterEvent::Publish {
        protocol: PublishProtocol::WebRTC,
        stream_id: stream_id.clone(),
        endpoint: EndpointInfo::new(Some("whip-sim".into()), None),
        track_ids: Box::new(StreamTrackIds {
            simulcast_rids: vec!["h".into(), "m".into(), "l".into()],
            ..Default::default()
        }),
        context: HashMap::new(),
        result_sender: pub_tx,
    })
    .unwrap();
    let mut pub_res = pub_rx.await.unwrap().unwrap();

    // Seed initial configs + keyframes for `h` and `l`, plus audio so MixQueue flushes immediately
    pub_res
        .frame_sender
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
    pub_res
        .frame_sender
        .send(make_vconfig(0, "h"))
        .await
        .unwrap();
    pub_res
        .frame_sender
        .send(make_vconfig(0, "l"))
        .await
        .unwrap();
    pub_res
        .frame_sender
        .send(make_vframe(0, true, "h"))
        .await
        .unwrap();
    pub_res
        .frame_sender
        .send(make_vframe(0, true, "l"))
        .await
        .unwrap();
    pub_res.frame_sender.send(make_aframe(0)).await.unwrap();
    pub_res.frame_sender.send(make_aframe(20)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    // 1. Default subscriber (`auto`) gets `h`; explicit `?layer=l` subscriber gets `l`
    let mut sub_auto =
        StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &stream_id, &HashMap::new())
            .await
            .unwrap();
    assert_eq!(sub_auto.available_layers, vec!["h", "m", "l"]);

    let mut low_ctx = HashMap::new();
    low_ctx.insert("layer".to_string(), "l".to_string());
    let mut sub_low = StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &stream_id, &low_ctx)
        .await
        .unwrap();
    assert_eq!(sub_low.selected_layer.as_deref(), Some("l"));

    // Initial replay is available before either layer produces another packet.
    assert!(!sub_auto.media_receiver.is_empty());
    assert!(!sub_low.media_receiver.is_empty());
    pub_res
        .frame_sender
        .send(make_vframe(20, false, "h"))
        .await
        .unwrap();
    pub_res
        .frame_sender
        .send(make_vframe(20, false, "l"))
        .await
        .unwrap();
    pub_res.frame_sender.send(make_aframe(25)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    let mut auto_layers = Vec::new();
    while let Ok(f) = sub_auto.media_receiver.try_recv() {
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
    while let Ok(f) = sub_low.media_receiver.try_recv() {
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
    let (bad_tx, bad_rx) = oneshot::channel();
    tx.send(StreamCenterEvent::SelectLayer {
        stream_id: stream_id.clone(),
        subscribe_id: sub_auto.subscribe_id,
        target_layer: Some("nonexistent".into()),
        result_sender: bad_tx,
    })
    .unwrap();
    assert!(matches!(
        bad_rx.await.unwrap(),
        Err(StreamCenterError::InvalidLayer(_))
    ));

    // 3. Switch `sub_auto` to `"l"`: must request keyframe for `"l"` and hold `"h"` until `"l"` IDR arrives!
    let (sel_tx, sel_rx) = oneshot::channel();
    tx.send(StreamCenterEvent::SelectLayer {
        stream_id: stream_id.clone(),
        subscribe_id: sub_auto.subscribe_id,
        target_layer: Some("l".into()),
        result_sender: sel_tx,
    })
    .unwrap();
    let sel_info = sel_rx.await.unwrap().unwrap();
    assert_eq!(sel_info.active_layer.as_deref(), Some("h"));
    assert_eq!(sel_info.target_layer.as_deref(), Some("l"));
    assert_eq!(sel_info.switch_count, 0);

    let ctrl = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        pub_res.control_receiver.recv(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        ctrl,
        StreamControl::RequestLayerKeyFrame { ref layer_id } if layer_id == "l"
    ));

    // Send non-keyframe P-frame on `"l"` + P-frame on `"h"`: `"l"` P-frame MUST NOT leak before IDR!
    pub_res
        .frame_sender
        .send(make_vframe(40, false, "l"))
        .await
        .unwrap();
    pub_res
        .frame_sender
        .send(make_vframe(40, false, "h"))
        .await
        .unwrap();
    pub_res.frame_sender.send(make_aframe(40)).await.unwrap();
    pub_res.frame_sender.send(make_aframe(50)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    while let Ok(f) = sub_auto.media_receiver.try_recv() {
        if f.is_video() {
            assert_eq!(
                f.video_layer(),
                Some("h"),
                "pending switch must stay on `h` until `l` keyframe arrives"
            );
        }
    }

    // Now send `"l"` IDR KeyFrame: `sub_auto` must receive `"l"` VideoConfig + `"l"` KeyFrame!
    pub_res
        .frame_sender
        .send(make_vframe(60, true, "l"))
        .await
        .unwrap();
    pub_res
        .frame_sender
        .send(make_vframe(60, false, "h"))
        .await
        .unwrap();
    pub_res.frame_sender.send(make_aframe(60)).await.unwrap();
    pub_res.frame_sender.send(make_aframe(80)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;

    let mut switched_video = Vec::new();
    while let Ok(f) = sub_auto.media_receiver.try_recv() {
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

    let (q_tx, q_rx) = oneshot::channel();
    tx.send(StreamCenterEvent::SelectLayer {
        stream_id: stream_id.clone(),
        subscribe_id: sub_auto.subscribe_id,
        target_layer: Some("l".into()),
        result_sender: q_tx,
    })
    .unwrap();
    let after_switch = q_rx.await.unwrap().unwrap();
    assert_eq!(after_switch.active_layer.as_deref(), Some("l"));
    assert_eq!(after_switch.switch_count, 1);

    handle.abort();
}

#[tokio::test]
async fn stalled_source_requests_do_not_block_another_publication() {
    let mut center = StreamCenter::new();
    let slow = StreamIdentifier {
        app: "live".into(),
        stream_name: "slow".into(),
    };
    let fast = StreamIdentifier {
        app: "live".into(),
        stream_name: "fast".into(),
    };
    let publish = |center: &mut StreamCenter, id: &StreamIdentifier| {
        let (reply, mut result) = oneshot::channel();
        center
            .process_publish_event(
                PublishProtocol::WebRTC,
                id.clone(),
                EndpointInfo::default(),
                StreamTrackIds::default(),
                HashMap::new(),
                reply,
            )
            .unwrap();
        result.try_recv().unwrap().unwrap()
    };
    let _slow_publication = publish(&mut center, &slow);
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
    let removed = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
    let (busy_tx, busy) = oneshot::channel();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        for event in [
            StreamCenterEvent::Describe {
                stream_id: slow.clone(),
                result_sender: describe_tx,
            },
            StreamCenterEvent::Subscribe {
                stream_id: slow.clone(),
                protocol: PlayProtocol::WebRTC,
                endpoint: EndpointInfo::default(),
                context: HashMap::new(),
                result_sender: subscribe_tx,
            },
            StreamCenterEvent::SelectLayer {
                stream_id: slow.clone(),
                subscribe_id: Uuid::now_v7(),
                target_layer: None,
                result_sender: select_tx,
            },
            StreamCenterEvent::Unsubscribe { stream_id: slow.clone(), uuid: removed[0], result_sender: None },
            StreamCenterEvent::Unsubscribe { stream_id: slow.clone(), uuid: removed[1], result_sender: None },
            StreamCenterEvent::Unsubscribe { stream_id: slow.clone(), uuid: removed[2], result_sender: None },
            StreamCenterEvent::Describe { stream_id: slow.clone(), result_sender: busy_tx },
            StreamCenterEvent::Describe {
                stream_id: fast.clone(),
                result_sender: other_tx,
            },
        ] {
            center.process_event(event).await.unwrap();
        }
        assert_eq!(other.await.unwrap().unwrap().stream_id, fast);
        assert!(matches!(busy.await.unwrap(), Err(StreamCenterError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock));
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
        assert!(matches!(signal, Some(StreamSignal::Unsubscribe { uuid, .. }) if uuid == expected));
    }
    center.streams.get_mut(&slow).unwrap().signal_sender = previous;
    center.shutdown().await;
}
