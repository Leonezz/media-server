//! Legal MFH changes within a GOP must reach both live and late consumers.
use super::*;
use codec_av2::{
    assembly::{Av2TemporalAssembler, Av2TemporalUnit},
    obu::Av2ObuStream,
};
use media_core::delivery::{LiveBacklog, Offer};
use stream_center::{events::SubscribeRequest, stream_source::PlayProtocol};

// The codec suite checks these streams against independent AVM output digests.
#[path = "../../../../codec/av2/tests/decode/mfh.rs"]
mod mfh;

fn units(name: &str) -> Vec<Av2TemporalUnit> {
    let (_, bytes, _) = mfh::cases().into_iter().find(|c| c.0 == name).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    let mut units = Vec::new();
    let mut start = 0;
    for obu in Av2ObuStream::decode_exact(bytes.as_slice()).unwrap().obus {
        let len = obu.encoded_len();
        units.extend(assembler.push(start, obu).unwrap());
        start += len;
    }
    units.extend(assembler.finish().unwrap());
    assert_eq!(units.len(), 4);
    units
}

fn frames(name: &str) -> Vec<MediaFrame> {
    let mut frames = Vec::new();
    for (i, unit) in units(name).into_iter().enumerate() {
        assert_eq!(unit.is_closed_random_access(), i == 0);
        let timestamp_nano = i as u64 * 40_000_000;
        frames.push(MediaFrame::VideoConfig {
            timestamp_nano,
            config: Box::new(unit.config().unwrap().clone().into()),
            layer_id: None,
        });
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                if i == 0 {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(timestamp_nano),
            ),
            payload: VideoFrameUnit::Av2 {
                unit: Box::new(unit),
            },
        });
    }
    frames
}

fn config(frame: &MediaFrame) -> &VideoConfig {
    let MediaFrame::VideoConfig { config, .. } = frame else {
        panic!("expected an AV2 configuration")
    };
    config
}

fn temporal_unit(frame: &MediaFrame) -> &Av2TemporalUnit {
    let MediaFrame::Video {
        payload: VideoFrameUnit::Av2 { unit },
        ..
    } = frame
    else {
        panic!("expected AV2 TU")
    };
    unit
}

fn check_output(output: &[MediaFrame], source: &[MediaFrame]) {
    assert_eq!(output.len(), source.len());
    let mut previous = None;
    let (pairs, tail) = output.as_chunks::<2>();
    assert!(tail.is_empty());
    for (pair, expected) in pairs.iter().zip(source.as_chunks::<2>().0) {
        let active = config(&pair[0]);
        assert!(active.same_decoder_config(config(&expected[0])));
        let unit = temporal_unit(&pair[1]);
        let frame_obu = |tu: &Av2TemporalUnit| {
            let [frame] = tu.frames() else {
                panic!("expected one coded frame")
            };
            tu.obus()[frame.obu_range().start].obu.clone()
        };
        assert_eq!(frame_obu(unit), frame_obu(temporal_unit(&expected[1])));
        assert!(active.same_decoder_config(&unit.config().unwrap().clone().into()));
        if let Some(pos) = &previous {
            assert!(unit.follows(pos));
        }
        previous = Some(unit.position());
        assert_eq!(
            pair[1].get_decode_timestamp_ns(),
            expected[1].get_decode_timestamp_ns()
        );
    }
}

async fn round_trip<B: HttpClientBackend>(name: &str, entry: Av2SampleEntryKind) {
    let env = TestHttpEnv::start().await;
    let ingest = Url::parse(&format!("http://{}/cmaf/v1/live/av2", env.addr)).unwrap();
    let pull = Url::parse(&format!("http://{}/fmp4/v1/live/av2.mp4", env.addr)).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let upload =
        tokio::spawn(async move { av2_client::<B>(entry).push(&ingest, &mut rx, None).await });
    let source = frames(name);
    for frame in &source[..2] {
        tx.send(frame.clone()).await.unwrap();
    }
    let sid = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
    let mut viewer = env
        .center
        .subscribe_when_published(
            SubscribeRequest::current(PlayProtocol::RTMP, sid, Default::default()),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut live = Vec::new();
    for frame in &source[2..4] {
        tx.send(frame.clone()).await.unwrap();
    }
    while live.len() < 4 {
        let frame = viewer.recv().await.unwrap().unwrap();
        if frame.is_video() {
            live.push(frame);
        }
    }
    // The active MFH now differs from the keyframe's. Replay must reconstruct
    // each configuration from its TU, then hand off to the live tail.
    let (mut sink, mut received) = frame_channel(16);
    let download = tokio::spawn(async move {
        HttpFmp4Client::<B>::default()
            .pull_into_sink(&pull, &mut sink)
            .await
    });
    let mut tail = Some(tx);
    let mut replay = Vec::new();
    while let Some(item) = received.next().await {
        if item.frame.is_video() {
            replay.push(item.frame);
            if replay.len() == 2 {
                let tx = tail.take().unwrap();
                for frame in &source[4..] {
                    tx.send(frame.clone()).await.unwrap();
                }
            }
        }
    }
    while let Some(frame) = viewer.recv().await.unwrap() {
        if frame.is_video() {
            live.push(frame);
        }
    }
    let sent = upload.await.unwrap().unwrap();
    assert_eq!((sent.response_head.status, sent.frames_published), (200, 4));
    assert_eq!(download.await.unwrap().unwrap().response_head.status, 200);
    check_output(&live, &source);
    check_output(&replay, &source);
}

#[tokio::test]
async fn updates_survive_cmaf_ingest_and_late_http_replay() {
    for name in ["adaptive", "interleaved"] {
        for entry in [Av2SampleEntryKind::Av02, Av2SampleEntryKind::Au02] {
            tokio::time::timeout(
                Duration::from_secs(6),
                round_trip::<NativeHttp1Backend>(name, entry),
            )
            .await
            .unwrap();
            #[cfg(feature = "hyper-client")]
            tokio::time::timeout(
                Duration::from_secs(6),
                round_trip::<client_utils::http::hyper_backend::HyperHttpBackend>(name, entry),
            )
            .await
            .unwrap();
        }
    }
}

#[test]
fn live_budget_counts_replaced_headers_and_never_pairs_a_new_mfh_with_a_stale_key() {
    let mut input = frames("interleaved");
    input.truncate(4);
    // Config timestamps are not decoder identities.
    input[2].set_decode_timestamp_ns(0);
    let now = std::time::Instant::now();
    // Use the same allocations in both queues. Cloning a TU can shrink its Vec capacities.
    let entries: Vec<_> = input.iter().cloned().map(std::sync::Arc::new).collect();
    let size: usize = entries.iter().map(|entry| entry.retained_bytes()).sum();
    let backlog = |bytes| {
        LiveBacklog::new(
            QueueLimits::new(4, bytes, Duration::from_secs(1)).unwrap(),
            Duration::from_secs(2),
            true,
        )
        .unwrap()
    };
    let mut full = backlog(size);
    let mut tight = backlog(size - 1);
    for (index, frame) in entries[..3].iter().enumerate() {
        for queue in [&mut full, &mut tight] {
            assert_eq!(queue.offer(frame.clone(), now), Ok(Offer::Accepted));
            assert_eq!(queue.waiting_for_keyframe(), index == 0);
        }
    }
    assert_eq!(full.offer(entries[3].clone(), now), Ok(Offer::Accepted));
    assert_eq!(full.retained_bytes(), size);
    let output = std::iter::from_fn(|| full.pop_front())
        .map(std::sync::Arc::unwrap_or_clone)
        .collect::<Vec<_>>();
    check_output(&output, &input);
    assert_eq!(full.retained_bytes(), input[2].retained_bytes());
    assert_eq!(
        tight.offer(entries[3].clone(), now),
        Ok(Offer::WaitingForKeyframe)
    );
    assert!(tight.is_empty());
    assert_eq!(tight.retained_bytes(), input[2].retained_bytes());
    assert_eq!(tight.offer(entries[0].clone(), now), Ok(Offer::Accepted));
    assert_eq!(tight.offer(entries[1].clone(), now), Ok(Offer::Recovered));
    assert!(config(&tight.pop_front().unwrap()).same_decoder_config(config(&input[0])));
    assert!(tight.pop_front().unwrap().is_video_key_frame());
}

#[test]
fn only_a_changed_in_band_mfh_keeps_the_decoder_chain() {
    let frames = frames("adaptive");
    let (old, new) = (config(&frames[0]), config(&frames[2]));
    assert!(!old.same_decoder_config(new));
    assert!(old.is_inband_update(new));
    assert!(!old.is_inband_update(old));
    let with_ci = temporal_unit(&frames[3])
        .clone()
        .with_external_content(Default::default())
        .unwrap();
    let ci = VideoConfig::from(with_ci.config().unwrap().clone());
    let other = av2_source();
    for changed in [&ci, config(&other[0])] {
        assert!(!old.is_inband_update(changed));
        let mut live = LiveBacklog::new(
            DeliveryPolicy::live().limits(),
            Duration::from_secs(1),
            true,
        )
        .unwrap();
        let now = std::time::Instant::now();
        for frame in &frames[..2] {
            live.seed(frame.clone(), now).unwrap();
        }
        live.offer(
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(changed.clone()),
                layer_id: None,
            },
            now,
        )
        .unwrap();
        assert!(live.waiting_for_keyframe());
        assert!(live.is_empty());
    }
}
