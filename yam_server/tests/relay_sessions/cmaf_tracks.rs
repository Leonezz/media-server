//! The subscription's track declarations belong to exactly one publication.
use super::*;
use cmaf_client::client::{CmafClient, CmafClientConfig};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::AudioFrameInfo,
    video::{VideoFrameInfo, VideoFrameUnit, reader::parse_to_nal_units},
};
use stream_center::events::Subscription;
use stream_types::{PlaybackOptions, TrackSelection};

fn av2() -> [MediaFrame; 2] {
    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    let key = parse_to_nal_units(&ivf[44..286], VideoCodecCommon::AV2, None).unwrap();
    let VideoFrameUnit::Av2 { unit } = &key else {
        unreachable!()
    };
    [
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            layer_id: None,
            config: Box::new(unit.config().unwrap().clone().into()),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: key,
        },
    ]
}

fn aac() -> [MediaFrame; 2] {
    let config = output_audio("cmaf");
    let fmt = config.audio_format().unwrap();
    [
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: fmt,
            config: Box::new(config),
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                fmt.sample_rate,
                fmt.sample_format,
                fmt.channels,
                0,
            ),
            payload: bytes::Bytes::from_static(live::AUDIO_PACKET),
        },
    ]
}

async fn viewer(edge: &Node, tracks: TrackSelection) -> Subscription {
    let viewer = edge
        .center
        .subscribe_when_published(
            SubscribeRequest::current(PlayProtocol::HTTPFMP4, stream("out"), Default::default()),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (viewer.has_video(), viewer.has_audio()),
        (tracks.video(), tracks.audio())
    );
    viewer
}

async fn sample(viewer: &mut Subscription) -> MediaFrame {
    loop {
        let frame = viewer
            .recv()
            .await
            .unwrap()
            .expect("CMAF ended before the sample arrived");
        if matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }) {
            return frame;
        }
    }
}

fn auto_relay(origin: &Node, url: &str) -> RelayService {
    let push = Push::try_with_options(stream("in"), url, cmaf_options()).unwrap();
    let plan = RelayPlan::try_new(vec![("edge".into(), Transfer::Push(push))]).unwrap();
    RelayService::new(origin.center.clone(), plan)
}

#[tokio::test]
async fn auto_refreshes_confirmed_single_tracks_across_ingest_generations() {
    let mut origin = Node::new();
    let mut edge = Node::new();
    let url = origin.serve("cmaf", "in").await.parse().unwrap();
    let out = edge.serve("cmaf", "out").await;
    let service = auto_relay(&origin, &out);
    let mut status = service.watch("edge").unwrap();
    let stop = CancellationToken::new();
    let verify = async {
        for (attempt, tracks) in [
            (1, TrackSelection::VideoOnly),
            (2, TrackSelection::AudioOnly),
        ] {
            let mut config = CmafClientConfig::default();
            config.mux.expect_audio = tracks.audio();
            config.mux.expect_video = tracks.video();
            let client: CmafClient = CmafClient::new(config);
            let [header, first] = if tracks.video() { av2() } else { aac() };
            let (tx, mut rx) = tokio::sync::mpsc::channel(2);
            tx.send(header).await.unwrap();
            tx.send(first.clone()).await.unwrap();
            let observe = async {
                let mut sub = viewer(&edge, tracks).await;
                let got = sample(&mut sub).await;
                let source = origin.center.describe(&stream("in")).await.unwrap();
                assert!(source.track_ids.complete);
                assert_eq!(
                    (source.has_video, source.has_audio),
                    (tracks.video(), tracks.audio())
                );
                assert_eq!(
                    wait(&mut status, JobPhase::Delivering).await.publication,
                    Some(source.key().id)
                );
                assert_eq!(got.get_decode_timestamp_ns(), 0);
                assert_eq!(got.video_codec_id(), first.video_codec_id());
                assert_eq!(got.audio_codec_id(), first.audio_codec_id());
                // The second sample is unavailable until the first has made
                // both HTTP hops. Keep the producer open across both receipts.
                let mut next = first;
                let dts = if tracks.video() {
                    80_000_000
                } else {
                    21_333_333
                };
                next.set_presentation_timestamp_ns(dts);
                next.set_decode_timestamp_ns(dts);
                tx.send(next).await.unwrap();
                assert_eq!(sample(&mut sub).await.get_decode_timestamp_ns(), dts);
                drop(tx);
                assert!(sub.recv().await.unwrap().is_none());
                sub.close().await.unwrap();
            };
            let (sent, ()) = timeout(Duration::from_secs(6), async {
                tokio::join!(Box::pin(client.push(&url, &mut rx, None)), observe)
            })
            .await
            .unwrap_or_else(|_| panic!("waiting for a track absent from {tracks:?}"));
            assert_eq!(sent.unwrap().frames_published, 2);
            let state = wait(&mut status, JobPhase::Waiting).await;
            assert_eq!((state.attempts, state.retries), (attempt, 0));
        }
        stop.cancel();
    };
    let (service, ()) = tokio::join!(service.run_until(stop.clone()), verify);
    service.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn auto_waits_for_a_late_companion_when_unknown_or_announced() {
    for complete in [false, true] {
        let origin = Node::new();
        let mut edge = Node::new();
        let url = edge.serve("cmaf", "out").await;
        let mut request = PublishRequest::new(PublishProtocol::CmafIngest, stream("in"));
        request.track_ids.announced_video_codec = Some(VideoCodecCommon::AV2);
        request.track_ids.announced_audio_codec = complete.then_some(AudioCodecCommon::AAC);
        request.track_ids.complete = complete;
        let source = origin.center.publish(request).await.unwrap();
        let service = auto_relay(&origin, &url);
        let mut status = service.watch("edge").unwrap();
        let stop = CancellationToken::new();
        let verify = async {
            for frame in av2() {
                source.send(frame).await.unwrap();
            }
            wait(&mut status, JobPhase::Delivering).await;
            for frame in aac() {
                source.send(frame).await.unwrap();
            }
            let mut sub = viewer(&edge, TrackSelection::Auto).await;
            let frames = [sample(&mut sub).await, sample(&mut sub).await];
            assert!(frames.iter().any(MediaFrame::is_video_key_frame));
            assert!(frames.iter().any(MediaFrame::is_audio));
            assert_eq!(wait(&mut status, JobPhase::Delivering).await.attempts, 1);
            stop.cancel();
            while sub.recv().await.unwrap().is_some() {}
            sub.close().await.unwrap();
        };
        let (result, ()) = timeout(LIMIT, async {
            tokio::join!(service.run_until(stop.clone()), verify)
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(
            origin
                .center
                .describe(&stream("in"))
                .await
                .unwrap()
                .subscriber_count,
            0
        );
        source.close().await.unwrap();
        tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
    }
}

#[tokio::test]
async fn explicit_absent_track_can_be_cancelled_without_an_empty_upload() {
    let origin = Node::new();
    let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/cmaf/v1/live/out", endpoint.local_addr().unwrap());
    let push = Push::try_with_options(stream("in"), &url, cmaf_options())
        .unwrap()
        .with_playback(
            PlaybackOptions::new(
                TrackSelection::AudioOnly,
                Default::default(),
                Default::default(),
            )
            .unwrap(),
        );
    let mut request = PublishRequest::new(PublishProtocol::CmafIngest, stream("in"));
    request.track_ids.announced_video_codec = Some(VideoCodecCommon::AV2);
    request.track_ids.complete = true;
    let source = origin.center.publish(request).await.unwrap();
    let stop = CancellationToken::new();
    let cancel = async {
        while origin
            .center
            .describe(&stream("in"))
            .await
            .unwrap()
            .subscriber_count
            == 0
        {
            tokio::task::yield_now().await;
        }
        for frame in av2() {
            source.send(frame).await.unwrap();
        }
        source
            .observe_tracks()
            .wait_for(|t| t.video_key.is_some())
            .await
            .unwrap();
        stop.cancel();
    };
    let transfer = async { tokio::join!(Box::pin(push.run(&origin.center, stop.clone())), cancel) };
    let (report, ()) = timeout(LIMIT, async {
        tokio::select! {
            biased;
            _ = endpoint.accept() => panic!("empty CMAF upload"),
            pair = transfer => pair,
        }
    })
    .await
    .unwrap();
    let report = report.unwrap();
    assert_eq!((report.end, report.samples), (SessionEnd::Stopped, 0));
    assert_eq!(
        origin
            .center
            .describe(&stream("in"))
            .await
            .unwrap()
            .subscriber_count,
        0
    );
    source.close().await.unwrap();
    origin.tasks.shutdown().await;
}
