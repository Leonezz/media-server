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
use std::time::{Duration, Instant};
use stream_center::{
    events::{PublishRequest, SubscribeRequest, Subscription, TrackRevision, TrackState},
    mix_queue::MixQueue,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{EndpointInfo, StreamIdentifier};
use stream_types::{LayerId, LayerSelection, PlaybackOptions};
use tokio::time::timeout;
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

fn center() -> (StreamCenterHandle, StreamIdentifier) {
    let mut center = StreamCenter::new();
    let tx = center.handle();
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
        let publisher = tx
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        let mut sub = tx
            .subscribe(SubscribeRequest::current(
                PlayProtocol::RTMP,
                id.clone(),
                Default::default(),
            ))
            .await
            .unwrap();
        for i in 0..10 {
            publisher
                .send(if audio_only {
                    audio(i * 40)
                } else {
                    video(i * 40, 320, true)
                })
                .await
                .unwrap();
        }
        let first = timeout(Duration::from_millis(550), sub.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.get_decode_timestamp_ms(), 0);
        for i in 10..20 {
            publisher
                .send(if audio_only {
                    audio(i * 40)
                } else {
                    video(i * 40, 320, true)
                })
                .await
                .unwrap();
        }
        publisher.close().await.unwrap();
        for i in 1..20 {
            assert_eq!(
                sub.recv().await.unwrap().unwrap().get_decode_timestamp_ms(),
                i * 40
            );
        }
        assert!(sub.recv().await.unwrap().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn live_and_late_subscribers_observe_consistent_decoder_generations() {
    let (tx, id) = center();
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut live = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            Default::default(),
        ))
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
        publisher.send(frame).await.unwrap();
    }
    let mut widths = Vec::new();
    while widths.len() < 5 {
        let f = timeout(Duration::from_secs(1), live.recv())
            .await
            .unwrap()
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
    let opts = PlaybackOptions::new(Default::default(), 2usize.into(), Default::default()).unwrap();
    let mut late = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            opts.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(
        late.snapshot().video,
        TrackState::Present {
            codec: VideoCodecCommon::VP8,
            revision: TrackRevision(2)
        }
    );
    let mut replay = Vec::new();
    while let Ok(Some(frame)) = late.try_recv() {
        if frame.is_video() {
            replay.push((frame.is_sequence_header(), frame.get_decode_timestamp_ms()));
        }
    }
    assert_eq!(replay, [(true, 0), (false, 40), (false, 60)]);
    publisher.send(opus(ChannelLayout::Mono)).await.unwrap();
    while !matches!(
        late.recv().await.unwrap(),
        Some(MediaFrame::AudioConfig { .. })
    ) {}
    let mut after_audio = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id.clone(),
            opts.clone(),
        ))
        .await
        .unwrap();
    let mut keys = 0;
    while let Ok(Some(frame)) = after_audio.try_recv() {
        keys += usize::from(frame.is_video_key_frame());
        assert!(!matches!(frame, MediaFrame::Audio { .. }));
    }
    assert_eq!(keys, 1);
    publisher.close().await.unwrap();
    let _new_publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let fresh = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id.clone(),
            opts.clone(),
        ))
        .await
        .unwrap();
    assert_ne!(
        fresh.snapshot().publication_id,
        late.snapshot().publication_id
    );
    assert!(fresh.is_empty());
    assert_eq!(fresh.snapshot().video, TrackState::Unknown);
}

#[tokio::test]
async fn cancelled_subscribe_replies_release_quiet_stream_registrations() {
    let (tx, id) = center();
    let _publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    for cancel_before_send in [true, false] {
        let mut reply = Box::pin(tx.subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            Default::default(),
        )));
        assert!(futures::poll!(&mut reply).is_pending());
        if !cancel_before_send {
            assert_eq!(tx.describe(&id).await.unwrap().subscribers.len(), 1);
        }
        drop(reply);
        // A barrier allows either a dropped oneshot or a queued reply to release its receiver.
        let _ = tx.describe(&id).await.unwrap();
        assert!(tx.describe(&id).await.unwrap().subscribers.is_empty());
    }
}

#[tokio::test]
async fn publisher_eof_flushes_and_old_subscriber_cannot_control_a_replacement() {
    let (tx, id) = center();
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut sub = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    publisher.send(audio(10)).await.unwrap();
    drop(publisher);
    timeout(Duration::from_secs(1), async {
        assert_eq!(
            sub.recv().await.unwrap().unwrap().get_decode_timestamp_ms(),
            10
        );
        assert!(sub.recv().await.unwrap().is_none());
    })
    .await
    .unwrap();
    let old_id = sub.publication().id;
    let _replacement = timeout(Duration::from_secs(1), async {
        loop {
            match tx
                .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
                .await
            {
                Ok(publisher) => break publisher,
                Err(stream_center::errors::StreamCenterError::DuplicateStream(_)) => {
                    tokio::task::yield_now().await
                }
                Err(err) => panic!("{err}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        sub.select_layer(None).await,
        Err(stream_center::errors::StreamCenterError::PublicationChanged)
    ));
    sub.close().await.unwrap();
    let published = tx.describe(&id).await.unwrap();
    assert_ne!(published.snapshot.publication_id, old_id);
    assert!(published.subscribers.is_empty());
}

async fn next_video(receiver: &mut Subscription) -> MediaFrame {
    timeout(Duration::from_secs(2), async {
        loop {
            let frame = receiver.recv().await.unwrap().expect("source ended");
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
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut existing = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    for frame in [
        config(640),
        video(10, 640, true),
        video(20, 640, false),
        audio(30),
    ] {
        publisher.send(frame).await.unwrap();
    }
    for dts in [10, 20] {
        assert_eq!(
            next_video(&mut existing).await.get_decode_timestamp_ms(),
            dts
        );
    }
    let opts = PlaybackOptions::new(Default::default(), 0usize.into(), Default::default()).unwrap();
    let mut live = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            opts.clone(),
        ))
        .await
        .unwrap();
    let mut cached = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    assert!(matches!(
        live.try_recv(),
        Ok(Some(MediaFrame::VideoConfig { .. }))
    ));
    assert!(live.is_empty());
    assert_eq!(next_video(&mut cached).await.get_decode_timestamp_ms(), 10);
    for frame in [
        video(40, 640, false),
        video(50, 640, true),
        video(60, 640, false),
    ] {
        publisher.send(frame).await.unwrap();
    }
    for dts in [50, 60] {
        assert_eq!(next_video(&mut live).await.get_decode_timestamp_ms(), dts);
    }
    assert_eq!(
        next_video(&mut existing).await.get_decode_timestamp_ms(),
        40
    );
}

#[tokio::test(start_paused = true)]
async fn replay_eviction_does_not_interrupt_a_live_decoder() {
    let (tx, id) = center();
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut existing = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            Default::default(),
        ))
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
        publisher.send(frame).await.unwrap();
    }
    for dts in [10, 60_011, 60_012] {
        assert_eq!(
            next_video(&mut existing).await.get_decode_timestamp_ms(),
            dts
        );
    }
    let mut late = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    for frame in [video(60_014, 640, false), video(60_015, 640, true)] {
        publisher.send(frame).await.unwrap();
    }
    assert_eq!(
        next_video(&mut existing).await.get_decode_timestamp_ms(),
        60_014
    );
    assert_eq!(
        next_video(&mut late).await.get_decode_timestamp_ms(),
        60_015
    );
}

#[tokio::test(start_paused = true)]
async fn layer_replay_uses_one_rendition_and_interleaves_shared_audio() {
    let (tx, id) = center();
    let publisher = tx
        .publish(PublishRequest {
            stream_id: id.clone(),
            protocol: PublishProtocol::WebRTC,
            endpoint: EndpointInfo::default(),
            attributes: Default::default(),
            track_ids: stream_center::events::StreamTrackIds {
                simulcast_rids: vec!["h".into(), "l".into()],
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let low = |frame: MediaFrame| frame.with_video_layer(Some("l".into()));
    let high = |frame: MediaFrame| frame.with_video_layer(Some("h".into()));
    let mut witness = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id.clone(),
            Default::default(),
        ))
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
        publisher.send(frame).await.unwrap();
    }
    for dts in [10, 20, 30] {
        assert_eq!(
            next_video(&mut witness).await.get_decode_timestamp_ms(),
            dts
        );
    }
    for count in [2usize, 1, 0] {
        let opts = PlaybackOptions::new(
            Default::default(),
            count.into(),
            LayerSelection::Fixed(LayerId::new("l".into()).unwrap()),
        )
        .unwrap();
        let mut sub = tx
            .subscribe(SubscribeRequest::current(
                PlayProtocol::HTTPFLV,
                id.clone(),
                opts.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(sub.selected_layer(), Some("l"));
        let mut frames = vec![];
        let mut width = None;
        let mut dimensions = None;
        while let Ok(Some(frame)) = sub.try_recv() {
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
                2 => vec![10, 15, 20, 25],
                1 => vec![20, 25],
                _ => vec![],
            }
        );
        publisher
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
            timeout(Duration::from_secs(1), sub.recv())
                .await
                .unwrap()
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
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::WebRTC, id.clone()))
        .await
        .unwrap();
    let mut witness = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            Default::default(),
        ))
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
            .send(frame.with_video_layer(Some(rid.into())))
            .await
            .unwrap();
    }
    assert_eq!(next_video(&mut witness).await.video_layer(), Some("l"));
    let mut late = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    assert_eq!(late.selected_layer(), Some("l"));
    assert_eq!(next_video(&mut late).await.video_layer(), Some("l"));
}

#[tokio::test]
async fn negotiated_subscription_checks_the_selected_rid_before_replay_or_feedback() {
    use stream_center::{
        errors::StreamCenterError,
        events::{NegotiationSnapshot, RevisionPolicy, StreamTrackIds},
    };
    let (tx, id) = center();
    let mut publisher = tx
        .publish(PublishRequest {
            track_ids: StreamTrackIds {
                announced_video_codec: Some(VideoCodecCommon::VP8),
                simulcast_rids: vec!["high".into(), "low".into()],
                ..Default::default()
            },
            ..PublishRequest::new(PublishProtocol::WebRTC, id.clone())
        })
        .await
        .unwrap();
    let desc = tx.describe(&id).await.unwrap();
    assert_eq!(desc.selected_layer.as_deref(), Some("high"));
    let plan = |policy| NegotiationSnapshot::from_description(&desc, policy);
    let request = |plan| {
        SubscribeRequest::negotiated(
            PlayProtocol::WebRTC,
            plan,
            PlaybackOptions::default(),
            false,
            true,
        )
        .unwrap()
    };
    let low = |frame: MediaFrame| frame.with_video_layer(Some("low".into()));
    let high = |frame: MediaFrame| frame.with_video_layer(Some("high".into()));
    // The config-only low layer is now primary. Wait for an observed revision,
    // not a timer or presumed ordering between data and control mailboxes.
    let wait_low = |n| {
        let tx = tx.clone();
        let id = id.clone();
        async move {
            timeout(Duration::from_secs(2), async {
                loop {
                    let d = tx.describe(&id).await.unwrap();
                    if let TrackState::Present {
                        revision: TrackRevision(r),
                        ..
                    } = d.snapshot.for_layer(Some("low"))
                        && r == n
                    {
                        break d;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap()
        }
    };
    publisher.send(low(config(320))).await.unwrap();
    let next = wait_low(1).await;
    assert_eq!(next.selected_layer.as_deref(), Some("low"));
    let high_view = tx.describe_layer(&id, Some("high")).await.unwrap();
    assert_eq!(high_view.selected_layer.as_deref(), Some("high"));
    assert!(high_view.video_config.is_none());
    assert_eq!(high_view.snapshot.video, desc.snapshot.video);
    assert!(matches!(
        tx.describe_layer(&id, Some("missing")).await,
        Err(StreamCenterError::InvalidLayer(rid)) if rid == "missing"
    ));
    let exact = plan(RevisionPolicy::Exact);
    assert!(matches!(
        tx.subscribe(request(exact.clone().with_preferred_layer(None)))
            .await,
        Err(StreamCenterError::NegotiationStale)
    ));
    assert!(tx.describe(&id).await.unwrap().subscribers.is_empty());
    // If the rejected subscription requested a keyframe the low-layer request
    // would be ahead of this high-layer request in the control FIFO.
    let high_only = tx.subscribe(request(exact)).await.unwrap();
    assert_eq!(high_only.selected_layer(), Some("high"));
    let control = timeout(Duration::from_secs(2), publisher.recv_control())
        .await
        .unwrap();
    assert!(matches!(control,
        Some(stream_center::control::StreamControl::RequestLayerKeyFrame { layer_id })
            if layer_id == "high"
    ));
    high_only.close().await.unwrap();
    let auto = plan(RevisionPolicy::ConfirmAnnouncedCodec).with_preferred_layer(None);
    let mut sub = tx.subscribe(request(auto.clone())).await.unwrap();
    assert_eq!(sub.selected_layer(), Some("low"));
    assert!(matches!(
        sub.recv().await.unwrap(),
        Some(MediaFrame::VideoConfig { .. })
    ));
    let pinned = auto.with_preferred_layer(Some("low".into()));
    let fixed = tx.subscribe(request(pinned.clone())).await.unwrap();
    publisher.send(high(config(1280))).await.unwrap();
    publisher.send(low(config(320))).await.unwrap();
    publisher.send(low(config(640))).await.unwrap();
    let changed = wait_low(2).await;
    assert_eq!(changed.selected_layer.as_deref(), Some("high"));
    let low_view = tx.describe_layer(&id, Some("low")).await.unwrap();
    assert_eq!(low_view.selected_layer.as_deref(), Some("low"));
    assert_eq!(
        low_view.video_config.unwrap().dimensions(),
        Some((640, 240))
    );
    assert_eq!(
        low_view.snapshot.video,
        changed.snapshot.for_layer(Some("low"))
    );
    // The automatic subscription follows high (first confirmation). Only the
    // subscription pinned to low saw a second revision of its selected track.
    sub.begin_validate(false, true).unwrap().await.unwrap();
    assert!(matches!(
        fixed.begin_validate(false, true).unwrap().await,
        Err(StreamCenterError::NegotiationStale)
    ));
    fixed.close().await.unwrap();
    assert!(matches!(
        tx.subscribe(request(pinned.clone())).await,
        Err(StreamCenterError::NegotiationStale)
    ));
    sub.close().await.unwrap();
    publisher.close().await.unwrap();
    let replacement = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    assert!(matches!(
        tx.subscribe(request(pinned)).await,
        Err(StreamCenterError::PublicationChanged)
    ));
    assert!(matches!(
        tx.subscribe(SubscribeRequest::same_publication(
            PlayProtocol::MoQ,
            desc.key(),
            Default::default()
        ))
        .await,
        Err(StreamCenterError::PublicationChanged)
    ));
    assert!(tx.describe(&id).await.unwrap().subscribers.is_empty());
    replacement.close().await.unwrap();
}
