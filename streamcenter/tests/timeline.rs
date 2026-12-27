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
    events::{PublishRequest, SubscribeRequest, Subscription},
    mix_queue::MixQueue,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{
    EndpointInfo, LayerId, LayerSelection, PlaybackOptions, StreamIdentifier, TrackRevision,
    TrackState,
};
use tokio::time::timeout;
use tokio_util::bytes::Bytes;

#[path = "timeline/media_events.rs"]
mod media_event_tests;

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
        StreamIdentifier::new("live".to_owned(), "timeline".to_owned()).unwrap(),
    )
}

#[test]
fn a_one_track_burst_releases_only_its_oldest_prefix_after_the_sync_window() {
    let now = Instant::now();
    let skew = Duration::from_millis(80);
    let idle = Duration::from_millis(500);
    for audio_only in [false, true] {
        let mut queue = MixQueue::new(100, 50)
            .with_av_sync_tolerance(skew)
            .with_drain_timeout(idle);
        for ms in [0, 150, 300] {
            queue
                .push(
                    if audio_only {
                        audio(ms)
                    } else {
                        video(ms, 320, ms == 0)
                    },
                    now,
                )
                .unwrap();
        }
        assert!(queue.drain_ready(now).is_empty());
        assert_eq!(queue.poll_timeout(), Some(now + skew));
        let ready = queue.drain_ready(now + skew);
        assert_eq!(
            ready
                .iter()
                .map(MediaFrame::get_decode_timestamp_ms)
                .collect::<Vec<_>>(),
            [0, 150]
        );
        assert_eq!(queue.poll_timeout(), Some(now + idle));
        assert_eq!(
            queue.drain_ready(now + idle)[0].get_decode_timestamp_ms(),
            300
        );
        assert!(queue.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn publication_observers_see_only_applied_tracks_and_never_follow_a_replacement() {
    let (center, id) = center();
    let arrival = center.publication_arrival(&id).unwrap();
    assert!(center.observe_publication(&id).await.unwrap().is_none());
    let publisher = center
        .publish(PublishRequest {
            endpoint: EndpointInfo::new(Some("source-session".into()), None),
            ..PublishRequest::new(PublishProtocol::RTMP, id.clone())
        })
        .await
        .unwrap();
    // No first poll of arrival until after the claim has been acknowledged.
    timeout(Duration::from_secs(1), arrival)
        .await
        .unwrap()
        .unwrap();
    let current = center.observe_publication(&id).await.unwrap().unwrap();
    assert_eq!(&current.key, publisher.key());
    assert!(current.is_published_by("source-session"));
    assert!(!current.is_published_by("unrelated"));
    assert!(!format!("{current:?}").contains("source-session"));
    assert!(current.lifetime.is_active());
    let observer = publisher.observe_tracks();
    assert_eq!(current.tracks.current(), observer.current());
    publisher.try_send(config(320)).unwrap();
    publisher.try_send(opus(ChannelLayout::Stereo)).unwrap();
    let headers = observer
        .wait_for(|t| t.codecs.audio.is_some())
        .await
        .unwrap();
    assert_eq!(headers.codecs.video, Some(VideoCodecCommon::VP8));
    assert_eq!((headers.video_key, headers.audio_sample), (None, None));

    for (width, revision) in [(320, 1), (640, 2)] {
        if revision > 1 {
            publisher.try_send(config(width)).unwrap();
            let changed = observer.wait_for(|t| t.video_key.is_none()).await.unwrap();
            assert_eq!(changed.audio_sample, Some(TrackRevision(2)));
        }
        publisher
            .try_send(video(revision * 1000, width as u16, true))
            .unwrap();
        let sample = observer.wait_for(|s| s.video_key.is_some());
        tokio::pin!(sample);
        // The keyframe is still buffered in the one-track mix queue.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(futures::poll!(&mut sample).is_pending());
        let applied = timeout(Duration::from_secs(1), sample)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(applied.video_key, Some(TrackRevision(revision)));
        assert_eq!(current.tracks.current(), Some(applied));
        if revision == 1 {
            publisher.try_send(audio(1020)).unwrap();
            let audio_ready = observer
                .wait_for(|s| s.audio_sample.is_some())
                .await
                .unwrap();
            assert_eq!(audio_ready.audio_sample, Some(TrackRevision(1)));
            // Repeating an identical config does not reset readiness.
            publisher.try_send(config(width)).unwrap();
            publisher.try_send(opus(ChannelLayout::Mono)).unwrap();
            let changed = observer
                .wait_for(|s| s.audio_sample.is_none())
                .await
                .unwrap();
            assert_eq!(changed.video_key, Some(TrackRevision(1)));
            publisher.try_send(audio(1040)).unwrap();
            observer
                .wait_for(|s| s.audio_sample == Some(TrackRevision(2)))
                .await
                .unwrap();
        }
    }
    let desc = center.describe(&id).await.unwrap();
    assert_eq!(desc.key(), *publisher.key());
    assert!(desc.video_config.is_some());
    assert_eq!(desc.subscriber_count, 0);
    publisher.close().await.unwrap();
    current.lifetime.released().await.unwrap();
    assert!(!current.lifetime.is_active());
    assert!(center.observe_publication(&id).await.unwrap().is_none());
    let replacement = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    replacement.send(opus(ChannelLayout::Stereo)).await.unwrap();
    let next = center.observe_publication(&id).await.unwrap().unwrap();
    assert_eq!(&next.key, replacement.key());
    assert!(!next.is_published_by("source-session"));
    assert!(!next.is_published_by(""));
    assert_ne!(next.key, current.key);
    assert!(
        timeout(
            Duration::from_secs(1),
            next.tracks.wait_for(|t| t.codecs.audio.is_some())
        )
        .await
        .unwrap()
        .is_some()
    );
    assert!(current.tracks.current().is_none());
    assert!(
        timeout(Duration::from_secs(1), observer.wait_for(|_| true))
            .await
            .unwrap()
            .is_none()
    );
    replacement.close().await.unwrap();
}

#[test]
fn audio_arriving_inside_the_sync_window_interleaves_with_the_video_burst() {
    let now = Instant::now();
    let skew = Duration::from_millis(80);
    let mut queue = MixQueue::new(100, 50)
        .with_av_sync_tolerance(skew)
        .with_drain_timeout(Duration::from_millis(500));
    for ms in [0, 150, 300] {
        queue.push(video(ms, 320, ms == 0), now).unwrap();
    }
    assert!(queue.drain_ready(now + skew / 2).is_empty());
    queue.push(audio(20), now + skew / 2).unwrap();
    let mut frames = queue.drain_ready(now + skew / 2);
    assert_eq!(frames.len(), 2);
    assert!(frames[0].is_video_key_frame() && frames[1].is_audio());
    assert_eq!(queue.poll_timeout(), Some(now + skew));
    frames.extend(queue.drain_ready(now + skew));
    assert_eq!(frames.len(), 3);
    frames.extend(queue.flush());
    assert_eq!(
        frames
            .iter()
            .map(MediaFrame::get_decode_timestamp_ms)
            .collect::<Vec<_>>(),
        [0, 20, 150, 300]
    );
    assert!(queue.poll_timeout().is_none());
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
async fn inband_audio_replay_starts_with_the_configuration_for_the_retained_samples() {
    use codec_common::audio::{Ac3Config, Mp3Config, MpegVersion};
    let ac3 = |rate| AudioConfig::Ac3(Ac3Config::try_new(0, 8, 0, 7, true, rate).unwrap());
    let mp3 = |channels| {
        AudioConfig::Mp3(Mp3Config::try_new(MpegVersion::Mpeg1, 48_000, channels).unwrap())
    };
    for (old, new) in [(ac3(10), ac3(12)), (mp3(2), mp3(1))] {
        let (tx, id) = center();
        let publisher = tx
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        let subscribe = || {
            SubscribeRequest::current(
                PlayProtocol::HTTPFLV,
                id.clone(),
                PlaybackOptions::new(Default::default(), 1usize.into(), Default::default())
                    .unwrap(),
            )
        };
        let mut live = tx.subscribe(subscribe()).await.unwrap();
        for (index, cfg) in [&old, &new, &new].into_iter().enumerate() {
            let format = cfg.audio_format().unwrap();
            let ts = (index as u64) * 32_000_000;
            publisher
                .send(MediaFrame::audio_config(ts, cfg.clone()).unwrap())
                .await
                .unwrap();
            publisher
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        cfg.into(),
                        FrameType::CodedFrames,
                        format.sample_rate,
                        format.sample_format,
                        format.channels,
                        ts,
                    ),
                    payload: Bytes::copy_from_slice(&[index as u8]),
                })
                .await
                .unwrap();
        }
        // Wait for delivery so the last sample has left the DTS mixing window.
        timeout(Duration::from_secs(2), async {
            while !matches!(live.recv().await.unwrap().unwrap(), MediaFrame::Audio { payload, .. } if payload[0] == 2) {}
        }).await.unwrap();
        let mut late = tx.subscribe(subscribe()).await.unwrap();
        assert_eq!(
            late.snapshot().audio,
            TrackState::Present {
                codec: (&new).into(),
                revision: TrackRevision(2)
            }
        );
        let mut audio =
            std::iter::from_fn(|| late.try_recv().unwrap()).filter(MediaFrame::is_audio);
        assert!(
            matches!(audio.next(), Some(MediaFrame::AudioConfig { config, .. }) if config.same_stream_config(&new))
        );
        for index in [1, 2] {
            assert!(
                matches!(audio.next(), Some(MediaFrame::Audio { payload, .. }) if payload[0] == index)
            );
        }
        assert!(matches!(
            late.try_recv(),
            Err(stream_center::events::TryRecvError::Empty)
        ));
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
            assert_eq!(tx.describe(&id).await.unwrap().subscriber_count, 1);
        }
        drop(reply);
        // A barrier allows either a dropped oneshot or a queued reply to release its receiver.
        let _ = tx.describe(&id).await.unwrap();
        assert!(tx.describe(&id).await.unwrap().subscriber_count == 0);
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
    assert!(published.subscriber_count == 0);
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
    assert!(tx.describe(&id).await.unwrap().subscriber_count == 0);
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
    assert!(tx.describe(&id).await.unwrap().subscriber_count == 0);
    replacement.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn ordered_overload_keeps_the_prefix_then_reports_one_error() {
    use media_core::delivery::{DeliveryError, DeliveryPolicy, QueueLimits};
    let (center, id) = center();
    let publisher = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let request = SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default())
        .with_delivery(DeliveryPolicy::Ordered {
            limits: QueueLimits::new(2, 1024 * 1024, Duration::from_secs(5)).unwrap(),
            stall_timeout: Duration::from_secs(5),
        });
    let mut slow = center.subscribe(request).await.unwrap();
    let mut fast = center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id,
            Default::default(),
        ))
        .await
        .unwrap();
    for i in 0..4 {
        publisher.send(audio(i)).await.unwrap();
    }
    publisher.close().await.unwrap();
    let mut batch = Vec::new();
    assert_eq!(slow.recv_many(&mut batch, 8).await.unwrap(), 2);
    assert_eq!(
        batch
            .iter()
            .map(MediaFrame::get_decode_timestamp_ms)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    assert!(matches!(
        slow.recv().await,
        Err(stream_center::errors::StreamCenterError::Delivery(
            DeliveryError::Overloaded
        ))
    ));
    assert!(slow.recv().await.unwrap().is_none());
    assert_eq!(fast.recv_many(&mut batch, 8).await.unwrap(), 4);
}

#[tokio::test(start_paused = true)]
async fn quiet_ordered_queue_expires_without_ingress() {
    use media_core::delivery::{DeliveryError, DeliveryPolicy, QueueLimits};
    let (center, id) = center();
    let publisher = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut slow = center
        .subscribe(
            SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default())
                .with_delivery(DeliveryPolicy::Ordered {
                    limits: QueueLimits::new(10, 1024 * 1024, Duration::from_secs(1)).unwrap(),
                    stall_timeout: Duration::from_secs(5),
                }),
        )
        .await
        .unwrap();
    publisher.send(opus(ChannelLayout::Stereo)).await.unwrap();
    timeout(Duration::from_secs(2), slow.lifetime().released())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(center.describe(&id).await.unwrap().subscriber_count, 0);
    assert!(slow.recv().await.unwrap().unwrap().is_sequence_header());
    assert!(matches!(
        slow.recv().await,
        Err(stream_center::errors::StreamCenterError::Delivery(
            DeliveryError::Overloaded
        ))
    ));
    publisher.close().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn replay_exceeds_live_capacity_and_recovery_revokes_the_unread_cursor() {
    use media_core::delivery::{DeliveryPolicy, QueueLimits};
    let (center, id) = center();
    let publisher = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut witness = center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    publisher.send(config(320)).await.unwrap();
    for i in 0..8 {
        publisher.send(video(i, 320, i == 0)).await.unwrap();
    }
    for _ in 0..8 {
        next_video(&mut witness).await;
    }
    let subscribe = || {
        SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default()).with_delivery(
            DeliveryPolicy::Live {
                limits: QueueLimits::new(4, 1024 * 1024, Duration::from_secs(5)).unwrap(),
                recovery_timeout: Duration::from_secs(3),
            },
        )
    };
    let mut slow = center.subscribe(subscribe()).await.unwrap();
    let mut fast = center.subscribe(subscribe()).await.unwrap();
    assert!(slow.len() > 4);
    for i in 0..8 {
        assert_eq!(next_video(&mut fast).await.get_decode_timestamp_ms(), i);
    }
    for i in 7..12 {
        publisher.send(video(i, 320, i == 10)).await.unwrap();
    }
    publisher.close().await.unwrap();
    let frame = next_video(&mut slow).await;
    assert!(frame.is_video_key_frame());
    assert_eq!(frame.get_decode_timestamp_ms(), 10);
    assert_eq!(next_video(&mut slow).await.get_decode_timestamp_ms(), 11);
    assert!(slow.recv().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn accepted_audio_subset_cannot_expire_waiting_for_a_rejected_video_track() {
    let (center, id) = center();
    let publisher = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut sub = center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    publisher.send(config(320)).await.unwrap();
    timeout(Duration::from_secs(1), async {
        while center.describe(&id).await.unwrap().video_config.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    sub.restrict_tracks(true, false);
    tokio::time::advance(Duration::from_secs(15)).await;
    publisher.send(audio(42)).await.unwrap();
    publisher.close().await.unwrap();
    let mut audio_count = 0;
    while let Some(frame) = sub.recv().await.unwrap() {
        assert!(!frame.is_video());
        audio_count += usize::from(frame.is_audio());
    }
    assert_eq!(audio_count, 1);
}

#[tokio::test(start_paused = true)]
async fn recovery_timeout_terminates_only_the_undecodable_subscriber() {
    let (center, id) = center();
    let publisher = center
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let mut sub = center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::RTMP,
            id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    publisher.send(config(320)).await.unwrap();
    while !sub.recv().await.unwrap().unwrap().is_sequence_header() {}
    let result = timeout(Duration::from_secs(10), sub.recv()).await.unwrap();
    assert!(matches!(
        result,
        Err(stream_center::errors::StreamCenterError::Delivery(
            media_core::delivery::DeliveryError::RecoveryTimeout
        ))
    ));
    assert!(sub.recv().await.unwrap().is_none());
    assert_eq!(center.describe(&id).await.unwrap().subscriber_count, 0);
    publisher.close().await.unwrap();
}

/// Run in a separate process for RSS measurements. The payload sizes and
/// timestamps exercise accounting and fan-out, not decoder quality.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local mixed-load measurement, run with --ignored --nocapture"]
async fn mixed_slow_and_fast_subscribers_remain_isolated() {
    use media_core::delivery::{DeliveryError, DeliveryPolicy, QueueLimits};
    const PAIRS: usize = 480;
    let mut center = StreamCenter::new();
    let tx = center.handle();
    let (shutdown, stop) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        center
            .run_until(async {
                let _ = stop.await;
            })
            .await
    });
    let id = StreamIdentifier::new("live".into(), "pressure".into()).unwrap();
    let other = StreamIdentifier::new("live".into(), "independent".into()).unwrap();
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
        .await
        .unwrap();
    let control = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, other.clone()))
        .await
        .unwrap();
    let request = || SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default());
    let mut ordered = tx
        .subscribe(request().with_delivery(DeliveryPolicy::Ordered {
            limits: QueueLimits::new(8, 1024 * 1024, Duration::from_secs(2)).unwrap(),
            stall_timeout: Duration::from_secs(2),
        }))
        .await
        .unwrap();
    let mut slow = Vec::new();
    for _ in 0..8 {
        slow.push(tx.subscribe(request()).await.unwrap());
    }
    let mut readers = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let mut sub = tx.subscribe(request()).await.unwrap();
        readers.spawn(async move {
            let mut latency = Vec::new();
            while let Some(frame) = sub.recv().await.unwrap() {
                if let Some(at) = frame.ingested_at() {
                    latency.push(at.elapsed().as_micros())
                }
            }
            assert_eq!(latency.len(), PAIRS * 2);
            latency
        });
    }
    let mut max_bytes = 0;
    let mut max_age = Duration::ZERO;
    let mut max_frames = 0;
    let mut controls = Vec::new();
    let mut bursts = Vec::new();
    let mut jitter = Vec::new();
    publisher.send(config(640)).await.unwrap();
    publisher.send(opus(ChannelLayout::Stereo)).await.unwrap();
    let mut interval = tokio::time::interval(Duration::from_millis(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let began = Instant::now();
    for i in 0..PAIRS {
        let scheduled = interval.tick().await;
        jitter.push(scheduled.elapsed().as_micros());
        let mut coded = video((i * 33) as u64, 640, i % 24 == 0);
        if let MediaFrame::Video { payload, .. } = &mut coded {
            *payload = VideoFrameUnit::Vp8 {
                frame: Bytes::from(vec![
                    (i % 251) as u8;
                    if i % 24 == 0 { 144 * 1024 } else { 96 * 1024 }
                ]),
            };
        }
        publisher.send(coded).await.unwrap();
        publisher.send(audio((i * 33) as u64)).await.unwrap();
        let at = Instant::now();
        let (active, independent) = tokio::join!(tx.describe(&id), tx.describe(&other));
        active.unwrap();
        independent.unwrap();
        controls.push(at.elapsed().as_micros());
        if i % 16 == 0 {
            let now = Instant::now();
            futures::future::try_join_all(
                (0..32).map(|n| tx.describe(if n % 2 == 0 { &id } else { &other })),
            )
            .await
            .unwrap();
            bursts.push(now.elapsed().as_micros());
        }
        for sub in &slow {
            let stats = sub.delivery_stats();
            max_age = max_age.max(stats.oldest_live_age.unwrap_or_default());
            max_frames = max_frames.max(stats.live_frames);
            max_bytes = max_bytes.max(stats.retained_bytes);
            assert!(stats.live_frames <= 180);
            assert!(stats.retained_bytes <= 8 * 1024 * 1024);
        }
    }
    publisher.close().await.unwrap();
    let mut latency = Vec::new();
    while let Some(read) = readers.join_next().await {
        latency.extend(read.unwrap());
    }
    let mut prefix = Vec::new();
    assert_eq!(ordered.recv_many(&mut prefix, 16).await.unwrap(), 8);
    assert!(matches!(
        ordered.recv().await,
        Err(stream_center::errors::StreamCenterError::Delivery(
            DeliveryError::Overloaded
        ))
    ));
    let mut resume = Duration::ZERO;
    let mut recoveries = 0;
    for sub in &mut slow {
        let stats = sub.delivery_stats();
        assert!(stats.recoveries > 0);
        recoveries += stats.recoveries;
        let at = Instant::now();
        let first = next_video(sub).await;
        assert!(first.is_video_key_frame());
        resume = resume.max(at.elapsed());
    }
    latency.sort_unstable();
    controls.sort_unstable();
    jitter.sort_unstable();
    println!(
        "duration_ms={} pairs={} viewers=4+8+1 samples={} fast_p99_us={} dual_describe_p99_us={} slow_peak_frames={} slow_peak_bytes={} slow_oldest_ms={} recoveries={} resume_to_keyframe_max_us={} ordered_prefix={} jitter_p99_us={} burst32_max_us={} control_bursts={}",
        began.elapsed().as_millis(),
        PAIRS,
        latency.len(),
        latency[latency.len() * 99 / 100],
        controls[controls.len() * 99 / 100],
        max_frames,
        max_bytes,
        max_age.as_millis(),
        recoveries,
        resume.as_micros(),
        prefix.len(),
        jitter[jitter.len() * 99 / 100],
        bursts.iter().max().unwrap(),
        bursts.len()
    );
    control.close().await.unwrap();
    shutdown.send(()).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn announced_video_without_a_frame_has_a_deadline_and_audio_cannot_request_video() {
    use stream_center::errors::StreamCenterError;
    let (center, id) = center();
    let mut request = PublishRequest::new(PublishProtocol::WebRTC, id.clone());
    request.track_ids.announced_video_codec = Some(VideoCodecCommon::VP8);
    let publisher = center.publish(request).await.unwrap();
    let subscribe = || {
        center.subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            Default::default(),
        ))
    };
    let mut video = subscribe().await.unwrap();
    let mut audio = subscribe().await.unwrap();
    audio.restrict_tracks(true, false);
    assert!(matches!(
        audio.request_keyframe(),
        Err(StreamCenterError::TrackUnavailable)
    ));
    assert!(matches!(
        video.try_control(
            stream_center::control::StreamControl::RequestLayerKeyFrame {
                layer_id: "missing".into()
            }
        ),
        Err(StreamCenterError::InvalidLayer(_))
    ));
    assert!(matches!(
        timeout(Duration::from_secs(9), video.recv()).await.unwrap(),
        Err(StreamCenterError::Delivery(
            media_core::delivery::DeliveryError::RecoveryTimeout
        ))
    ));
    assert_eq!(center.describe(&id).await.unwrap().subscriber_count, 1);
    publisher.close().await.unwrap();
}

#[tokio::test]
async fn rejected_layer_frames_do_not_count_as_missing_keyframes_or_flood_events() {
    let hub = observability::ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(hub.clone());
    let handle = center.handle();
    let stop = tokio_util::sync::CancellationToken::new();
    let shutdown = stop.clone();
    let worker = tokio::spawn(async move { center.run_until(shutdown.cancelled()).await });
    let id = StreamIdentifier::new("live".into(), "drops".into()).unwrap();
    let mut request = PublishRequest::new(PublishProtocol::WebRTC, id);
    request.track_ids.simulcast_rids = (0..32).map(|i| format!("rid{i}")).collect();
    let publisher = handle.publish(request).await.unwrap();

    // Both configuration and keyframes can be rejected, even at capacity.
    // A valid, already declared RID still accepts its first keyframe.
    for rid in ["PRIVATE RID", "PRIVATE_EXCESS"] {
        for frame in [config(320), video(0, 320, true), video(1, 320, true)] {
            publisher
                .send(frame.with_video_layer(Some(rid.into())))
                .await
                .unwrap();
        }
    }
    for ms in 2..=5 {
        publisher
            .send(video(ms, 320, ms == 5).with_video_layer(Some("rid0".into())))
            .await
            .unwrap();
    }
    publisher.close().await.unwrap();
    stop.cancel();
    worker.await.unwrap().unwrap();

    let snapshot = hub
        .get_node(Some("stream"), "live/drops", true)
        .unwrap()
        .snapshot;
    assert_eq!(snapshot["gop_and_sync"]["non_keyframe_drops"], 3);
    assert_eq!(snapshot["video_frames_total"], 1);
    let events = hub
        .read_events(&observability::EventQuery::default())
        .events;
    for kind in [
        "stream.invalid_layer_dropped",
        "stream.layer_limit_dropped",
        "stream.non_keyframe_dropped",
    ] {
        let counts: Vec<_> = events
            .iter()
            .filter(|event| event.kind == kind)
            .map(|event| {
                assert_eq!(event.level, observability::EventLevel::Warn);
                assert!(event.fields["sequence"].as_u64().unwrap() > 0);
                if kind == "stream.invalid_layer_dropped" {
                    assert_eq!(event.fields["rid_bytes"], 11);
                } else if kind == "stream.layer_limit_dropped" {
                    assert_eq!(event.fields["limit"], 32);
                }
                event.fields["dropped_total"].as_u64().unwrap()
            })
            .collect();
        assert_eq!(counts, [1, 2], "{kind}");
    }
    assert!(!format!("{events:?} {snapshot}").contains("PRIVATE"));
}

#[tokio::test]
async fn frames_with_invalid_layer_ids_are_not_recorded_into_describe_or_available_layers() {
    let (tx, id) = center();
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::WebRTC, id.clone()))
        .await
        .unwrap();

    for bad_rid in ["", ".", "..", "hi lo", "tab\trid", "ctrl\x07rid"] {
        publisher
            .send(config(640).with_video_layer(Some(bad_rid.into())))
            .await
            .unwrap();
        publisher
            .send(video(0, 640, true).with_video_layer(Some(bad_rid.into())))
            .await
            .unwrap();
    }

    for (rid, width) in [("high", 1280u16), ("low", 320u16)] {
        publisher
            .send(config(u32::from(width)).with_video_layer(Some(rid.into())))
            .await
            .unwrap();
        publisher
            .send(video(0, width, true).with_video_layer(Some(rid.into())))
            .await
            .unwrap();
    }

    let desc = timeout(Duration::from_secs(2), async {
        loop {
            let d = tx.describe(&id).await.unwrap();
            if d.snapshot.layers.contains_key("low") && d.snapshot.layers.contains_key("high") {
                break d;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert_eq!(desc.selected_layer.as_deref(), Some("high"));
    assert_eq!(desc.snapshot.layers.len(), 2);
    for bad_rid in ["", ".", "..", "hi lo", "tab\trid", "ctrl\x07rid"] {
        assert!(!desc.snapshot.layers.contains_key(bad_rid));
        assert!(tx.describe_layer(&id, Some(bad_rid)).await.is_err());
    }

    let sub = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::WebRTC,
            id.clone(),
            PlaybackOptions::default(),
        ))
        .await
        .unwrap();
    assert_eq!(sub.available_layers(), ["high", "low"]);
    let sel = sub.select_layer(Some("low".into())).await.unwrap();
    assert_eq!(
        sel.available_layers,
        vec!["high".to_owned(), "low".to_owned()]
    );
    sub.close().await.unwrap();
    publisher.close().await.unwrap();
}
