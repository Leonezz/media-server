//! Regression fixtures exercise the same subscription boundary as protocol drivers.
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
        SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit, Vp8VideoConfig},
};
use media_core::MediaFrame;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use stream_center::{
    events::{EndpointInfo, StreamCenterEvent, TrackState},
    mix_queue::MixQueue,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::{sync::oneshot, time::timeout};
use tokio_util::bytes::Bytes;

fn video(ms: u64, width: u16, key: bool) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            if key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_ms(ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::copy_from_slice(&width.to_be_bytes()),
        },
    }
}

fn config(width: u32) -> MediaFrame {
    MediaFrame::VideoConfig {
        // In-band RTP config extraction uses zero even on a mid-stream update.
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
            width: Some(width),
            height: Some(240),
            ..Default::default()
        })),
        layer_id: None,
    }
}

fn audio(ms: u64) -> MediaFrame {
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ms * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xfc, 0xff, 0xfe]),
    }
}

fn opus(channels: ChannelLayout) -> MediaFrame {
    let cfg = AudioConfig::Opus(OpusConfig {
        channels,
        ..Default::default()
    });
    MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: cfg.audio_format().unwrap(),
        config: Box::new(cfg),
    }
}

fn center() -> (
    tokio::sync::mpsc::UnboundedSender<StreamCenterEvent>,
    StreamIdentifier,
) {
    let mut center = StreamCenter::new();
    let tx = center.get_event_sender();
    tokio::spawn(async move { center.run().await.unwrap() });
    (
        tx,
        StreamIdentifier {
            app: "live".to_owned(),
            stream_name: "timeline".to_owned(),
        },
    )
}

#[test]
fn deadlines_use_arrival_order_and_skewed_frames_are_delivered_once() {
    let now = Instant::now();
    let delay = Duration::from_millis(500);
    let mut queue = MixQueue::new(100, 50).with_drain_timeout(delay);
    queue.push(audio(40), now).unwrap();
    queue.push(audio(0), now + delay / 2).unwrap();
    assert_eq!(queue.poll_timeout(), Some(now + delay));
    assert!(queue.drain_ready(now + delay / 2).is_empty());
    let frames = queue.drain_ready(now + delay);
    assert_eq!(
        frames
            .iter()
            .map(MediaFrame::get_decode_timestamp_ms)
            .collect::<Vec<_>>(),
        [0, 40]
    );
    assert!(queue.poll_timeout().is_none());
    queue.push(audio(100), now + delay).unwrap();
    queue.push(video(0, 320, true), now + delay).unwrap();
    let ready = queue.drain_ready(now + delay);
    assert_eq!(ready.len(), 1);
    assert!(ready[0].is_video_key_frame());
    assert_eq!(queue.sync_adjustments(), (1, 0));
    assert_eq!(queue.flush().len(), 1);
    assert!(queue.is_empty());
}

#[tokio::test(start_paused = true)]
async fn short_bursts_wake_without_another_packet_and_unpublish_flushes_pending_input() {
    for audio_only in [true, false] {
        let (tx, id) = center();
        let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
            .await
            .unwrap();
        let mut sub = StreamCenter::subscribe(&tx, PlayProtocol::RTMP, &id, &HashMap::new())
            .await
            .unwrap();
        for i in 0..10 {
            publisher
                .frame_sender
                .send(if audio_only {
                    audio(i * 40)
                } else {
                    video(i * 40, 320, true)
                })
                .await
                .unwrap();
        }
        let first = timeout(Duration::from_millis(550), sub.media_receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.get_decode_timestamp_ms(), 0);
        for i in 10..20 {
            publisher
                .frame_sender
                .send(if audio_only {
                    audio(i * 40)
                } else {
                    video(i * 40, 320, true)
                })
                .await
                .unwrap();
        }
        StreamCenter::unpublish(&tx, &id).await.unwrap();
        for i in 1..20 {
            assert_eq!(
                sub.media_receiver
                    .recv()
                    .await
                    .unwrap()
                    .get_decode_timestamp_ms(),
                i * 40
            );
        }
        assert!(sub.media_receiver.recv().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn live_and_late_subscribers_observe_consistent_decoder_generations() {
    let (tx, id) = center();
    let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    let mut live = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &HashMap::new())
        .await
        .unwrap();
    for frame in [
        opus(ChannelLayout::Stereo),
        config(320),
        video(0, 320, true),
        config(640),
        audio(0),
        video(20, 640, false),
        video(40, 640, true),
        audio(40),
        config(640),
        video(60, 640, false),
        audio(60),
    ] {
        publisher.frame_sender.send(frame).await.unwrap();
    }
    let mut widths = Vec::new();
    while widths.len() < 5 {
        let f = timeout(Duration::from_secs(1), live.media_receiver.recv())
            .await
            .unwrap()
            .unwrap();
        match f {
            MediaFrame::VideoConfig { config, .. } => {
                let width = config.dimensions().unwrap().0 as u16;
                if widths.last() != Some(&width) {
                    widths.push(width);
                }
            }
            MediaFrame::Video {
                payload: VideoFrameUnit::Vp8 { frame },
                ..
            } => widths.push(u16::from_be_bytes(frame[..].try_into().unwrap())),
            _ => {}
        }
    }
    assert_eq!(widths, [320, 320, 640, 640, 640]);
    let opts = HashMap::from([("backtraceGopCnt".to_owned(), "2".to_owned())]);
    let mut late = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &opts)
        .await
        .unwrap();
    assert_eq!(
        late.snapshot.video,
        TrackState::Present {
            codec: VideoCodecCommon::VP8,
            revision: 2
        }
    );
    let mut replay = Vec::new();
    while let Ok(frame) = late.media_receiver.try_recv() {
        if frame.is_video() {
            replay.push((frame.is_sequence_header(), frame.get_decode_timestamp_ms()));
        }
    }
    assert_eq!(replay, [(true, 0), (false, 40), (false, 60)]);
    publisher
        .frame_sender
        .send(opus(ChannelLayout::Mono))
        .await
        .unwrap();
    while !matches!(
        late.media_receiver.recv().await,
        Some(MediaFrame::AudioConfig { .. })
    ) {}
    let mut after_audio = StreamCenter::subscribe(&tx, PlayProtocol::RTMP, &id, &opts)
        .await
        .unwrap();
    let mut keys = 0;
    while let Ok(frame) = after_audio.media_receiver.try_recv() {
        keys += usize::from(frame.is_video_key_frame());
        assert!(!matches!(frame, MediaFrame::Audio { .. }));
    }
    assert_eq!(keys, 1);
    StreamCenter::unpublish(&tx, &id).await.unwrap();
    let _new_publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    let fresh = StreamCenter::subscribe(&tx, PlayProtocol::RTMP, &id, &opts)
        .await
        .unwrap();
    assert_ne!(fresh.snapshot.publication_id, late.snapshot.publication_id);
    assert!(fresh.media_receiver.is_empty());
    assert_eq!(fresh.snapshot.video, TrackState::Unknown);
}

#[tokio::test]
async fn cancelled_subscribe_replies_release_quiet_stream_registrations() {
    let (tx, id) = center();
    let _publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    for cancel_before_send in [true, false] {
        let (responder, reply) = oneshot::channel();
        tx.send(StreamCenterEvent::Subscribe {
            stream_id: id.clone(),
            protocol: PlayProtocol::WebRTC,
            endpoint: EndpointInfo::default(),
            context: HashMap::new(),
            result_sender: responder,
        })
        .unwrap();
        if !cancel_before_send {
            assert_eq!(
                StreamCenter::describe(&tx, &id)
                    .await
                    .unwrap()
                    .subscribers
                    .len(),
                1
            );
        }
        drop(reply);
        // A barrier allows either a dropped oneshot or a queued reply to release its receiver.
        let _ = StreamCenter::describe(&tx, &id).await.unwrap();
        assert!(
            StreamCenter::describe(&tx, &id)
                .await
                .unwrap()
                .subscribers
                .is_empty()
        );
    }
}

#[tokio::test]
async fn publisher_eof_flushes_and_stale_completion_cannot_remove_a_replacement() {
    let (tx, id) = center();
    let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    let mut sub = StreamCenter::subscribe(&tx, PlayProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    publisher.frame_sender.send(audio(10)).await.unwrap();
    drop(publisher);
    timeout(Duration::from_secs(1), async {
        assert_eq!(
            sub.media_receiver
                .recv()
                .await
                .unwrap()
                .get_decode_timestamp_ms(),
            10
        );
        assert!(sub.media_receiver.recv().await.is_none());
    })
    .await
    .unwrap();
    let _replacement = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    tx.send(StreamCenterEvent::SourceEnded {
        stream_id: id.clone(),
        publication_id: sub.snapshot.publication_id,
    })
    .unwrap();
    let published = StreamCenter::describe(&tx, &id).await.unwrap();
    assert_ne!(
        published.snapshot.publication_id,
        sub.snapshot.publication_id
    );
    assert!(published.subscribers.is_empty());
}

#[tokio::test]
async fn layer_activation_needs_config_and_space_for_the_complete_keyframe_pair() {
    use std::sync::Arc;
    use stream_center::{
        obs::{StreamNode, StreamSourceObs},
        signal::StreamSignal,
        stream_source::{ParsedContext, StreamSource, SubscribeHandler},
    };
    use tokio::sync::mpsc;
    use uuid::Uuid;

    let id = StreamIdentifier {
        app: "live".into(),
        stream_name: "layer".into(),
    };
    let node = Arc::new(StreamNode::new(
        id.app.clone(),
        id.stream_name.clone(),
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
                    id: Uuid::now_v7(),
                    endpoint: Default::default(),
                    context: Default::default(),
                    parsed_context: ParsedContext::from(&HashMap::new()),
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
        video(0, 320, false),
        video(10, 320, true),
        config(640),
        video(40, 640, true),
    ] {
        frames
            .send(frame.with_video_layer(Some("low".into())))
            .await
            .unwrap();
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

async fn next_video(receiver: &mut stream_center::events::MediaReceiver) -> MediaFrame {
    timeout(Duration::from_secs(2), async {
        loop {
            let frame = receiver.recv().await.expect("source ended");
            if matches!(frame, MediaFrame::Video { .. }) {
                break frame;
            }
        }
    })
    .await
    .expect("no coded video")
}

#[tokio::test(start_paused = true)]
async fn live_only_keeps_headers_and_waits_for_the_next_keyframe() {
    let (tx, id) = center();
    let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    let mut existing = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &HashMap::new())
        .await
        .unwrap();
    for frame in [
        config(640),
        video(10, 640, true),
        video(20, 640, false),
        audio(30),
    ] {
        publisher.frame_sender.send(frame).await.unwrap();
    }
    for dts in [10, 20] {
        assert_eq!(
            next_video(&mut existing.media_receiver)
                .await
                .get_decode_timestamp_ms(),
            dts
        );
    }
    let opts = HashMap::from([("backtraceGopCnt".to_owned(), "0".to_owned())]);
    let mut live = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &opts)
        .await
        .unwrap();
    let mut cached = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &HashMap::new())
        .await
        .unwrap();
    assert!(matches!(
        live.media_receiver.try_recv(),
        Ok(MediaFrame::VideoConfig { .. })
    ));
    assert!(live.media_receiver.is_empty());
    assert_eq!(
        next_video(&mut cached.media_receiver)
            .await
            .get_decode_timestamp_ms(),
        10
    );
    for frame in [
        video(40, 640, false),
        video(50, 640, true),
        video(60, 640, false),
    ] {
        publisher.frame_sender.send(frame).await.unwrap();
    }
    for dts in [50, 60] {
        assert_eq!(
            next_video(&mut live.media_receiver)
                .await
                .get_decode_timestamp_ms(),
            dts
        );
    }
    assert_eq!(
        next_video(&mut existing.media_receiver)
            .await
            .get_decode_timestamp_ms(),
        40
    );
}

#[tokio::test(start_paused = true)]
async fn replay_eviction_does_not_interrupt_a_live_decoder() {
    let (tx, id) = center();
    let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &HashMap::new())
        .await
        .unwrap();
    let mut existing = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &HashMap::new())
        .await
        .unwrap();
    // Only the cached keyframe is evicted. The existing viewer has already received it.
    for frame in [
        config(640),
        video(10, 640, true),
        video(60_011, 640, false),
        video(60_012, 640, false),
        audio(60_013),
    ] {
        publisher.frame_sender.send(frame).await.unwrap();
    }
    for dts in [10, 60_011, 60_012] {
        assert_eq!(
            next_video(&mut existing.media_receiver)
                .await
                .get_decode_timestamp_ms(),
            dts
        );
    }
    let mut late = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &HashMap::new())
        .await
        .unwrap();
    for frame in [video(60_014, 640, false), video(60_015, 640, true)] {
        publisher.frame_sender.send(frame).await.unwrap();
    }
    assert_eq!(
        next_video(&mut existing.media_receiver)
            .await
            .get_decode_timestamp_ms(),
        60_014
    );
    assert_eq!(
        next_video(&mut late.media_receiver)
            .await
            .get_decode_timestamp_ms(),
        60_015
    );
}

#[tokio::test(start_paused = true)]
async fn layer_replay_uses_one_rendition_and_interleaves_shared_audio() {
    let (tx, id) = center();
    let (result_sender, reply) = oneshot::channel();
    tx.send(StreamCenterEvent::Publish {
        stream_id: id.clone(),
        protocol: PublishProtocol::WebRTC,
        endpoint: EndpointInfo::default(),
        context: HashMap::new(),
        track_ids: Box::new(stream_center::events::StreamTrackIds {
            simulcast_rids: vec!["h".into(), "l".into()],
            ..Default::default()
        }),
        result_sender,
    })
    .unwrap();
    let publisher = reply.await.unwrap().unwrap();
    let low = |frame: MediaFrame| frame.with_video_layer(Some("l".into()));
    let high = |frame: MediaFrame| frame.with_video_layer(Some("h".into()));
    let mut witness = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &HashMap::new())
        .await
        .unwrap();
    for frame in [
        opus(ChannelLayout::Stereo),
        high(config(1280)),
        low(config(320)),
        high(video(10, 1280, true)),
        low(video(10, 320, true)),
        audio(15),
        high(video(20, 1280, true)),
        low(video(20, 320, true)),
        audio(25),
        high(video(30, 1280, false)),
    ] {
        publisher.frame_sender.send(frame).await.unwrap();
    }
    for dts in [10, 20, 30] {
        assert_eq!(
            next_video(&mut witness.media_receiver)
                .await
                .get_decode_timestamp_ms(),
            dts
        );
    }
    for count in ["2", "1", "0"] {
        let opts = HashMap::from([
            ("layer".to_owned(), "l".to_owned()),
            ("backtraceGopCnt".to_owned(), count.to_owned()),
        ]);
        let mut sub = StreamCenter::subscribe(&tx, PlayProtocol::HTTPFLV, &id, &opts)
            .await
            .unwrap();
        assert_eq!(sub.selected_layer.as_deref(), Some("l"));
        let mut frames = vec![];
        let mut width = None;
        let mut dimensions = None;
        while let Ok(frame) = sub.media_receiver.try_recv() {
            match &frame {
                MediaFrame::Metadata { metadata, .. } => width = metadata.width,
                MediaFrame::VideoConfig { config, .. } => dimensions = config.dimensions(),
                MediaFrame::AudioConfig { .. } => {}
                _ => {
                    if frame.is_video() {
                        assert_eq!(frame.video_layer(), Some("l"));
                    }
                    frames.push(frame.get_decode_timestamp_ms());
                }
            }
        }
        assert_eq!(width, Some(320));
        assert_eq!(dimensions, Some((320, 240)));
        assert_eq!(
            frames,
            match count {
                "2" => vec![10, 15, 20, 25],
                "1" => vec![20, 25],
                _ => vec![],
            }
        );
        publisher
            .frame_sender
            .send(MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::new(media_core::StreamMetadata {
                    width: Some(1280),
                    frame_rate: Some(25.0),
                    ..Default::default()
                }),
            })
            .await
            .unwrap();
        let Some(MediaFrame::Metadata { metadata, .. }) =
            timeout(Duration::from_secs(1), sub.media_receiver.recv())
                .await
                .unwrap()
        else {
            panic!("expected updated metadata");
        };
        assert_eq!(metadata.width, Some(320));
        assert_eq!(metadata.frame_rate, Some(25.0));
    }
}

#[tokio::test(start_paused = true)]
async fn auto_selection_skips_a_higher_layer_without_a_keyframe() {
    let (tx, id) = center();
    let publisher = StreamCenter::publish(&tx, PublishProtocol::WebRTC, &id, &HashMap::new())
        .await
        .unwrap();
    let mut witness = StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &id, &HashMap::new())
        .await
        .unwrap();
    for (rid, frame) in [
        ("h", config(1280)),
        ("l", config(320)),
        ("h", video(10, 1280, false)),
        ("l", video(20, 320, true)),
        ("h", video(30, 1280, false)),
    ] {
        publisher
            .frame_sender
            .send(frame.with_video_layer(Some(rid.into())))
            .await
            .unwrap();
    }
    assert_eq!(
        next_video(&mut witness.media_receiver).await.video_layer(),
        Some("l")
    );
    let mut late = StreamCenter::subscribe(&tx, PlayProtocol::WebRTC, &id, &HashMap::new())
        .await
        .unwrap();
    assert_eq!(late.selected_layer.as_deref(), Some("l"));
    assert_eq!(
        next_video(&mut late.media_receiver).await.video_layer(),
        Some("l")
    );
}
