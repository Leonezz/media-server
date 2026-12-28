use super::*;
use crate::{events::SubscribeRequest, stream_source::PlayProtocol};

use crate::{
    control::StreamControl,
    events::{StreamTrackIds, Subscription},
    gop::MediaFrame,
    stream_source::PublishProtocol,
};
use codec_common::{audio::AudioConfig, video::VideoConfig};
use std::time::Duration;
use stream_types::EndpointInfo;

#[tokio::test]
async fn test_reverse_control_channel_and_throttling() {
    let hub = ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(hub.clone());
    let tx = center.handle();
    let handle = tokio::spawn(async move {
        let _ = center.run().await;
    });

    let stream_id = StreamIdentifier::new("live".to_string(), "test".to_string()).unwrap();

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

    assert_eq!(sub_res.selected_layer(), None);
    assert_eq!(sub_res.initial_target_layer(), None);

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

    assert_eq!(
        pub_res.recv_control().await,
        Some(StreamControl::RequestKeyFrame)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(25), pub_res.recv_control())
            .await
            .is_err()
    );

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

fn vvc_aps_update() -> Vec<MediaFrame> {
    vvc_suffix_frames(false)
}

fn vvc_suffix_frames(cross_gop: bool) -> Vec<MediaFrame> {
    use codec_vvc::{VvcAccessUnit, VvcAnnexB, VvcNalUnit, VvcNaluHeader, VvcNaluType};
    use wire_codec::WireDecode;

    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../analyzer/inputs/tests/vtm.vvc"
    )))
    .unwrap();
    let nals = |range: std::ops::Range<usize>| {
        stream.units()[range]
            .iter()
            .map(|n| n.nal.clone())
            .collect::<Vec<_>>()
    };
    let mut idr = nals(0..7);
    let mut lmcs = idr[3].payload().to_vec();
    let mut trail = nals(7..10);
    if cross_gop {
        // Store LMCS id 1 for use after an intervening IDR that uses id 0.
        assert_eq!(lmcs[0], 0x20);
        lmcs[0] = 0x21;
        let mut slice = trail[1].payload().to_vec();
        slice[2] |= 0x80;
        trail[1] = VvcNalUnit::try_new(trail[1].header(), slice.into()).unwrap();
    }
    idr.push(
        VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::SuffixApsNut), lmcs.into()).unwrap(),
    );
    let first = VvcAccessUnit::try_new(None, idr).unwrap();
    let after = first.config_after_picture().unwrap();
    let second = VvcAccessUnit::try_new(Some(after.clone()), trail).unwrap();
    assert_ne!(first.config(), second.config());
    assert!(first.is_random_access() && !second.is_random_access());
    let mut units = vec![first];
    if cross_gop {
        let idr = VvcAccessUnit::try_new(Some(after), nals(0..7)).unwrap();
        assert!(idr.can_start_stream());
        assert_eq!(second.required_suffix_aps().count(), 1);
        units.push(idr);
    }
    units.push(second);
    let mut frames = Vec::new();
    let mut previous = None;
    for (index, unit) in units.into_iter().enumerate() {
        let time = index as u64 * 40;
        if previous.as_ref() != Some(unit.config()) {
            previous = Some(unit.config().clone());
            frames.push(MediaFrame::VideoConfig {
                timestamp_nano: time * 1_000_000,
                config: Box::new(VideoConfig::from(unit.config().clone())),
                layer_id: None,
            });
        }
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VVC,
                if unit.can_start_stream() {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(time),
            ),
            payload: VideoFrameUnit::Vvc {
                unit: Box::new(unit),
            },
        });
    }
    frames
}

#[tokio::test(start_paused = true)]
async fn vvc_aps_update_preserves_ordered_live_and_late_subscriber_pictures() {
    verify_vvc_aps_update(None).await;
}

#[tokio::test(start_paused = true)]
async fn vvc_aps_update_replays_each_configuration_on_the_selected_rid() {
    verify_vvc_aps_update(Some("h")).await;
}

async fn verify_vvc_aps_update(rid: Option<&str>) {
    use media_core::delivery::DeliveryPolicy;
    async fn expect_video(sub: &mut Subscription, expected: &[MediaFrame]) {
        for want in expected {
            let got = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let frame = sub.recv().await.unwrap().unwrap();
                    if frame.is_video() {
                        break frame;
                    }
                }
            })
            .await
            .expect("missing VVC configuration or picture");
            match (want, got) {
                (
                    MediaFrame::VideoConfig { config: a, .. },
                    MediaFrame::VideoConfig { config: b, .. },
                ) => {
                    assert!(a.same_decoder_config(&b));
                }
                (
                    MediaFrame::Video {
                        payload: VideoFrameUnit::Vvc { unit: a },
                        ..
                    },
                    MediaFrame::Video {
                        payload: VideoFrameUnit::Vvc { unit: b },
                        ..
                    },
                ) => assert_eq!(a, &b),
                _ => panic!("configuration and picture are out of order"),
            }
        }
    }
    let mut center = StreamCenter::new();
    let tx = center.handle();
    let handle = tokio::spawn(async move { center.run().await });
    let id = StreamIdentifier::new("live".to_owned(), "vvc-aps".to_owned()).unwrap();
    let mut request = PublishRequest::new(PublishProtocol::RTSP, id.clone());
    let mut options = stream_types::PlaybackOptions::default();
    if let Some(rid) = rid {
        request.track_ids.simulcast_rids = vec![rid.into(), "l".into()];
        options = stream_types::PlaybackOptions::new(
            Default::default(),
            Default::default(),
            stream_types::LayerSelection::Fixed(stream_types::LayerId::new(rid.into()).unwrap()),
        )
        .unwrap();
    }
    let publisher = tx.publish(request).await.unwrap();
    let subscribe = |delivery| {
        tx.subscribe(
            SubscribeRequest::current(PlayProtocol::RTSP, id.clone(), options.clone())
                .with_delivery(delivery),
        )
    };
    let mut ordered = subscribe(DeliveryPolicy::ordered()).await.unwrap();
    let mut live = subscribe(DeliveryPolicy::live()).await.unwrap();
    let expected: Vec<_> = vvc_aps_update()
        .into_iter()
        .map(|frame| frame.with_video_layer(rid.map(str::to_owned)))
        .collect();
    for frame in &expected[..3] {
        publisher.send(frame.clone()).await.unwrap();
    }
    expect_video(&mut ordered, &expected[..3]).await;
    expect_video(&mut live, &expected[..3]).await;
    // A subscriber may join after the APS update but before its first picture.
    let mut midway = subscribe(DeliveryPolicy::live()).await.unwrap();
    assert_eq!(midway.selected_layer(), rid);
    expect_video(&mut midway, &expected[..3]).await;
    publisher.send(expected[3].clone()).await.unwrap();
    for sub in [&mut ordered, &mut live, &mut midway] {
        expect_video(sub, &expected[3..]).await;
    }
    let mut late = subscribe(DeliveryPolicy::live()).await.unwrap();
    expect_video(&mut late, &expected).await;
    publisher.close().await.unwrap();
    handle.abort();
}

#[test]
fn vvc_recovery_rechecks_suffixes_after_discarding_an_earlier_gop() {
    use media_core::delivery::{LiveBacklog, Offer, QueueLimits};
    let now = std::time::Instant::now();
    let mut backlog = LiveBacklog::new(
        QueueLimits::new(3, 8 * 1024 * 1024, Duration::from_secs(5)).unwrap(),
        Duration::from_secs(3),
        true,
    )
    .unwrap();
    let frames = vvc_suffix_frames(true);
    for frame in &frames[..3] {
        assert_eq!(backlog.offer(frame.clone(), now).unwrap(), Offer::Accepted);
    }
    assert_eq!(
        backlog.offer(frames[3].clone(), now).unwrap(),
        Offer::Recovered
    );
    assert_eq!(
        backlog.offer(frames[4].clone(), now).unwrap(),
        Offer::WaitingForKeyframe
    );
    assert!(backlog.pop_front().is_none());
    assert!(backlog.waiting_for_keyframe());
    assert_eq!(
        backlog.offer(frames[3].clone(), now).unwrap(),
        Offer::Recovered
    );
    assert!(backlog.pop_front().unwrap().is_sequence_header());
    assert!(backlog.pop_front().unwrap().is_video_key_frame());
}

#[tokio::test(start_paused = true)]
async fn vvc_late_join_rejects_a_gop_missing_a_required_suffix() {
    use media_core::delivery::{DeliveryError, DeliveryPolicy};
    use stream_types::{PlaybackOptions, ReplayPolicy};
    async fn picture(sub: &mut Subscription) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(sub.recv().await.unwrap().unwrap(), MediaFrame::Video { .. }) {}
        })
        .await
        .unwrap();
    }
    let mut center = StreamCenter::new();
    let tx = center.handle();
    let handle = tokio::spawn(async move { center.run().await });
    let id = StreamIdentifier::new("live".to_owned(), "suffix".to_owned()).unwrap();
    let publisher = tx
        .publish(PublishRequest::new(PublishProtocol::RTSP, id.clone()))
        .await
        .unwrap();
    let subscribe = |count, delivery| {
        tx.subscribe(
            SubscribeRequest::current(
                PlayProtocol::RTSP,
                id.clone(),
                PlaybackOptions::new(
                    Default::default(),
                    ReplayPolicy::LatestGops(count),
                    Default::default(),
                )
                .unwrap(),
            )
            .with_delivery(delivery),
        )
    };
    let mut witness = subscribe(1.try_into().unwrap(), DeliveryPolicy::ordered())
        .await
        .unwrap();
    let frames = vvc_suffix_frames(true);
    for frame in &frames[..4] {
        publisher.send(frame.clone()).await.unwrap();
    }
    picture(&mut witness).await;
    picture(&mut witness).await;
    let mut live = subscribe(1.try_into().unwrap(), DeliveryPolicy::live())
        .await
        .unwrap();
    let mut ordered = subscribe(1.try_into().unwrap(), DeliveryPolicy::ordered())
        .await
        .unwrap();
    // The IDR itself is usable. The missing suffix is first referenced later.
    picture(&mut live).await;
    picture(&mut ordered).await;
    publisher.send(frames[4].clone()).await.unwrap();
    picture(&mut witness).await;
    assert!(matches!(
        ordered.recv().await,
        Err(StreamCenterError::Delivery(
            DeliveryError::MissingVideoDependency
        ))
    ));
    assert!(live.is_empty());
    for delivery in [DeliveryPolicy::live(), DeliveryPolicy::ordered()] {
        let mut full = subscribe(2.try_into().unwrap(), delivery).await.unwrap();
        let mut pictures = 0;
        while !full.is_empty() {
            if matches!(
                full.recv().await.unwrap().unwrap(),
                MediaFrame::Video { .. }
            ) {
                pictures += 1;
            }
        }
        assert_eq!(pictures, 3);
    }
    assert!(matches!(
        subscribe(1.try_into().unwrap(), DeliveryPolicy::ordered()).await,
        Err(StreamCenterError::Delivery(
            DeliveryError::MissingVideoDependency
        ))
    ));
    let mut short = subscribe(1.try_into().unwrap(), DeliveryPolicy::live())
        .await
        .unwrap();
    while !short.is_empty() {
        assert!(!matches!(
            short.recv().await.unwrap().unwrap(),
            MediaFrame::Video { .. }
        ));
    }
    let mut recovery = frames[3].clone();
    recovery.set_decode_timestamp_ms(120);
    recovery.set_presentation_timestamp_ms(120);
    publisher.send(recovery).await.unwrap();
    picture(&mut witness).await;
    // A gap in the penultimate GOP cannot hide the last valid IDR.
    let mut recovered = subscribe(2.try_into().unwrap(), DeliveryPolicy::live())
        .await
        .unwrap();
    picture(&mut recovered).await;
    assert!(recovered.is_empty());
    assert!(matches!(
        subscribe(2.try_into().unwrap(), DeliveryPolicy::ordered()).await,
        Err(StreamCenterError::Delivery(
            DeliveryError::MissingVideoDependency
        ))
    ));
    publisher.close().await.unwrap();
    handle.abort();
}

#[test]
fn vvc_ordered_delivery_releases_the_actual_queued_allocation() {
    use crate::delivery::{MediaBudget, MediaPools, ReplayCursor, channel};
    use media_core::delivery::{DeliveryPolicy, VideoDependencies};
    let now = std::time::Instant::now();
    let budget = MediaBudget::new(MediaPools::new(1024 * 1024).delivery);
    let (tx, mut rx) = channel(
        DeliveryPolicy::ordered(),
        true,
        true,
        ReplayCursor::default(),
        &budget,
        now,
    )
    .unwrap();
    let frames = vvc_suffix_frames(true);
    let mut history = VideoDependencies::default();
    for (i, frame) in frames.iter().enumerate() {
        history.advance(frame).unwrap();
        tx.offer(i as u64 + 1, &[frame], now).unwrap();
        let retained = rx.stats().retained_bytes;
        let received = rx.pop().unwrap();
        assert_eq!(
            retained,
            received.retained_bytes() + history.retained_bytes()
        );
        assert_eq!(rx.stats().retained_bytes, history.retained_bytes());
    }
    rx.restrict_tracks(true, false);
    assert_eq!(rx.stats().retained_bytes, 0);
}

#[test]
fn vvc_replay_budget_counts_suffix_history_before_replacing_a_header() {
    use media_core::delivery::{DeliveryError, LiveBacklog, QueueLimits, VideoDependencies};
    let now = std::time::Instant::now();
    let frames = vvc_suffix_frames(true);
    let (header, key, update) = (&frames[0], &frames[1], &frames[2]);
    let mut history = VideoDependencies::default();
    history.advance(key).unwrap();
    let used = header.retained_bytes() + history.retained_bytes();
    let limit = used.max(update.retained_bytes());
    assert!(update.retained_bytes() + history.retained_bytes() > limit);
    let mut queue = LiveBacklog::new(
        QueueLimits::new(3, limit, Duration::from_secs(5)).unwrap(),
        Duration::from_secs(3),
        true,
    )
    .unwrap();
    queue.seed(header.clone(), now).unwrap();
    queue.seed(key.clone(), now).unwrap();
    assert_eq!(queue.retained_bytes(), used);
    assert_eq!(
        queue.seed(update.clone(), now),
        Err(DeliveryError::FrameTooLarge)
    );
    assert_eq!(queue.retained_bytes(), used);
    assert!(!queue.waiting_for_keyframe());
}

#[test]
fn vvc_oversize_recovery_batch_keeps_the_previous_picture_and_history() {
    use media_core::delivery::{DeliveryError, LiveBacklog, QueueLimits, VideoDependencies};
    let now = std::time::Instant::now();
    let frames = vvc_suffix_frames(true);
    let mut history = VideoDependencies::default();
    history.advance(&frames[1]).unwrap();
    let retained = frames[0].retained_bytes() + history.retained_bytes();
    let used = retained + frames[1].retained_bytes();
    let metadata = MediaFrame::Metadata {
        timestamp_nano: 0,
        metadata: Box::default(),
    };
    let mut queue = LiveBacklog::new(
        QueueLimits::new(
            3,
            used + metadata.retained_bytes() - 1,
            Duration::from_secs(5),
        )
        .unwrap(),
        Duration::from_secs(3),
        true,
    )
    .unwrap();
    // Move these exact allocations into the queue. Cloning a Vec can
    // shrink its capacity and change the retained-byte boundary.
    for frame in frames.into_iter().take(2) {
        queue.offer(frame, now).unwrap();
    }
    assert_eq!(queue.retained_bytes(), used);
    assert_eq!(
        queue.offer(metadata, now),
        Err(DeliveryError::FrameTooLarge)
    );
    assert_eq!(queue.retained_bytes(), used);
    assert!(queue.pop_front().unwrap().is_sequence_header());
    assert!(queue.pop_front().unwrap().is_video_key_frame());
    assert!(queue.pop_front().is_none());
    assert_eq!(queue.retained_bytes(), retained);
}

#[test]
fn vvc_aps_update_never_recovers_an_old_idr_with_a_new_header() {
    use media_core::delivery::{LiveBacklog, Offer, QueueLimits};
    let now = std::time::Instant::now();
    let mut backlog = LiveBacklog::new(
        QueueLimits::new(3, 8 * 1024 * 1024, Duration::from_secs(5)).unwrap(),
        Duration::from_secs(3),
        true,
    )
    .unwrap();
    let frames = vvc_aps_update();
    for frame in &frames[..3] {
        assert_eq!(backlog.offer(frame.clone(), now).unwrap(), Offer::Accepted);
    }
    assert!(!backlog.waiting_for_keyframe());
    assert_eq!(
        backlog.offer(frames[3].clone(), now).unwrap(),
        Offer::WaitingForKeyframe
    );
    assert!(backlog.pop_front().is_none());
    assert!(backlog.waiting_for_keyframe());
}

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

#[test]
fn cmaf_ingest_measures_video_progress_across_batched_gops() {
    use observability::Introspectable;

    use crate::obs::{StreamNode, StreamSourceObs};

    let node = std::sync::Arc::new(StreamNode::new(
        "live".into(),
        "gops".into(),
        Default::default(),
    ));
    let mut source = StreamSourceObs::new(
        node.clone(),
        "live/gops".into(),
        PublishProtocol::CmafIngest,
        EndpointInfo::default(),
    );
    let start = observability::clock::process_epoch() + Duration::from_secs(1);
    source.on_frame_arrived(&make_aframe(0), start);
    assert!(node.inspect(start).ingest_stall.is_none());
    source.on_frame_arrived(&make_vconfig(0, "main"), start);
    assert!(node.inspect(start).ingest_stall.is_none());
    for batch in 0..4 {
        let now = start + Duration::from_secs(batch);
        for i in 0..25 {
            source.on_frame_arrived(&make_vframe(batch * 1000 + i * 40, i == 0, "main"), now);
            if batch == 0 && i == 0 {
                assert!(node.inspect(now).ingest_stall.is_none());
            }
        }
        let healthy = node
            .inspect(now + Duration::from_millis(950))
            .ingest_stall
            .unwrap();
        assert_eq!(healthy.current_freeze_ms, 0);
        assert_eq!(healthy.stall_count, 0);
    }
    let paused = start + Duration::from_secs(5);
    source.on_frame_arrived(&make_aframe(5000), paused);
    let mut end = make_vframe(5000, false, "main");
    if let MediaFrame::Video { frame_info, .. } = &mut end {
        frame_info.frame_type = FrameType::SequenceEnd;
    }
    source.on_frame_arrived(&end, paused);
    let snapshot = node.inspect(paused);
    assert_eq!(snapshot.video_frames_total, 100);
    let report = snapshot.ingest_stall.unwrap();
    assert_eq!(report.stall_count, 1);
    assert_eq!(report.current_freeze_ms, 1040);
}

fn make_aframe(ts_ms: u64) -> MediaFrame {
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE]),
    }
}

#[tokio::test]
async fn test_simulcast_multi_layer_gop_and_keyframe_gated_switch() {
    let mut center = StreamCenter::new();
    let tx = center.handle();
    let handle = tokio::spawn(async move {
        let _ = center.run().await;
    });

    let stream_id = StreamIdentifier::new("live".to_string(), "sim".to_string()).unwrap();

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
    assert_eq!(sub_auto.selected_layer(), Some("h"));
    assert_eq!(sub_auto.initial_target_layer(), None);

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
    assert_eq!(sub_low.initial_target_layer(), Some("l"));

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
    // The subscription's registration snapshot cannot follow live requests.
    assert_eq!(sub_auto.selected_layer(), Some("h"));
    assert_eq!(sub_auto.initial_target_layer(), None);

    handle.abort();
}

fn source_id(name: &str) -> StreamIdentifier {
    StreamIdentifier::new("live".into(), name.into()).unwrap()
}

fn local_publish(center: &mut StreamCenter, id: &StreamIdentifier) -> Publication {
    let (tx, mut rx) = oneshot::channel();
    center.process_publish_event(
        PublishRequest::new(PublishProtocol::RTMP, id.clone()),
        Default::default(),
        tx,
    );
    rx.try_recv().unwrap().unwrap()
}

#[tokio::test]
async fn stream_errors_and_start_event_only_expose_the_publication_id() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let mut center = StreamCenter::new();
    let id = source_id("PRIVATE");
    let publisher = local_publish(&mut center, &id);
    for error in [
        StreamCenterError::DuplicateStream(id.clone()),
        StreamCenterError::StreamNotFound(id),
        StreamCenterError::InvalidLayer("PRIVATE".into()),
    ] {
        assert!(!format!("{error} {error:?}").contains("PRIVATE"));
    }
    center.shutdown().await.unwrap();
    let output = logs.contents();
    assert!(output.contains(&publisher.id().to_string()), "{output}");
    assert!(!output.contains("PRIVATE"));
}

#[test]
fn mix_queue_reports_the_exhausted_budget_and_preserves_the_prefix() {
    use crate::mix_queue::MixQueue;

    let now = std::time::Instant::now();
    let mut queue = MixQueue::new(1, 1);
    let frame = make_vframe(1, true, "PRIVATE");
    let retained = frame.retained_bytes();
    queue.push(frame.clone(), now).unwrap();
    let err = queue.push(frame.clone(), now).unwrap_err();
    assert_eq!(err.reason().code(), "stream.mix_frames");
    assert!(
        matches!(err, StreamCenterError::MixQueueFull { frames: 1, frame_limit: 1, bytes, incoming, .. } if bytes == retained && incoming == retained)
    );
    assert_eq!(queue.flush().len(), 1);

    let mut queue = MixQueue::new(4, 1);
    let mut big = frame;
    if let MediaFrame::Video { payload, .. } = &mut big {
        *payload = VideoFrameUnit::Vp8 {
            frame: Bytes::from(vec![0; 16 * 1024 * 1024]),
        };
    }
    let retained = big.retained_bytes();
    queue.push(big.clone(), now).unwrap();
    let err = queue.push(big, now).unwrap_err();
    assert_eq!(err.reason().code(), "stream.mix_bytes");
    assert!(
        matches!(err, StreamCenterError::MixQueueFull { frames: 1, frame_limit: 4, bytes, incoming, byte_limit, .. } if bytes == retained && incoming == retained && byte_limit == 32 * 1024 * 1024)
    );
    assert_eq!(queue.flush().len(), 1);
}

#[test]
fn delivery_causes_have_distinct_stable_reasons() {
    use media_core::delivery::DeliveryError::*;
    for (cause, code) in [
        (FrameTooLarge, "stream.frame_too_large"),
        (Overloaded, "stream.overloaded"),
        (RecoveryTimeout, "stream.recovery_timeout"),
        (MissingVideoDependency, "stream.missing_video_dependency"),
    ] {
        let err = StreamCenterError::from(cause);
        assert_eq!(err.reason().code(), code);
        assert_eq!(yams_diagnostics::find_source(&err), Some(&cause));
    }
}

fn local_subscribe(
    center: &mut StreamCenter,
    id: &StreamIdentifier,
) -> oneshot::Receiver<StreamCenterResult<Subscription>> {
    let (result_sender, rx) = oneshot::channel();
    center.route(
        StreamCenterEvent::Subscribe {
            request: SubscribeRequest::current(
                PlayProtocol::WebRTC,
                id.clone(),
                Default::default(),
            ),
            result_sender,
        },
        acquire(&Arc::new(Semaphore::new(1))).unwrap(),
    );
    rx
}
fn local_describe(
    center: &mut StreamCenter,
    id: &StreamIdentifier,
) -> oneshot::Receiver<
    StreamCenterResult<(
        crate::events::StreamDescription,
        tokio::sync::OwnedSemaphorePermit,
    )>,
> {
    let (result_sender, rx) = oneshot::channel();
    center.route(
        StreamCenterEvent::Describe {
            stream_id: id.clone(),
            preferred_layer: None,
            result_sender,
        },
        acquire(&Arc::new(Semaphore::new(1))).unwrap(),
    );
    rx
}

#[tokio::test(start_paused = true)]
async fn only_full_cleanup_queues_report_the_aborted_generation() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::ERROR)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let id = source_id("PRIVATE");

    for queue in ["registry", "source"] {
        for cleanup in ["stop", "unsubscribe"] {
            let mut center = StreamCenter::new();
            let publisher = local_publish(&mut center, &id);
            let publication_id = publisher.id();
            let task_id = center.streams[&id].task_id;
            let sub = if cleanup == "unsubscribe" {
                Some(local_subscribe(&mut center, &id).await.unwrap().unwrap())
            } else {
                None
            };
            let subscribe_id = sub.as_ref().map(Subscription::id);

            // Bypass the ordinary quotas to occupy even the reserved cleanup slots.
            let registry = match center.event_sender.as_ref() {
                Dispatch::Registry { tx, .. } => tx.clone(),
                #[cfg(feature = "test-support")]
                Dispatch::Proxy(_) => unreachable!(),
            };
            let source = center.streams[&id].signal_sender.clone();
            let _registry_slots = (queue == "registry")
                .then(|| registry.try_reserve_many(registry.max_capacity()).unwrap());
            let _source_slots = (queue == "source")
                .then(|| source.try_reserve_many(source.max_capacity()).unwrap());
            if let Some(sub) = sub {
                drop(sub);
            } else {
                let mut close = Box::pin(publisher.close());
                assert!(futures::poll!(&mut close).is_pending());
            }
            if queue == "source" {
                let cleanup = center.event_receiver.try_recv().unwrap();
                center.process_event(cleanup);
            }
            let joined =
                tokio::time::timeout(Duration::from_secs(1), center.sources.join_next_with_id())
                    .await
                    .unwrap()
                    .unwrap();
            assert!(matches!(&joined, Err(e) if e.id() == task_id && e.is_cancelled()));
            let error = center.finish_source(joined, false).unwrap_err();
            assert_eq!(error.reason().code(), "task.cancelled");
            let output = logs.contents();
            let line = output.lines().next_back().unwrap();
            assert!(
                line.contains(r#"code="stream.cleanup_queue_full""#),
                "{line}"
            );
            assert!(line.contains(r#"operation="stream.cleanup""#), "{line}");
            assert!(line.contains(&format!(r#"queue="{queue}""#)), "{line}");
            assert!(line.contains(&format!(r#"cleanup="{cleanup}""#)), "{line}");
            assert!(
                line.contains(&format!("publication_id={publication_id}")),
                "{line}"
            );
            assert!(line.contains(&format!("task_id={task_id}")), "{line}");
            if let Some(subscribe_id) = subscribe_id {
                assert!(
                    line.contains(&format!("subscribe_id={subscribe_id}")),
                    "{line}"
                );
            } else {
                assert!(!line.contains("subscribe_id="), "{line}");
            }
        }
    }

    // A closed receiver is an expected shutdown race at either handoff.
    let mut center = StreamCenter::new();
    let _publisher = local_publish(&mut center, &id);
    let first = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    let second = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    drop(first);
    let cleanup = center.event_receiver.try_recv().unwrap();
    center.event_receiver.close();
    drop(second);
    let (closed, receiver) = mpsc::channel(1);
    drop(receiver);
    let source = std::mem::replace(
        &mut center.streams.get_mut(&id).unwrap().signal_sender,
        closed,
    );
    center.process_event(cleanup);
    center.streams.get_mut(&id).unwrap().signal_sender = source;
    center.shutdown().await.unwrap();
    let output = logs.contents();
    assert_eq!(output.lines().count(), 4, "{output}");
    assert!(!output.contains("PRIVATE"));
}

#[tokio::test]
async fn minimum_mailboxes_preserve_cleanup_fifo_and_other_publications() {
    for close in [false, true] {
        let mut center = StreamCenter::with_limits(
            ObservabilityHub::noop(),
            CenterLimits {
                center_requests: 1,
                source_requests: 1,
                subscriptions: 2,
                subscriptions_per_source: 2,
                publications: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let slow = source_id("stalled");
        let fast = source_id("other");
        let publisher = local_publish(&mut center, &slow);
        let _other = local_publish(&mut center, &fast);
        let a = local_subscribe(&mut center, &slow).await.unwrap().unwrap();
        let b = local_subscribe(&mut center, &slow).await.unwrap().unwrap();
        let ids = [a.id(), b.id()];
        let (blocked_tx, mut blocked) = mpsc::channel(4);
        let source = std::mem::replace(
            &mut center.streams.get_mut(&slow).unwrap().signal_sender,
            blocked_tx,
        );
        let tx = center.handle();
        let mut first = Box::pin(tx.describe(&slow));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(matches!(
            tx.describe(&fast).await,
            Err(StreamCenterError::Busy)
        ));
        drop(a);
        drop(b);
        let mut closing = Box::pin(publisher.close());
        if close {
            assert!(futures::poll!(&mut closing).is_pending());
        }
        while let Ok(event) = center.event_receiver.try_recv() {
            center.process_event(event);
        }
        assert!(local_describe(&mut center, &fast).await.unwrap().is_ok());
        let result = local_describe(&mut center, &slow).await.unwrap();
        if close {
            assert!(matches!(result, Err(StreamCenterError::StreamNotFound(id)) if id == slow));
        } else {
            assert!(matches!(result, Err(StreamCenterError::Busy)));
        }
        let describe = blocked.try_recv().unwrap();
        assert!(matches!(describe, SourceCommand::Describe { .. }));
        source.try_send(describe).unwrap();
        assert_eq!(first.await.unwrap().subscriber_count, 2);
        assert!(matches!(
            local_subscribe(&mut center, &fast).await.unwrap(),
            Err(StreamCenterError::Busy)
        ));
        let next = (!close).then(|| local_describe(&mut center, &slow));
        for expected in ids {
            let signal = blocked.try_recv().unwrap();
            assert!(matches!(&signal,SourceCommand::Unsubscribe{id,..} if *id==expected));
            source.try_send(signal).unwrap();
        }
        let last = blocked.try_recv().unwrap();
        assert!(match &last {
            SourceCommand::Stop { .. } => close,
            SourceCommand::Describe { .. } => !close,
            _ => false,
        });
        source.try_send(last).unwrap();
        center.streams.get_mut(&slow).unwrap().signal_sender = source;
        if let Some(next) = next {
            assert_eq!(next.await.unwrap().unwrap().0.subscriber_count, 0);
        }
        center.shutdown().await.unwrap();
        closing.await.unwrap();
        assert_eq!(center.subscriptions.available_permits(), 2);
        assert_eq!(center.publications.available_permits(), 2);
    }
}

#[tokio::test]
async fn stale_shutdown_cannot_close_a_reused_name() {
    let mut center = StreamCenter::new();
    let id = source_id("reused");
    let publisher = local_publish(&mut center, &id);
    let sub = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    let old = publisher.key().clone();
    let task = center.streams[&id].task_id;
    let released = publisher.lifetime();
    let mut close = Box::pin(publisher.close());
    assert!(futures::poll!(&mut close).is_pending());
    let stop = center.event_receiver.try_recv().unwrap();
    center.process_event(stop);
    assert!(!released.is_active());
    let validation = sub.begin_validate(false, true).unwrap();
    let event = center.event_receiver.try_recv().unwrap();
    center.process_event(event);
    assert!(matches!(validation.await, Err(StreamCenterError::StreamNotFound(name)) if name == id));
    let (tx, rx) = oneshot::channel();
    center.process_publish_event(
        PublishRequest::new(PublishProtocol::RTMP, id.clone()),
        Default::default(),
        tx,
    );
    assert!(matches!(
        rx.await.unwrap(),
        Err(StreamCenterError::DuplicateStream(_))
    ));
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    close.await.unwrap();
    let selection = sub.begin_select_layer(None).unwrap();
    let event = center.event_receiver.try_recv().unwrap();
    center.process_event(event);
    assert!(matches!(selection.await, Err(StreamCenterError::StreamNotFound(name)) if name == id));
    let b = local_publish(&mut center, &id);
    assert_ne!(old.id, b.id());
    let stale = sub.begin_validate(false, true).unwrap();
    let event = center.event_receiver.try_recv().unwrap();
    center.process_event(event);
    assert!(matches!(
        stale.await,
        Err(StreamCenterError::PublicationChanged)
    ));
    center.finish_source(Ok((task, Ok(()))), false).unwrap();
    released.released().await.unwrap();
    assert_eq!(center.streams[&id].publication_id, b.id());
    assert!(!b.is_closed());
    center.shutdown().await.unwrap();
    b.close().await.unwrap();
}

#[tokio::test]
async fn publication_cancellation_before_delivery_and_after_reply_releases_the_name() {
    let id = source_id("cancel");
    let mut center = StreamCenter::new();
    let (tx, rx) = oneshot::channel();
    drop(rx);
    center.process_publish_event(
        PublishRequest::new(PublishProtocol::RTMP, id.clone()),
        Default::default(),
        tx,
    );
    assert!(center.streams.is_empty());
    let (tx, rx) = oneshot::channel();
    center.process_publish_event(
        PublishRequest::new(PublishProtocol::RTMP, id.clone()),
        Default::default(),
        tx,
    );
    assert!(center.streams.contains_key(&id));
    drop(rx);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    assert!(center.streams.is_empty());
    let publisher = local_publish(&mut center, &id);
    let mut close = Box::pin(publisher.close());
    assert!(futures::poll!(&mut close).is_pending());
    let event = center.event_receiver.try_recv().unwrap();
    center.process_event(event);
    drop(close);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    let _replacement = local_publish(&mut center, &id);
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_reports_one_terminal_event_even_with_an_overflowing_consumer() {
    use media_event_dispatch::Dispatch;
    use media_events::{EventKind, MediaEvent};
    let mut events = Dispatch::new();
    let (slow, _blocked) = mpsc::channel(1);
    let (fast, mut inbox) = mpsc::channel(4);
    let loss = events.register([EventKind::Publication], slow);
    let healthy = events.register([EventKind::Publication], fast);
    let mut center = StreamCenter::new().with_media_events(events.into_reporter());
    let publication = local_publish(&mut center, &source_id("draining"));
    let key = publication.key().clone();
    center.shutdown().await.unwrap();
    assert!(
        matches!(&*inbox.try_recv().unwrap(), MediaEvent::Published { key: k, .. } if *k == key)
    );
    assert_eq!(
        *inbox.try_recv().unwrap(),
        MediaEvent::Closing {
            catalog_revision: StateRevision(2),
            key: key.clone()
        }
    );
    assert_eq!(
        *inbox.try_recv().unwrap(),
        MediaEvent::Unpublished {
            catalog_revision: StateRevision(3),
            key,
            reason: PublicationEnd::Shutdown
        }
    );
    assert!(inbox.is_empty());
    assert_eq!(loss.pending(), 2);
    assert_eq!(healthy.pending(), 0);
}

#[tokio::test]
async fn registry_drop_does_not_confirm_publication_release() {
    let mut center = StreamCenter::new();
    let publisher = local_publish(&mut center, &source_id("disconnected"));
    drop(center);
    assert!(matches!(
        publisher.close().await,
        Err(StreamCenterError::Closed)
    ));
}

#[tokio::test]
async fn aborted_source_reports_a_single_error_before_eof_and_releases_the_name() {
    let id = source_id("aborted");
    let mut dispatch = media_event_dispatch::Dispatch::new();
    let (tx, mut events) = mpsc::channel(8);
    let loss = dispatch.register([media_events::EventKind::Publication], tx);
    let mut center = StreamCenter::new().with_media_events(dispatch.into_reporter());
    let publisher = local_publish(&mut center, &id);
    assert!(
        matches!(&*events.try_recv().unwrap(), media_events::MediaEvent::Published { key, .. } if key == publisher.key())
    );
    let rx = local_subscribe(&mut center, &id);
    let mut sub = rx.await.unwrap().unwrap();
    let mut polling = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    center.sources.abort_all();
    let joined = center.sources.join_next_with_id().await.unwrap();
    assert!(joined.is_err());
    let err = center.finish_source(joined, false).unwrap_err();
    assert!(matches!(err, StreamCenterError::SourceTask(_)));
    assert_eq!(
        *events.try_recv().unwrap(),
        media_events::MediaEvent::Unpublished {
            catalog_revision: StateRevision(2),
            key: publisher.key().clone(),
            reason: PublicationEnd::SourceFailed,
        }
    );
    assert!(events.is_empty());
    assert_eq!(loss.pending(), 0);
    assert_eq!(err.reason().code(), "task.cancelled");
    assert!(
        yams_diagnostics::find_source::<JoinError>(&err)
            .unwrap()
            .is_cancelled()
    );
    assert!(publisher.is_closed());
    assert!(matches!(
        sub.recv().await,
        Err(StreamCenterError::SourceFailed)
    ));
    assert!(sub.recv().await.unwrap().is_none());
    assert!(sub.try_recv().unwrap().is_none());
    let error = polling.try_recv().unwrap_err();
    assert_eq!(
        yams_diagnostics::Diagnostic::diagnostic(&error)
            .unwrap()
            .code(),
        "stream.source_failed"
    );
    assert!(matches!(
        yams_diagnostics::find_source::<StreamCenterError>(&error),
        Some(StreamCenterError::SourceFailed)
    ));
    assert!(polling.try_recv().unwrap().is_none());
    drop(polling);
    let b = local_publish(&mut center, &id);
    assert!(matches!(
        publisher.close().await,
        Err(StreamCenterError::SourceFailed)
    ));
    assert!(matches!(
        sub.close().await,
        Err(StreamCenterError::SourceFailed)
    ));
    assert!(center.event_receiver.is_empty());
    assert_eq!(center.streams[&id].publication_id, b.id());
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn subscription_close_transfers_cleanup_once_even_when_cancelled() {
    let mut center = StreamCenter::new();
    let id = source_id("quiet");
    let _publisher = local_publish(&mut center, &id);
    let rx = local_subscribe(&mut center, &id);
    let sub = rx.await.unwrap().unwrap();
    let mut close = Box::pin(sub.close());
    assert!(futures::poll!(&mut close).is_pending());
    drop(close);
    let event = center.event_receiver.try_recv().unwrap();
    center.process_event(event);
    let rx = local_describe(&mut center, &id);
    assert!(rx.await.unwrap().unwrap().0.subscribers.is_empty());
    assert!(center.event_receiver.is_empty());
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_simulcast_layers_never_become_discoverable() {
    let mut center = StreamCenter::new();
    let id = source_id("invalid-rid");
    for rid in [".", ".."] {
        let mut request = PublishRequest::new(PublishProtocol::WebRTC, id.clone());
        request.track_ids.simulcast_rids = vec!["low".into(), rid.into()];
        let (tx, rx) = oneshot::channel();
        center.process_publish_event(request, Default::default(), tx);
        assert!(matches!(rx.await.unwrap(), Err(StreamCenterError::InvalidLayer(bad)) if bad==rid));
        assert!(!center.streams.contains_key(&id));
    }
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_registration_does_not_request_a_keyframe_or_register() {
    let mut center = StreamCenter::new();
    let id = source_id("cancel-before-registration");
    let (tx, rx) = oneshot::channel();
    let mut request = PublishRequest::new(PublishProtocol::WebRTC, id.clone());
    request.track_ids.simulcast_rids = vec!["high".into()];
    center.process_publish_event(request, Default::default(), tx);
    let mut publisher = rx.await.unwrap().unwrap();

    let (blocked_tx, mut blocked) = mpsc::channel(4);
    let source = std::mem::replace(
        &mut center.streams.get_mut(&id).unwrap().signal_sender,
        blocked_tx,
    );
    let rx = local_subscribe(&mut center, &id);
    let mut signal = blocked.recv().await.unwrap();
    drop(rx);
    let SourceCommand::Subscribe { pending, .. } = &mut signal else {
        unreachable!()
    };
    pending.responder.closed().await;

    // Deliver the cancelled subscribe before its queued cleanup. Describe is
    // a barrier on the same FIFO, so any registration or PLI is observable.
    source.send(signal).await.unwrap();
    let (responder, info) = oneshot::channel();
    source
        .send(SourceCommand::Describe {
            _permit: CommandQuota {
                _slot: acquire(&center.streams[&id].ordinary).unwrap(),
                bytes: acquire(&Arc::new(Semaphore::new(1))).unwrap(),
            },
            preferred_layer: None,
            responder,
        })
        .await
        .unwrap();
    assert!(info.await.unwrap().unwrap().0.subscribers.is_empty());
    assert!(matches!(
        publisher.control.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    center.streams.get_mut(&id).unwrap().signal_sender = source;
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_preexisting_ingress_permits() {
    for commit in [true, false] {
        let mut center = StreamCenter::new();
        let id = source_id("permit");
        let publisher = local_publish(&mut center, &id);
        let mut sub = local_subscribe(&mut center, &id).await.unwrap().unwrap();
        let frame = make_vframe(17, true, "low").with_video_layer(None);
        let permit = publisher.reserve(&frame).await.unwrap();
        let lifetime = publisher.lifetime();
        let mut shutdown = Box::pin(center.shutdown());
        assert!(futures::poll!(&mut shutdown).is_pending());
        while !publisher.is_closed() {
            tokio::task::yield_now().await;
        }
        assert!(!lifetime.is_active());
        assert!(futures::poll!(&mut shutdown).is_pending());
        if commit {
            permit.send(frame).unwrap()
        } else {
            drop(permit)
        }
        shutdown.await.unwrap();
        lifetime.released().await.unwrap();
        assert_eq!(sub.recv().await.unwrap().is_some(), commit);
        assert!(sub.recv().await.unwrap().is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_preserves_the_first_source_failure_and_logs_only_the_secondary_timeout() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let mut center = StreamCenter::new();
    center
        .sources
        .spawn(async { Err(media_core::delivery::DeliveryError::RecoveryTimeout.into()) });
    center.sources.spawn(std::future::pending());
    let error = center.shutdown().await.unwrap_err();
    assert!(matches!(error, StreamCenterError::Source(_)));
    assert_eq!(error.reason().code(), "stream.recovery_timeout");
    assert_eq!(
        yams_diagnostics::find_source::<media_core::delivery::DeliveryError>(&error),
        Some(&media_core::delivery::DeliveryError::RecoveryTimeout)
    );
    let output = logs.contents();
    assert_eq!(
        output
            .lines()
            .filter(|s| s.contains("stream.drain_timeout"))
            .count(),
        1,
        "{output}"
    );
    assert!(!output.contains("task.cancelled"));
    assert!(!output.contains("stream.recovery_timeout"));
    assert!(center.sources.is_empty());
}

#[tokio::test]
async fn source_panic_survives_shutdown_without_exporting_the_payload() {
    let mut center = StreamCenter::new();
    center.sources.spawn(async { panic!("PRIVATE") });
    let error = center.shutdown().await.unwrap_err();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "task.panicked");
    assert!(
        yams_diagnostics::find_source::<JoinError>(&error)
            .unwrap()
            .is_panic()
    );
    assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
    assert!(center.sources.is_empty());
}

#[tokio::test(start_paused = true)]
async fn shutdown_deadline_aborts_only_the_incomplete_drain() {
    let mut center = StreamCenter::with_limits(
        ObservabilityHub::noop(),
        CenterLimits {
            shutdown_timeout: Duration::from_secs(1),
            ..Default::default()
        },
    )
    .unwrap();
    let stalled = local_publish(&mut center, &source_id("stalled"));
    let other = local_publish(&mut center, &source_id("other"));
    let frame = make_vframe(17, true, "low");
    let permit = stalled.reserve(&frame).await.unwrap();
    let err = center.shutdown().await.unwrap_err();
    assert!(matches!(err, StreamCenterError::DrainTimeout(_)));
    assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&err).is_some());
    let report = yams_diagnostics::DiagnosticReport::capture(&err);
    assert_eq!(report.code(), "stream.drain_timeout");
    assert!(report.to_string().contains("remaining=1"));
    assert!(matches!(
        stalled.lifetime().released().await,
        Err(StreamCenterError::SourceFailed)
    ));
    other.lifetime().released().await.unwrap();
    drop(permit);
    assert!(center.streams.is_empty());
}

#[tokio::test]
async fn publication_rejects_oversize_before_waiting_and_preserves_the_frame() {
    use crate::events::{PublishError, ReserveError};
    let mut center = StreamCenter::new();
    let publisher = local_publish(&mut center, &source_id("oversize"));
    let mut frame = make_vframe(1, true, "low");
    if let MediaFrame::Video { payload, .. } = &mut frame {
        *payload = VideoFrameUnit::Vp8 {
            frame: Bytes::from(vec![0; 16 * 1024 * 1024]),
        };
    }
    assert!(matches!(
        publisher.reserve(&frame).await,
        Err(ReserveError::FrameTooLarge)
    ));
    let rejected = publisher.try_send(frame).unwrap_err();
    assert_eq!(format!("{rejected:?}"), "frame exceeds publication budget");
    let PublishError::FrameTooLarge(frame) = rejected else {
        panic!("missing frame-too-large error")
    };
    assert_eq!(frame.payload_bytes_len(), 16 * 1024 * 1024);
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn command_and_unread_description_budgets_are_independent_of_cleanup() {
    let limits = CenterLimits {
        command_bytes: 4 * 1024,
        reply_bytes: 72 * 1024,
        ..Default::default()
    };
    let mut center = StreamCenter::with_limits(ObservabilityHub::noop(), limits).unwrap();
    let id = source_id("reply-budget");
    let publisher = local_publish(&mut center, &id);
    let subscriber = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    let tx = center.handle();
    let mut first = Box::pin(tx.describe(&id));
    assert!(futures::poll!(&mut first).is_pending());
    assert!(matches!(
        tx.describe(&id).await,
        Err(StreamCenterError::Busy)
    ));
    let queued = center.event_receiver.try_recv().unwrap();
    center.process_event(queued);
    // This second command is a FIFO barrier. The first reply now sits unread
    // in the oneshot and the command has returned its admission permit.
    assert!(matches!(
        local_describe(&mut center, &id).await.unwrap(),
        Err(StreamCenterError::Busy)
    ));
    assert_eq!(center.reply_bytes.available_permits(), 4 * 1024);
    let mut second = Box::pin(tx.describe(&id));
    assert!(futures::poll!(&mut second).is_pending());
    drop(subscriber);
    drop(first);
    while let Ok(command) = center.event_receiver.try_recv() {
        center.process_event(command);
    }
    assert_eq!(second.await.unwrap().subscriber_count, 1);
    assert_eq!(
        local_describe(&mut center, &id)
            .await
            .unwrap()
            .unwrap()
            .0
            .subscriber_count,
        0
    );
    assert_eq!(center.reply_bytes.available_permits(), limits.reply_bytes);
    drop(publisher);
    center.shutdown().await.unwrap();
}

fn make_single_vconfig(ts_ms: u64) -> MediaFrame {
    MediaFrame::VideoConfig {
        timestamp_nano: ts_ms * 1_000_000,
        config: Box::new(VideoConfig::from(H264VideoConfig {
            sps: None,
            pps: None,
            sps_ext: None,
            avc_decoder_configuration_record: None,
        })),
        layer_id: None,
    }
}

fn make_single_vframe(ts_ms: u64, is_key: bool) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_ms(ts_ms),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: Vec::new(),
        },
    }
}

#[tokio::test(start_paused = true)]
async fn slow_subscriber_eviction_and_normal_disconnect_emit_distinct_events() {
    use media_core::delivery::{DeliveryPolicy, QueueLimits};
    use observability::EventQuery;

    let hub = ObservabilityHub::with_defaults();
    let mut center = StreamCenter::with_observability(hub.clone());
    let tx = center.handle();
    let task = tokio::spawn(async move { center.run().await.unwrap() });
    let stream_id = StreamIdentifier::new("live".to_owned(), "eviction".to_owned()).unwrap();
    let publisher = tx
        .publish(PublishRequest::new(
            PublishProtocol::RTMP,
            stream_id.clone(),
        ))
        .await
        .unwrap();

    let events_for = |kind: &str, sub_id: stream_types::SubscriptionId| {
        let id = sub_id.to_string();
        hub.read_events(&EventQuery::default())
            .events
            .into_iter()
            .filter(|e| e.kind == kind && e.fields["subscribe_id"] == id.as_str())
            .collect::<Vec<_>>()
    };

    // Case 1: ordered send overload emits subscriber_kicked(overloaded), never subscriber_left.
    let overloaded_sub = tx
        .subscribe(
            SubscribeRequest {
                endpoint: EndpointInfo::new(Some("overloaded-sub".into()), None),
                ..SubscribeRequest::current(
                    PlayProtocol::HTTPFLV,
                    stream_id.clone(),
                    Default::default(),
                )
            }
            .with_delivery(DeliveryPolicy::Ordered {
                limits: QueueLimits::new(2, 1024 * 1024, Duration::from_secs(5)).unwrap(),
                stall_timeout: Duration::from_secs(5),
            }),
        )
        .await
        .unwrap();
    let overloaded_id = overloaded_sub.id();
    publisher.send(make_single_vconfig(0)).await.unwrap();
    publisher.send(make_single_vframe(0, true)).await.unwrap();
    for ts in [40, 80, 120, 160] {
        publisher.send(make_single_vframe(ts, false)).await.unwrap();
    }
    publisher.send(make_aframe(1000)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), overloaded_sub.lifetime().released())
        .await
        .unwrap()
        .unwrap();
    let kicked = events_for("stream.subscriber_kicked", overloaded_id);
    assert_eq!(kicked.len(), 1, "{kicked:?}");
    assert_eq!(kicked[0].fields["reason"], "overloaded");
    assert_eq!(kicked[0].fields["protocol"], "httpflv");
    assert_eq!(kicked[0].fields["session_id"], "overloaded-sub");
    drop(overloaded_sub);
    tx.describe(&stream_id).await.unwrap();
    assert!(events_for("stream.subscriber_left", overloaded_id).is_empty());

    // Case 2: ordered age expiry on timer emits subscriber_kicked(overloaded), never subscriber_left.
    let expired_sub = tx
        .subscribe(
            SubscribeRequest::current(PlayProtocol::HTTPFLV, stream_id.clone(), Default::default())
                .with_delivery(DeliveryPolicy::Ordered {
                    limits: QueueLimits::new(8, 1024 * 1024, Duration::from_millis(50)).unwrap(),
                    stall_timeout: Duration::from_millis(50),
                }),
        )
        .await
        .unwrap();
    let expired_id = expired_sub.id();
    publisher.send(make_single_vconfig(200)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), expired_sub.lifetime().released())
        .await
        .unwrap()
        .unwrap();
    let kicked = events_for("stream.subscriber_kicked", expired_id);
    assert_eq!(kicked.len(), 1, "{kicked:?}");
    assert_eq!(kicked[0].fields["reason"], "overloaded");
    drop(expired_sub);
    tx.describe(&stream_id).await.unwrap();
    assert!(events_for("stream.subscriber_left", expired_id).is_empty());

    // Case 3: live recovery timeout on timer emits subscriber_kicked(recovery_timeout), never subscriber_left.
    let recovery_sub = tx
        .subscribe(
            SubscribeRequest::current(PlayProtocol::HTTPFLV, stream_id.clone(), Default::default())
                .with_delivery(DeliveryPolicy::Live {
                    limits: QueueLimits::new(2, 1024 * 1024, Duration::from_secs(5)).unwrap(),
                    recovery_timeout: Duration::from_millis(50),
                }),
        )
        .await
        .unwrap();
    let recovery_id = recovery_sub.id();
    publisher.send(make_single_vconfig(300)).await.unwrap();
    publisher.send(make_single_vframe(300, true)).await.unwrap();
    publisher
        .send(make_single_vframe(340, false))
        .await
        .unwrap();
    publisher.send(make_aframe(2000)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), recovery_sub.lifetime().released())
        .await
        .unwrap()
        .unwrap();
    let kicked = events_for("stream.subscriber_kicked", recovery_id);
    assert_eq!(kicked.len(), 1, "{kicked:?}");
    assert_eq!(kicked[0].fields["reason"], "recovery_timeout");
    drop(recovery_sub);
    tx.describe(&stream_id).await.unwrap();
    assert!(events_for("stream.subscriber_left", recovery_id).is_empty());

    // Case 4: normal disconnect racing with incoming frames emits subscriber_left once and zero kicks.
    let normal_sub = tx
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            stream_id.clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    let normal_id = normal_sub.id();
    let normal_lifetime = normal_sub.lifetime();
    drop(normal_sub);
    publisher.send(make_single_vconfig(400)).await.unwrap();
    publisher.send(make_single_vframe(400, true)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), normal_lifetime.released())
        .await
        .unwrap()
        .unwrap();
    tx.describe(&stream_id).await.unwrap();
    assert_eq!(events_for("stream.subscriber_left", normal_id).len(), 1);
    assert!(events_for("stream.subscriber_kicked", normal_id).is_empty());

    publisher.close().await.unwrap();
    task.abort();
}

#[tokio::test]
async fn observing_one_generation_never_claims_source_or_cleanup_capacity() {
    let mut center = StreamCenter::with_limits(
        ObservabilityHub::noop(),
        CenterLimits {
            center_requests: 1,
            source_requests: 1,
            subscriptions: 1,
            subscriptions_per_source: 1,
            publications: 1,
            outstanding_replies: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let id = source_id("observe");
    let handle = center.handle();
    let arrival = handle.publication_arrival(&id).unwrap();
    let mut lookup = std::pin::pin!(handle.observe_publication(&id));
    assert!(futures::poll!(&mut lookup).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    // The missing reply is still in flight. Publication must wake an
    // already armed listener even before the first poll of that listener.
    let publisher = local_publish(&mut center, &id);
    assert!(lookup.await.unwrap().is_none());
    tokio::time::timeout(Duration::from_secs(1), arrival)
        .await
        .unwrap()
        .unwrap();

    // Source commands cannot reserve any more slots. A registry lookup
    // still completes, but it occupies its ordinary bounded reply slot.
    let held = acquire(&center.streams[&id].ordinary).unwrap();
    let mut lookup = std::pin::pin!(handle.observe_publication(&id));
    assert!(futures::poll!(&mut lookup).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert!(matches!(
        handle.observe_publication(&id).await,
        Err(StreamCenterError::Busy)
    ));
    let observation = lookup.await.unwrap().unwrap();
    assert_eq!(&observation.key, publisher.key());
    assert!(!format!("{observation:?}").contains(id.stream_name()));
    assert!(observation.lifetime.is_active());
    assert_eq!(center.subscriptions.available_permits(), 1);
    assert_eq!(center.streams[&id].subscriptions.available_permits(), 1);
    drop(held);

    // The ordinary slot is full. Close still takes its prepaid slot and
    // makes the generation inactive before the registry handles Stop.
    let mut lookup = std::pin::pin!(handle.observe_publication(&id));
    assert!(futures::poll!(&mut lookup).is_pending());
    let mut closing = std::pin::pin!(publisher.close());
    assert!(futures::poll!(&mut closing).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert_eq!(center.streams[&id].phase, PublicationPhase::Active);
    assert!(lookup.await.unwrap().is_none());
    assert!(!observation.lifetime.is_active());
    let stop = center.event_receiver.try_recv().unwrap();
    center.process_event(stop);
    assert_eq!(center.streams[&id].phase, PublicationPhase::Closing);
    assert!(
        process_read(&mut center, handle.observe_publication(&id))
            .await
            .unwrap()
            .is_none()
    );
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    assert_eq!(center.publications.available_permits(), 1);
    closing.await.unwrap();
    observation.lifetime.released().await.unwrap();

    // Keep the observer alive across name reuse. Even an unjoined EOF
    // must not expose a stale registry entry as a new discovery result.
    let replacement = local_publish(&mut center, &id);
    assert_ne!(replacement.key(), &observation.key);
    assert!(observation.tracks.current().is_none());
    drop(replacement);
    let joined = center.sources.join_next_with_id().await.unwrap();
    assert!(
        process_read(&mut center, handle.observe_publication(&id))
            .await
            .unwrap()
            .is_none()
    );
    center.finish_source(joined, false).unwrap();
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn selector_snapshots_charge_only_matched_active_rows_and_never_truncate() {
    use std::collections::HashSet;

    let limits = CenterLimits {
        source_requests: 1,
        subscriptions: 1,
        // Two command reply envelopes and two observation rows.
        reply_bytes: 2
            * (4096
                + size_of::<crate::events::PublicationObservation>()
                + 2 * stream_types::MAX_STREAM_SEGMENT_BYTES),
        ..Default::default()
    };
    let mut center = StreamCenter::with_limits(ObservabilityHub::noop(), limits).unwrap();
    let handle = center.handle();
    let id = source_id("cam");
    let exact = PublicationSelector::Exact(id.clone());
    let app = PublicationSelector::App("live".into());
    let all = PublicationSelector::All;
    let camera = local_publish(&mut center, &id);
    let sibling = local_publish(&mut center, &source_id("camera"));
    let other = local_publish(
        &mut center,
        &StreamIdentifier::new("live2".into(), "cam".into()).unwrap(),
    );
    let _full_source = acquire(&center.streams[&id].ordinary).unwrap();
    let observed = process_read(&mut center, handle.observe_publications(&exact, 1))
        .await
        .unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(&observed[0].key, camera.key());
    let observed = process_read(&mut center, handle.observe_publications(&app, 2))
        .await
        .unwrap();
    assert_eq!(
        observed.iter().map(|row| &row.key).collect::<HashSet<_>>(),
        HashSet::from([camera.key(), sibling.key()])
    );
    assert_eq!(center.subscriptions.available_permits(), 1);

    let mut unread = Box::pin(handle.observe_publications(&app, 2));
    assert!(futures::poll!(&mut unread).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert_eq!(center.reply_bytes.available_permits(), 4096);
    // Count failures precede any attempt to reserve bytes for returned rows.
    for (selector, limit) in [(&exact, 0), (&app, 1), (&all, 2)] {
        assert!(matches!(
            process_read(&mut center, handle.observe_publications(selector, limit)).await,
            Err(StreamCenterError::ObservationLimitExceeded)
        ));
    }
    assert!(matches!(
        process_read(&mut center, handle.observe_publications(&exact, 1)).await,
        Err(StreamCenterError::Busy)
    ));
    drop(unread);
    assert_eq!(center.reply_bytes.available_permits(), limits.reply_bytes);
    let observed = process_read(&mut center, handle.observe_publications(&all, usize::MAX))
        .await
        .unwrap();
    assert_eq!(observed.len(), 3);
    assert!(observed.iter().any(|row| &row.key == other.key()));
    assert_eq!(center.reply_bytes.available_permits(), limits.reply_bytes);
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn selector_changes_withdraw_once_on_stop_or_eof_and_keep_arrivals_separate() {
    use futures::FutureExt;

    let mut center = StreamCenter::new();
    let handle = center.handle();
    let id = source_id("cam");
    let selectors = [
        PublicationSelector::All,
        PublicationSelector::App(id.app().into()),
        PublicationSelector::Exact(id.clone()),
    ];
    let listeners = selectors
        .each_ref()
        .map(|s| handle.publication_changes(s).unwrap());
    let arm = || listeners.each_ref().map(PublicationListener::notified);
    let additions = arm();
    let mut missing = Box::pin(handle.observe_publications(&selectors[0], 0));
    assert!(futures::poll!(&mut missing).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    // The set changes after the read but before either reply or waiter is polled.
    let first = local_publish(&mut center, &id);
    assert!(missing.await.unwrap().is_empty());
    for addition in additions {
        addition.now_or_never().unwrap().unwrap();
    }
    let original = first.key().clone();
    let mut arrival = Box::pin(handle.publication_arrival(&id).unwrap());
    let removals = arm();
    let mut reading = Box::pin(handle.observe_publications(&selectors[1], 0));
    assert!(futures::poll!(&mut reading).is_pending());
    let mut close = Box::pin(first.close());
    assert!(futures::poll!(&mut close).is_pending());
    let read = center.event_receiver.try_recv().unwrap();
    center.process_event(read);
    assert_eq!(center.streams[&id].phase, PublicationPhase::Active);
    assert!(reading.await.unwrap().is_empty());
    let stop = center.event_receiver.try_recv().unwrap();
    center.process_event(stop);
    assert_eq!(center.streams[&id].phase, PublicationPhase::Closing);
    for removal in removals {
        removal.now_or_never().unwrap().unwrap();
    }
    let mut replacements = arm().map(Box::pin);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    close.await.unwrap();
    for replacement in &mut replacements {
        assert!(futures::poll!(replacement).is_pending());
    }
    assert!(futures::poll!(&mut arrival).is_pending());
    let replacement = local_publish(&mut center, &id);
    assert_ne!(replacement.key(), &original);
    arrival.now_or_never().unwrap().unwrap();
    for wake in replacements {
        wake.now_or_never().unwrap().unwrap();
    }

    let removals = arm();
    drop(replacement);
    let joined = center.sources.join_next_with_id().await.unwrap();
    // A closed source must already be absent even before the registry joins it.
    assert!(
        process_read(&mut center, handle.observe_publications(&selectors[2], 0))
            .await
            .unwrap()
            .is_empty()
    );
    center.finish_source(joined, false).unwrap();
    for removal in removals {
        removal.now_or_never().unwrap().unwrap();
    }
    let pending = arm();
    center.shutdown().await.unwrap();
    for wake in pending {
        assert!(matches!(wake.await, Err(StreamCenterError::Closed)));
    }
}

#[tokio::test]
async fn selector_retarget_shares_quota_preserves_failed_moves_and_only_wakes_matches() {
    use futures::FutureExt;

    let mut center = StreamCenter::with_limits(
        ObservabilityHub::noop(),
        CenterLimits {
            subscriptions: 2,
            subscriptions_per_source: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let handle = center.handle();
    let id = source_id("cam");
    let exact = PublicationSelector::Exact(id.clone());
    let app = PublicationSelector::App(id.app().into());
    let mut by_name = handle.publication_listener(&id).unwrap();
    assert!(matches!(
        handle.publication_changes(&exact),
        Err(StreamCenterError::Busy)
    ));
    let mut by_app = handle.publication_changes(&app).unwrap();
    assert!(matches!(
        handle.publication_changes(&PublicationSelector::All),
        Err(StreamCenterError::Busy)
    ));
    by_name.retarget_selector(&exact).unwrap();
    let mut name_wake = Box::pin(by_name.notified());
    let mut app_wake = Box::pin(by_app.notified());
    assert!(matches!(
        by_app.retarget_selector(&exact),
        Err(StreamCenterError::Busy)
    ));
    for invalid in [
        PublicationSelector::App("live/extra".into()),
        PublicationSelector::App("é".repeat(stream_types::MAX_STREAM_SEGMENT_BYTES / 2 + 1)),
        PublicationSelector::Exact(source_id(
            &"x".repeat(stream_types::MAX_STREAM_SEGMENT_BYTES + 1),
        )),
    ] {
        assert!(matches!(
            by_app.retarget_selector(&invalid),
            Err(StreamCenterError::RequestTooLarge)
        ));
        assert!(matches!(
            handle.publication_changes(&invalid),
            Err(StreamCenterError::RequestTooLarge)
        ));
        assert!(matches!(
            handle.observe_publications(&invalid, 1).await,
            Err(StreamCenterError::RequestTooLarge)
        ));
    }
    assert!(center.event_receiver.is_empty());
    let _other = local_publish(
        &mut center,
        &StreamIdentifier::new("live2".into(), "cam".into()).unwrap(),
    );
    assert!(futures::poll!(&mut app_wake).is_pending());
    let _sibling = local_publish(&mut center, &source_id("camera"));
    app_wake.now_or_never().unwrap().unwrap();
    assert!(futures::poll!(&mut name_wake).is_pending());
    by_app.retarget_selector(&PublicationSelector::All).unwrap();
    let all_wake = by_app.notified();
    let first = local_publish(&mut center, &id);
    all_wake.now_or_never().unwrap().unwrap();
    name_wake.now_or_never().unwrap().unwrap();
    let withdrawn = by_name.notified();
    drop(first);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    withdrawn.now_or_never().unwrap().unwrap();

    let stale = by_name.notified();
    drop(by_name);
    let _again = handle.publication_listener(&id).unwrap();
    assert!(matches!(stale.await, Err(StreamCenterError::Closed)));
    let mut pending = Box::pin(handle.observe_publications(&app, 1));
    assert!(futures::poll!(&mut pending).is_pending());
    center.shutdown().await.unwrap();
    assert!(matches!(pending.await, Err(StreamCenterError::Closed)));
}

#[tokio::test]
async fn observation_uses_bounded_registry_admission_and_shutdown_rejects_unread_work() {
    let mut center = StreamCenter::with_limits(
        ObservabilityHub::noop(),
        CenterLimits {
            center_requests: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let handle = center.handle();
    assert!(matches!(
        handle
            .observe_publication(&source_id(&"x".repeat(1025)))
            .await,
        Err(StreamCenterError::RequestTooLarge)
    ));
    let id = source_id("observation-quota");
    let mut cancelled = Box::pin(handle.observe_publication(&id));
    assert!(futures::poll!(&mut cancelled).is_pending());
    drop(cancelled);
    assert!(matches!(
        handle.observe_publication(&id).await,
        Err(StreamCenterError::Busy)
    ));
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    let mut pending = std::pin::pin!(handle.observe_publication(&id));
    assert!(futures::poll!(&mut pending).is_pending());
    center.shutdown().await.unwrap();
    assert!(matches!(pending.await, Err(StreamCenterError::Closed)));
    assert!(matches!(
        handle.observe_publication(&id).await,
        Err(StreamCenterError::Closed)
    ));
}

#[tokio::test]
async fn wait_for_current_rechecks_a_publish_racing_the_missing_reply() {
    let mut center = StreamCenter::new();
    let tx = center.handle();
    let id = StreamIdentifier::new("live".into(), "race".into()).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut waiter = Box::pin(tx.subscribe_when_published(
        SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default()),
        &cancel,
    ));
    assert!(futures::poll!(&mut waiter).is_pending());
    let missing = center.event_receiver.try_recv().unwrap();
    center.process_event(missing);
    // The first request was rejected but its caller has not polled that reply.
    let mut publish = Box::pin(tx.publish(PublishRequest::new(PublishProtocol::RTMP, id.clone())));
    assert!(futures::poll!(&mut publish).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    let original = publish.await.unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let run = stop.clone();
    let server = tokio::spawn(async move { center.run_until(run.cancelled()).await });
    let sub = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(sub.publication(), original.key());
    sub.close().await.unwrap();
    let stale = original.key().clone();
    original.close().await.unwrap();
    let replacement = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, id))
        .await
        .unwrap();
    assert!(matches!(
        tx.subscribe_when_published(
            SubscribeRequest::same_publication(PlayProtocol::RTMP, stale, Default::default()),
            &cancel
        )
        .await,
        Err(StreamCenterError::PublicationChanged)
    ));
    replacement.close().await.unwrap();
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn waiting_for_a_name_releases_admission_and_ends_on_center_shutdown() {
    let mut center = StreamCenter::with_limits(
        ObservabilityHub::with_defaults(),
        CenterLimits {
            center_requests: 1,
            outstanding_replies: 1,
            subscriptions_per_source: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let tx = center.handle();
    let id = StreamIdentifier::new("live".into(), "later".into()).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let wait = || {
        tx.subscribe_when_published(
            SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default()),
            &cancel,
        )
    };
    let mut pending = Box::pin(wait());
    assert!(futures::poll!(&mut pending).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert!(futures::poll!(&mut pending).is_pending());
    assert!(matches!(wait().await, Err(StreamCenterError::Busy)));
    drop(pending);
    let mut waiting = Box::pin(wait());
    assert!(futures::poll!(&mut waiting).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert!(futures::poll!(&mut waiting).is_pending());
    let mut unrelated = Box::pin(tx.describe(&id));
    assert!(futures::poll!(&mut unrelated).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert!(matches!(
        unrelated.await,
        Err(StreamCenterError::StreamNotFound(_))
    ));
    center.shutdown().await.unwrap();
    assert!(matches!(waiting.await, Err(StreamCenterError::Closed)));
}

#[tokio::test]
async fn a_dropped_subscribe_reply_only_ends_its_own_generation() {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let id = source_id("lost-reply");
    let old = local_publish(&mut center, &id);
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut follow = Box::pin(handle.subscribe_when_published(
        SubscribeRequest::current(PlayProtocol::RTMP, id.clone(), Default::default()),
        &cancel,
    ));
    assert!(futures::poll!(&mut follow).is_pending());
    // Capture the exact command that would be dropped on ingress EOF.
    let (tx, mut rx) = mpsc::channel(1);
    let original = std::mem::replace(&mut center.streams.get_mut(&id).unwrap().signal_sender, tx);
    let request = center.event_receiver.try_recv().unwrap();
    center.process_event(request);
    assert!(matches!(rx.try_recv(), Ok(SourceCommand::Subscribe { .. })));
    center.streams.get_mut(&id).unwrap().signal_sender = original;
    drop(old);
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    // The successor is published before the caller polls the missing reply.
    let new = local_publish(&mut center, &id);
    assert!(futures::poll!(&mut follow).is_pending());
    let request = center.event_receiver.try_recv().unwrap();
    center.process_event(request);
    let sub = follow.await.unwrap().unwrap();
    assert_eq!(sub.publication(), new.key());
    drop(sub);
    drop(new);
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_late_cleanup_command_holds_the_last_quota_until_close_is_confirmed() {
    let mut center = StreamCenter::with_limits(
        ObservabilityHub::noop(),
        CenterLimits {
            subscriptions: 1,
            subscriptions_per_source: 1,
            publications: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let id = source_id("retiring");
    let publisher = local_publish(&mut center, &id);
    let sub = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    let mut unsubscribe = Box::pin(sub.close());
    let mut stop = Box::pin(publisher.close());
    assert!(futures::poll!(&mut unsubscribe).is_pending());
    assert!(futures::poll!(&mut stop).is_pending());
    let late_unsubscribe = center.event_receiver.try_recv().unwrap();
    let late_stop = center.event_receiver.try_recv().unwrap();

    // The source retires before either queued cleanup reaches it.
    let source = center.streams.get_mut(&id).unwrap();
    source.stop(
        None,
        &center.events,
        &mut center.catalog_revision,
        &center.source_keys[&source.task_id],
    );
    let joined = center.sources.join_next_with_id().await.unwrap();
    center.finish_source(joined, false).unwrap();
    assert!(center.publications().unwrap().0.value.is_empty());
    let capacity = center.capacity();
    assert_eq!(capacity.publications.available, 0);
    assert_eq!(capacity.subscriptions.available, 0);
    assert!(futures::poll!(&mut stop).is_pending());
    assert!(futures::poll!(&mut unsubscribe).is_pending());

    center.process_event(late_stop);
    stop.await.unwrap();
    let replacement = local_publish(&mut center, &id);
    assert!(futures::poll!(&mut unsubscribe).is_pending());
    center.process_event(late_unsubscribe);
    unsubscribe.await.unwrap();
    let viewer = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    assert_eq!(viewer.publication(), replacement.key());
    center.shutdown().await.unwrap();
}

/// Drive exactly one already-admitted read through the real registry FIFO.
async fn process_read<T>(center: &mut StreamCenter, request: impl Future<Output = T>) -> T {
    let mut request = std::pin::pin!(request);
    assert!(futures::poll!(&mut request).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    request.await
}

#[tokio::test]
async fn directory_is_independent_of_source_admission_and_drain_does_not_reopen_it() {
    let mut center = StreamCenter::new();
    let reader = center.handle().reader();
    let id = source_id("draining");
    let publisher = local_publish(&mut center, &id);
    let key = publisher.key();
    let frame = make_vframe(17, true, "low").with_video_layer(None);
    let pending = publisher.reserve(&frame).await.unwrap();
    let stream = center.streams.get_mut(&id).unwrap();
    let saturated = stream
        .ordinary
        .clone()
        .try_acquire_many_owned(center.limits.source_requests as u32)
        .unwrap();

    let live = process_read(&mut center, reader.publications())
        .await
        .unwrap();
    assert_eq!(live.revision, StateRevision(1));
    assert_eq!(live.value[0].phase, PublicationPhase::Active);
    assert_eq!(live.value[0].source.revision, StateRevision(0));
    assert!(matches!(
        process_read(&mut center, reader.subscriptions(key)).await,
        Err(StreamCenterError::Busy)
    ));
    drop(saturated);
    let source = center.streams.get_mut(&id).unwrap();
    source.stop(None, &center.events, &mut center.catalog_revision, key);
    let closing = process_read(&mut center, reader.publication(key))
        .await
        .unwrap();
    assert_eq!(closing.revision, StateRevision(2));
    assert_eq!(closing.value.phase, PublicationPhase::Closing);
    assert!(matches!(
        process_read(&mut center, reader.subscriptions(key)).await,
        Err(StreamCenterError::StreamNotFound(_))
    ));

    pending.send(frame).unwrap();
    let joined = center.sources.join_next_with_id().await.unwrap();
    let tail = process_read(&mut center, reader.publication(key))
        .await
        .unwrap();
    assert_eq!(tail.revision, closing.revision);
    assert_eq!(tail.value.phase, PublicationPhase::Closing);
    assert_eq!(tail.value.source.revision, StateRevision(1));
    assert!(tail.value.source.value.tracks.video_key.is_some());
    center.finish_source(joined, false).unwrap();
    let ended = process_read(&mut center, reader.publications())
        .await
        .unwrap();
    assert_eq!(ended.revision, StateRevision(3));
    assert!(ended.value.is_empty());
    assert!(matches!(
        process_read(&mut center, reader.publication(key)).await,
        Err(StreamCenterError::StreamNotFound(_))
    ));
    center.shutdown().await.unwrap();
    assert!(matches!(
        reader.capacity().await,
        Err(StreamCenterError::Closed)
    ));
}

#[tokio::test]
async fn unread_snapshots_hold_reply_bytes_and_cancellation_returns_all_charges() {
    let limits = CenterLimits {
        reply_bytes: 32 * 1024,
        ..Default::default()
    };
    let mut center = StreamCenter::with_limits(ObservabilityHub::noop(), limits).unwrap();
    let reader = center.handle().reader();
    let id = source_id("snapshot-budget");
    let publisher = local_publish(&mut center, &id);
    let sub = local_subscribe(&mut center, &id).await.unwrap().unwrap();
    let mut unread = Box::pin(reader.publications());
    assert!(futures::poll!(&mut unread).is_pending());
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert_eq!(center.reply_bytes.available_permits(), 4 * 1024);
    assert!(matches!(
        process_read(&mut center, reader.publication(publisher.key())).await,
        Err(StreamCenterError::Busy)
    ));
    assert!(matches!(
        process_read(&mut center, reader.subscriptions(publisher.key())).await,
        Err(StreamCenterError::Busy)
    ));
    drop(unread);
    assert_eq!(center.reply_bytes.available_permits(), limits.reply_bytes);
    let mut cancelled = Box::pin(reader.publications());
    assert!(futures::poll!(&mut cancelled).is_pending());
    drop(cancelled);
    let command = center.event_receiver.try_recv().unwrap();
    center.process_event(command);
    assert_eq!(center.reply_bytes.available_permits(), limits.reply_bytes);
    let subs = process_read(&mut center, reader.subscriptions(publisher.key()))
        .await
        .unwrap();
    assert_eq!(subs.value[0].id, sub.id());
    assert_eq!(center.reply_bytes.available_permits(), limits.reply_bytes);
    assert_eq!(
        process_read(&mut center, reader.publication(publisher.key()))
            .await
            .unwrap()
            .value
            .source
            .revision,
        subs.revision
    );
    center.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_rejects_queued_reads_and_releases_their_resources() {
    let mut center = StreamCenter::new();
    let reader = center.handle().reader();
    let publisher = local_publish(&mut center, &source_id("shutdown"));
    let mut all = Box::pin(reader.publications());
    let mut one = Box::pin(reader.publication(publisher.key()));
    let mut subs = Box::pin(reader.subscriptions(publisher.key()));
    let mut capacity = Box::pin(reader.capacity());
    assert!(futures::poll!(&mut all).is_pending());
    assert!(futures::poll!(&mut one).is_pending());
    assert!(futures::poll!(&mut subs).is_pending());
    assert!(futures::poll!(&mut capacity).is_pending());
    center.shutdown().await.unwrap();
    assert!(matches!(all.await, Err(StreamCenterError::Closed)));
    assert!(matches!(one.await, Err(StreamCenterError::Closed)));
    assert!(matches!(subs.await, Err(StreamCenterError::Closed)));
    assert!(matches!(capacity.await, Err(StreamCenterError::Closed)));
    assert_eq!(
        center.reply_bytes.available_permits(),
        center.limits.reply_bytes
    );
}
