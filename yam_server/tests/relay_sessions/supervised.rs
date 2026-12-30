use stream_relay::{JobMonitor, JobPhase, JobStatus, RelayPlan, RelayService, Transfer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

async fn wait(status: &mut JobMonitor, phase: JobPhase) -> JobStatus {
    match timeout(
        LIMIT,
        status.wait_for(|s| s.phase == phase || s.phase == JobPhase::Failed),
    )
    .await
    {
        Ok(Ok(state)) => {
            assert_eq!(state.phase, phase, "{state:?}");
            state
        }
        Ok(Err(_)) => panic!("status closed before {phase:?}"),
        Err(_) => panic!("waiting for {phase:?} stalled"),
    }
}

pub(super) async fn feed_until<T>(publisher: &Publication, done: impl Future<Output = T>) -> T {
    let config = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into();
    feed_audio_until(publisher, config, done).await
}

fn output_audio(kind: &str) -> codec_common::audio::AudioConfig {
    if kind == "whip" {
        OpusConfig::default().into()
    } else {
        AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into()
    }
}

async fn feed_audio_until<T>(
    publisher: &Publication,
    config: codec_common::audio::AudioConfig,
    done: impl Future<Output = T>,
) -> T {
    tokio::select! {
        _ = live::feed(publisher, config) => unreachable!(),
        result = timeout(LIMIT, done) => result.unwrap(),
    }
}

#[tokio::test]
async fn push_follows_republication_and_a_blocked_sibling_has_its_own_lifetime() {
    use media_events::{Consumer, EventKind, MediaEvent};
    let mut dispatch = media_event_dispatch::Dispatch::new();
    let (tx, mut inbox) = tokio::sync::mpsc::channel(32);
    let loss = dispatch.register([EventKind::Subscription], tx);
    let node = Node::with_media_events(dispatch.into_reporter());
    let mut edge = Node::new();
    let healthy = edge.serve("rtmp", "out").await;
    let blocked = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let blocked_url = format!("rtmp://{}/live/out", blocked.local_addr().unwrap());
    let push = |url: &str| Transfer::Push(Push::try_new(stream("in"), url).unwrap());
    let plan = RelayPlan::try_new(vec![
        ("edge".into(), push(&healthy)),
        ("slow".into(), push(&blocked_url)),
    ])
    .unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut good = service.watch("edge").unwrap();
    let mut slow = service.watch("slow").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        wait(&mut good, JobPhase::Waiting).await;
        wait(&mut slow, JobPhase::Waiting).await;
        assert_eq!(good.snapshot().attempts, 0);
        let first = node.publish("in").await;
        feed_until(&first, async {
            let (stalled, _) = blocked.accept().await.unwrap();
            edge.verify_media().await;
            let active = wait(&mut good, JobPhase::Delivering).await;
            assert_eq!(active.publication, Some(first.id()));
            assert_eq!(node.ready("in").await.subscriber_count, 2);
            let sessions = [1, 2].map(|expected| {
                let event = inbox.try_recv().unwrap();
                let MediaEvent::Subscribed {
                    key,
                    consumer: Consumer::RelayPush(attempt),
                    count,
                    ..
                } = &*event
                else {
                    panic!("expected a push subscription, got {event:?}");
                };
                assert_eq!(key, first.key());
                assert_eq!(*count, expected);
                assert_eq!(attempt.protocol, Protocol::Rtmp);
                (attempt.id, attempt.job_revision)
            });
            assert_ne!(sessions[0].0, sessions[1].0);
            assert_ne!(good.revision, slow.revision);
            assert!(sessions.contains(&(active.session_id.unwrap(), Some(good.revision))));
            assert!(sessions.contains(&(slow.snapshot().session_id.unwrap(), Some(slow.revision))));
            drop((stalled, blocked));
            let backoff = wait(&mut slow, JobPhase::Backoff).await;
            assert!(backoff.last_error.is_some() && backoff.retry_at.is_some());
            edge.verify_media().await;
            assert_eq!(good.snapshot().attempts, 1);
            assert_eq!(good.snapshot().retries, 0);
        })
        .await;
        let old = first.id();
        first.close().await.unwrap();
        wait(&mut good, JobPhase::Waiting).await;
        let second = node.publish("in").await;
        assert_ne!(old, second.id());
        feed_until(&second, async {
            edge.verify_media().await;
            let active = wait(&mut good, JobPhase::Delivering).await;
            assert_eq!(active.publication, Some(second.id()));
            assert_eq!(active.attempts, 2);
            let mut matches = 0;
            while let Ok(event) = inbox.try_recv() {
                if let MediaEvent::Subscribed {
                    key,
                    consumer: Consumer::RelayPush(attempt),
                    ..
                } = &*event
                    && Some(attempt.id) == active.session_id
                {
                    assert_eq!(key, second.key());
                    assert_eq!(attempt.job_revision, Some(good.revision));
                    matches += 1;
                }
            }
            assert_eq!(matches, 1);
            assert_eq!(loss.pending(), 0);
        })
        .await;
        stop.cancel();
        wait(&mut good, JobPhase::Stopped).await;
        wait(&mut slow, JobPhase::Stopped).await;
        assert_eq!(node.ready("in").await.subscriber_count, 0);
        second.close().await.unwrap();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    tokio::join!(node.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn pull_recovers_after_missing_source_and_disconnect_with_a_new_generation() {
    let mut origin = Node::new();
    let node = Node::new();
    let url = origin.serve("rtmp", "in").await;
    let plan = RelayPlan::try_new(vec![(
        "ingest".into(),
        Transfer::Pull(Pull::try_new(&url, stream("out")).unwrap()),
    )])
    .unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut status = service.watch("ingest").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        let first = wait(&mut status, JobPhase::Backoff).await;
        assert_eq!(first.attempts, 1);
        assert!(first.publication.is_none());
        let mut previous = None;
        for _ in 0..2 {
            let publisher = origin.publish("in").await;
            feed_until(&publisher, async {
                node.verify_media().await;
                let state = wait(&mut status, JobPhase::Delivering).await;
                assert!(state.samples > 0 && state.publication.is_some());
                assert_ne!(previous, state.publication);
                previous = state.publication;
            })
            .await;
            publisher.close().await.unwrap();
            wait(&mut status, JobPhase::Backoff).await;
            assert!(matches!(
                node.center.describe(&stream("out")).await,
                Err(StreamCenterError::StreamNotFound(_))
            ));
        }
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(status.snapshot().phase, JobPhase::Stopped);
    tokio::join!(node.tasks.shutdown(), origin.tasks.shutdown());
}

#[tokio::test]
async fn wrong_moq_pins_stop_both_underlays_without_claiming_a_publication() {
    let node = Node::new();
    let mut origin = Node::new();
    let mut jobs = Vec::new();
    for (id, protocol) in [("moq-quic", Protocol::MoqQuic), ("moq-wt", Protocol::MoqWt)] {
        let mut options = EndpointOptions {
            protocol: Some(protocol),
            ..Default::default()
        };
        let url = origin.endpoint(id, "in", &mut options).await;
        options.moq_cert_sha256_hashes = Some(vec!["00".repeat(32)]);
        let pull = Pull::try_with_options(&url, stream(id), options).unwrap();
        jobs.push((id.to_owned(), Transfer::Pull(pull)));
    }
    let service = RelayService::new(node.center.clone(), RelayPlan::try_new(jobs).unwrap());
    let mut statuses = ["moq-quic", "moq-wt"].map(|id| (id, service.watch(id).unwrap()));
    let stop = CancellationToken::new();
    let check = async {
        for (id, status) in &mut statuses {
            let state = wait(status, JobPhase::Failed).await;
            assert_eq!(state.last_error, Some("moq.transport"));
            assert_eq!((state.attempts, state.retries), (1, 0));
            assert!(state.publication.is_none());
            assert!(matches!(
                node.center.describe(&stream(id)).await,
                Err(StreamCenterError::StreamNotFound(_))
            ));
        }
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    tokio::join!(node.tasks.shutdown(), origin.tasks.shutdown());
}

#[tokio::test]
async fn whip_rejects_unrepresentable_aac_before_signaling_and_releases_the_subscription() {
    let node = Node::new();
    let publisher = node.publish("in").await;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!(
        "http://{}/whip?token=hidden",
        listener.local_addr().unwrap()
    );
    let push = Push::try_with_options(
        stream("in"),
        &url,
        EndpointOptions {
            protocol: Some(Protocol::Whip),
            ..Default::default()
        },
    )
    .unwrap();
    let plan = RelayPlan::try_new(vec![("out".into(), Transfer::Push(push))]).unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut status = service.watch("out").unwrap();
    let stop = CancellationToken::new();
    // AAC-LC at 96 kHz is outside the negotiated AAC Profile Level 2.
    let unsupported = AudioSpecificConfig::parse(&[0x10, 0x10]).unwrap().into();
    feed_audio_until(&publisher, unsupported, async {
        node.ready("in").await;
        let check = async {
            let state = wait(&mut status, JobPhase::Failed).await;
            assert_eq!(state.last_error, Some("rtp.mapping"));
            assert_eq!((state.attempts, state.retries), (1, 0));
            assert_eq!(node.ready("in").await.subscriber_count, 0);
            assert!(
                timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
            stop.cancel();
        };
        let (result, ()) = tokio::join!(service.run_until(stop.clone()), check);
        result.unwrap();
    })
    .await;
    publisher.close().await.unwrap();
    node.tasks.shutdown().await;
}

#[tokio::test]
async fn authorization_failure_is_terminal_and_does_not_end_the_service() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let node = Node::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!(
        "http://{}/live.flv?token=hidden",
        listener.local_addr().unwrap()
    );
    let plan = RelayPlan::try_new(vec![
        (
            "denied".into(),
            Transfer::Pull(Pull::try_new(&url, stream("blocked")).unwrap()),
        ),
        (
            "standby".into(),
            Transfer::Push(
                Push::try_new(stream("unused"), "rtmp://example.org/live/test").unwrap(),
            ),
        ),
    ])
    .unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut denied = service.watch("denied").unwrap();
    let control = service.handle();
    let mut standby = service.watch("standby").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 1024];
        assert!(conn.read(&mut buffer).await.unwrap() > 0);
        conn.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let state = wait(&mut denied, JobPhase::Failed).await;
        assert_eq!(state.attempts, 1);
        assert_eq!(state.retries, 0);
        assert_eq!(state.last_error, Some("http.status"));
        assert!(!format!("{state:?}").contains("hidden"));
        wait(&mut standby, JobPhase::Waiting).await;
        // A retained directory entry must not keep an impossible wait alive.
        let ended = timeout(
            Duration::from_millis(200),
            denied.wait_for(|s| s.phase == JobPhase::Delivering),
        )
        .await
        .expect("failed revision never delivers again");
        assert!(matches!(
            ended,
            Err(stream_relay::JobWaitError::Terminated(JobPhase::Failed))
        ));
        let restarted = control
            .start(
                "denied",
                denied.revision,
                tokio::time::Instant::now() + LIMIT,
            )
            .await
            .unwrap();
        assert_ne!(restarted.revision, denied.revision);
        assert_eq!(denied.snapshot().phase, JobPhase::Failed);
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(standby.snapshot().phase, JobPhase::Stopped);
    let output = logs.contents();
    assert_eq!(output.matches("relay job stopped").count(), 1, "{output}");
    for expected in ["relay.run", "http.status", "denied", "session_id"] {
        assert!(output.contains(expected), "{output}");
    }
    assert!(!output.contains("hidden"));
    node.tasks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn offline_push_waits_without_retries_or_a_client_and_stops_immediately() {
    let node = Node::new();
    let push = Push::try_new(stream("inactive"), "rtmp://127.0.0.1:1/live/out").unwrap();
    let service = RelayService::new(
        node.center.clone(),
        RelayPlan::try_new(vec![("edge".into(), Transfer::Push(push))]).unwrap(),
    );
    let mut status = service.watch("edge").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        wait(&mut status, JobPhase::Waiting).await;
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(status.snapshot().attempts, 0);
        assert_eq!(status.snapshot().retries, 0);
        stop.cancel();
        wait(&mut status, JobPhase::Stopped).await;
    };
    let (result, ()) = tokio::join!(service.run_until(stop.clone()), check);
    result.unwrap();
    node.tasks.shutdown().await;
}

#[tokio::test]
async fn temporary_remote_publish_collision_recovers_without_replacing_the_incumbent() {
    publish_collision("rtmp", Default::default(), "rtmp.publish_busy").await;
    publish_collision("rtsp", Default::default(), "rtsp.status").await;
    publish_collision("cmaf", cmaf_options(), "http.status").await;
    publish_collision(
        "whip",
        EndpointOptions {
            protocol: Some(Protocol::Whip),
            ..Default::default()
        },
        "http.status",
    )
    .await;
}

#[tokio::test]
async fn moq_retains_occupied_publications_then_recovers_on_both_underlays() {
    for (kind, protocol, mode) in [
        ("moq-quic", Protocol::MoqQuic, None),
        (
            "moq-wt",
            Protocol::MoqWt,
            Some(MoqPublishMode::PublishNamespace),
        ),
    ] {
        publish_collision(
            kind,
            EndpointOptions {
                protocol: Some(protocol),
                moq_publish_mode: mode,
                ..Default::default()
            },
            "moq.request_rejected",
        )
        .await;
    }
}

async fn publish_collision(kind: &str, mut options: EndpointOptions, expected: &'static str) {
    let origin = Node::new();
    let mut edge = Node::new();
    let url = edge.endpoint(kind, "out", &mut options).await;
    // The previous sender has ended locally, but its unpublish is still in transit.
    let incumbent = edge.publish("out").await;
    let source = origin.publish("in").await;
    let plan = RelayPlan::try_new(vec![(
        "edge".into(),
        Transfer::Push(Push::try_with_options(stream("in"), &url, options).unwrap()),
    )])
    .unwrap();
    let service = RelayService::new(origin.center.clone(), plan);
    let mut status = service.watch("edge").unwrap();
    let stop = CancellationToken::new();
    let exercise = async {
        let config = output_audio(kind);
        let codec = AudioCodecCommon::from(&config);
        feed_audio_until(&source, config, async {
            let rejected = wait(&mut status, JobPhase::Backoff).await;
            assert_eq!(rejected.last_error, Some(expected));
            assert_eq!(
                edge.center.describe(&stream("out")).await.unwrap().key(),
                *incumbent.key()
            );
            incumbent.close().await.unwrap();
            edge.verify_tracks(codec).await;
            let restored = wait(&mut status, JobPhase::Delivering).await;
            assert!(restored.attempts >= 2);
            assert_eq!(restored.publication, Some(source.id()));
        })
        .await;
        source.close().await.unwrap();
        wait(&mut status, JobPhase::Waiting).await;
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(stop.clone()), exercise)
    })
    .await
    .unwrap();
    result.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn temporary_rtmp_play_capacity_recovers_after_the_last_slot_is_released() {
    let center = StreamCenter::with_limits(
        observability::ObservabilityHub::noop(),
        stream_center::stream_center::CenterLimits {
            subscriptions: 1,
            subscriptions_per_source: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let mut origin = Node {
        playback: Playback::default(),
        center: center.handle(),
        tasks: ServiceTasks::new(center),
    };
    let node = Node::new();
    let url = origin.serve("rtmp", "in").await;
    let source = origin.publish("in").await;
    let viewer = origin
        .center
        .subscribe(SubscribeRequest::same_publication(
            PlayProtocol::RTMP,
            source.key().clone(),
            Default::default(),
        ))
        .await
        .unwrap();
    let plan = RelayPlan::try_new(vec![(
        "ingest".into(),
        Transfer::Pull(Pull::try_new(&url, stream("out")).unwrap()),
    )])
    .unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut status = service.watch("ingest").unwrap();
    let stop = CancellationToken::new();
    let exercise = async {
        feed_until(&source, async {
            let rejected = wait(&mut status, JobPhase::Backoff).await;
            assert_eq!(rejected.last_error, Some("rtmp.play_busy"));
            viewer.close().await.unwrap();
            node.verify_media().await;
            assert!(wait(&mut status, JobPhase::Delivering).await.attempts >= 2);
        })
        .await;
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(stop.clone()), exercise)
    })
    .await
    .unwrap();
    result.unwrap();
    source.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), node.tasks.shutdown());
}

async fn silent_generations_then_live(kind: &str, options: EndpointOptions) {
    let node = Node::new();
    let mut edge = Node::new();
    let url = edge.serve(kind, "out").await;
    let push = Push::try_with_options(stream("in"), &url, options).unwrap();
    let plan = RelayPlan::try_new(vec![("edge".into(), Transfer::Push(push))]).unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut status = service.watch("edge").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        let starts = if kind == "cmaf" {
            &[0, 6, 7, 1][..]
        } else {
            &[0, 6, 7][..]
        };
        for (generation, &quiet) in starts.iter().enumerate() {
            let source = node.publish("in").await;
            let state = wait(&mut status, JobPhase::Connecting).await;
            assert_eq!(state.publication, Some(source.id()));
            if quiet > 0 {
                source
                    .send(MediaFrame::Metadata {
                        timestamp_nano: 0,
                        metadata: Box::new(stream_center::metadata::StreamMetadata {
                            video_codec: Some(VideoCodecCommon::AVC),
                            ..Default::default()
                        }),
                    })
                    .await
                    .unwrap();
                if generation == 2 {
                    let config: codec_common::audio::AudioConfig =
                        AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into();
                    source
                        .send(MediaFrame::AudioConfig {
                            timestamp_nano: 0,
                            audio_format: config.audio_format().unwrap(),
                            config: Box::new(config),
                        })
                        .await
                        .unwrap();
                }
                if generation == 3 {
                    // A complete IDR without its sample entry cannot start an upload.
                    source.send(live::video_frames(None).1).await.unwrap();
                }
                tokio::time::advance(Duration::from_secs(quiet)).await;
                tokio::task::yield_now().await;
            }
            source.close().await.unwrap();
            let state = wait(&mut status, JobPhase::Waiting).await;
            assert_eq!(state.attempts, generation as u64 + 1);
            assert_eq!(state.retries, 0);
            assert!(state.last_error.is_none());
        }
        let publisher = node.publish("in").await;
        wait(&mut status, JobPhase::Connecting).await;
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();
        let audio = output_audio(kind);
        let expected = AudioCodecCommon::from(&audio);
        tokio::select! {
            _ = live::feed(&publisher, audio) => unreachable!(),
            result = timeout(LIMIT, edge.verify_tracks(expected)) => result.unwrap(),
        }
        let state = wait(&mut status, JobPhase::Delivering).await;
        assert_eq!(
            (state.attempts, state.retries),
            (starts.len() as u64 + 1, 0)
        );
        stop.cancel();
        publisher.close().await.unwrap();
    };
    let (result, ()) = tokio::join!(service.run_until(stop.clone()), check);
    result.unwrap();
    tokio::join!(node.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test(start_paused = true)]
async fn rtsp_silent_generations_can_end_before_the_probe_has_media() {
    silent_generations_then_live("rtsp", Default::default()).await;
}

async fn companion_after_publication(
    kind: &str,
    options: EndpointOptions,
    first: stream_types::TrackSelection,
) {
    use stream_types::TrackSelection;
    let node = Node::new();
    let mut edge = Node::new();
    let url = edge.serve(kind, "out").await;
    let push = Push::try_with_options(stream("in"), &url, options).unwrap();
    let service = RelayService::new(
        node.center.clone(),
        RelayPlan::try_new(vec![("edge".into(), Transfer::Push(push))]).unwrap(),
    );
    let mut status = service.watch("edge").unwrap();
    let stop = CancellationToken::new();
    let source = node.publish("in").await;
    let exercise = async {
        let config = || AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into();
        let mut ts = 0;
        // Wait for an actual sample from the one-track publication, so the
        // companion can only arrive after the initial offer was committed.
        let first_key = tokio::select! {
            _ = live::feed_tracks(&source, config(), first, &mut ts) => unreachable!(),
            key = async {
                let mut viewer = edge.center.subscribe_when_published(
                    SubscribeRequest::current(PlayProtocol::RTMP, stream("out"), Default::default()), &stop
                ).await.unwrap().unwrap();
                let key = viewer.publication().clone();
                loop {
                    let frame = viewer.recv().await.unwrap().expect("first publication ended early");
                    if matches!(frame, MediaFrame::Video {..} | MediaFrame::Audio {..}) {
                        assert_eq!(frame.is_video(), first.video());
                        break;
                    }
                }
                viewer.close().await.unwrap();
                key
            } => key
        };
        tokio::select! {
            _ = live::feed_tracks(&source, config(), TrackSelection::Auto, &mut ts) => unreachable!(),
            _ = async {
                let transition = wait(&mut status, JobPhase::Backoff).await;
                assert_eq!(transition.attempts, 1);
                let expected = match (kind, first) {
                    ("cmaf", TrackSelection::VideoOnly) => "mp4.audio_configuration_changed",
                    ("cmaf", TrackSelection::AudioOnly) => "mp4.video_configuration_changed",
                    ("rtsp", _) => "rtsp.unannounced_track",
                    _ => unreachable!(),
                };
                assert_eq!(transition.last_error, Some(expected));
                let restored = wait(&mut status, JobPhase::Delivering).await;
                assert_eq!(restored.attempts, 2);
                edge.verify_media().await;
                assert_eq!(restored.publication, Some(source.id()));
                assert_ne!(edge.ready("out").await.key(), first_key);
            } => {}
        }
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(stop.clone()), exercise)
    })
    .await
    .unwrap();
    result.unwrap();
    source.close().await.unwrap();
    tokio::join!(node.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn rtsp_reannounces_when_the_companion_track_arrives_after_record() {
    use stream_types::TrackSelection;
    for first in [TrackSelection::VideoOnly, TrackSelection::AudioOnly] {
        companion_after_publication("rtsp", Default::default(), first).await;
    }
}

#[tokio::test]
async fn truncated_fmp4_download_retries_but_a_permanent_denial_stops_the_job() {
    truncated_download(Protocol::HttpFmp4, None).await;
}

#[tokio::test]
async fn truncated_initialization_restarts_the_hls_and_dash_jobs() {
    let hls = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\nseg-1.m4s\n#EXT-X-ENDLIST\n";
    let dash = br#"<MPD type="static" minBufferTime="PT1S" profiles="live" mediaPresentationDuration="PT1S">
        <Period><AdaptationSet contentType="video"><Representation id="video" bandwidth="100">
        <SegmentTemplate timescale="1" duration="1" startNumber="1" initialization="init.mp4"
          media="seg-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#;
    truncated_download(Protocol::Hls, Some(hls)).await;
    truncated_download(Protocol::Dash, Some(dash)).await;
}

async fn truncated_download(protocol: Protocol, manifest: Option<&[u8]>) {
    async fn respond(listener: &TcpListener, path: &str, response: &[u8]) {
        let (mut conn, _) = listener.accept().await.unwrap();
        let mut data = Vec::new();
        while !data.ends_with(b"\r\n\r\n") {
            assert!(conn.read_buf(&mut data).await.unwrap() > 0 && data.len() <= 8192);
        }
        assert!(data.starts_with(format!("GET {path} ").as_bytes()));
        conn.write_all(response).await.unwrap();
        conn.shutdown().await.unwrap();
    }

    let node = Node::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/resource", listener.local_addr().unwrap());
    let options = EndpointOptions {
        protocol: Some(protocol),
        ..Default::default()
    };
    let pull = Pull::try_with_options(&url, stream("copy"), options).unwrap();
    let plan = RelayPlan::try_new(vec![("resource".into(), Transfer::Pull(pull))]).unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut status = service.watch("resource").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        // A short HTTP body, then a complete body containing a truncated box.
        let partial_box = if manifest.is_some() {
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n\x00\x00".as_slice()
        } else {
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\x00\x00"
        };
        for response in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 200\r\nConnection: close\r\n\r\n\x00\x00"
                .as_slice(),
            partial_box,
        ] {
            let path = if let Some(body) = manifest {
                let mut reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                reply.extend_from_slice(body);
                respond(&listener, "/resource", &reply).await;
                "/init.mp4"
            } else {
                "/resource"
            };
            respond(&listener, path, response).await;
        }
        respond(
            &listener,
            "/resource",
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        let failed = wait(&mut status, JobPhase::Failed).await;
        assert_eq!((failed.attempts, failed.retries), (3, 2));
        assert_eq!(failed.last_error, Some("http.status"));
        assert!(matches!(
            node.center.describe(&stream("copy")).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    node.tasks.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn cmaf_skips_empty_uploads_and_can_publish_a_delayed_generation() {
    silent_generations_then_live("cmaf", cmaf_options()).await;
}

async fn accept_client_hello(listener: &TcpListener, protocol: Protocol) -> tokio::net::TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut acceptor = rustls::server::Acceptor::default();
    let mut buf = [0; 4096];
    loop {
        let len = socket.read(&mut buf).await.unwrap();
        assert!(len > 0, "{protocol:?} closed before ClientHello");
        let mut input = &buf[..len];
        while !input.is_empty() {
            assert!(acceptor.read_tls(&mut input).unwrap() > 0);
            match acceptor.accept() {
                Ok(Some(_)) => return socket,
                Ok(None) => {}
                Err((err, _)) => panic!("{protocol:?} invalid ClientHello: {err}"),
            }
        }
    }
}

#[tokio::test]
async fn interrupted_tls_handshakes_back_off_for_each_http_reader() {
    use client_utils::errors::NetworkError;

    const CASE: &str = "YAMS_TEST_RELAY_TLS_ROOTS";
    const TEST: &str = "supervised::interrupted_tls_handshakes_back_off_for_each_http_reader";
    const DONE: &str = "checked all four relay HTTP readers";

    // The relay uses the process-wide native trust store, cached on first success.
    // Run the same test in a fresh process for each store without changing sibling tests.
    let Some(case) = std::env::var_os(CASE) else {
        for mode in ["fixture", "empty"] {
            let dir = tempfile::tempdir().unwrap();
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", TEST, "--nocapture"])
                .kill_on_drop(true)
                .env(CASE, mode)
                .env_remove("SSL_CERT_FILE")
                .env_remove("SSL_CERT_DIR");
            if mode == "fixture" {
                let pem = dir.path().join("root.pem");
                std::fs::write(
                    &pem,
                    include_bytes!("../../../servers/utils/tests/support/test-rsa-2048-cert.pem"),
                )
                .unwrap();
                child.env("SSL_CERT_FILE", pem);
            } else {
                child.env("SSL_CERT_DIR", dir.path());
            }
            let output = timeout(LIMIT * 5, child.output())
                .await
                .unwrap_or_else(|_| panic!("{mode} relay TLS child timed out"))
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stderr.lines().any(|line| line == DONE),
                "{mode} relay TLS child {}\n{}\n{stderr}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
            );
        }
        return;
    };

    let roots = client_utils::tls::try_system_root_store().map(|roots| roots.len());
    let with_roots = match (case.to_str(), roots) {
        (Some("fixture"), Ok(1)) => true,
        (Some("empty"), Err(NetworkError::EmptySystemRootStore { .. })) => false,
        (_, actual) => panic!("unexpected {case:?} root store: {actual:?}"),
    };
    for protocol in [
        Protocol::HttpFmp4,
        Protocol::HttpFlv,
        Protocol::Hls,
        Protocol::Dash,
    ] {
        let node = Node::new();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("https://{}/stream", listener.local_addr().unwrap());
        let pull = Pull::try_with_options(
            &url,
            stream("copy"),
            EndpointOptions {
                protocol: Some(protocol),
                ..Default::default()
            },
        )
        .unwrap();
        let service = RelayService::new(
            node.center.clone(),
            RelayPlan::try_new(vec![("tls".into(), Transfer::Pull(pull))]).unwrap(),
        );
        let mut status = service.watch("tls").unwrap();
        let stop = CancellationToken::new();
        let check = async {
            let outcome =
                status.wait_for(|s| matches!(s.phase, JobPhase::Backoff | JobPhase::Failed));
            tokio::pin!(outcome);
            let state = if with_roots {
                let mut socket = tokio::select! {
                    socket = accept_client_hello(&listener, protocol) => socket,
                    state = &mut outcome => panic!("{protocol:?} ended before ClientHello: {state:?}"),
                };
                socket.shutdown().await.unwrap();
                outcome.await.unwrap()
            } else {
                tokio::select! {
                    biased;
                    _ = listener.accept() => panic!("{protocol:?} dialed with no trust roots"),
                    state = outcome => state.unwrap(),
                }
            };
            stop.cancel();
            let expected = if with_roots {
                (JobPhase::Backoff, 1, Some("tls.eof"))
            } else {
                (JobPhase::Failed, 0, Some("client.system_roots_empty"))
            };
            assert_eq!(
                (state.phase, state.retries, state.last_error),
                expected,
                "{protocol:?} {state:?}"
            );
            assert_eq!((state.attempts, state.samples), (1, 0));
            assert_eq!(state.retry_at.is_some(), with_roots);
            assert!(state.publication.is_none());
            assert!(matches!(
                node.center.describe(&stream("copy")).await,
                Err(StreamCenterError::StreamNotFound(_))
            ));
        };
        let (result, ()) = timeout(LIMIT, async {
            tokio::join!(service.run_until(stop.clone()), check)
        })
        .await
        .unwrap_or_else(|_| panic!("{protocol:?} stalled: {:?}", status.snapshot()));
        result.unwrap();
        node.tasks.shutdown().await;
    }
    eprintln!("{DONE}");
}

fn cmaf_options() -> EndpointOptions {
    EndpointOptions {
        protocol: Some(Protocol::Cmaf),
        ..Default::default()
    }
}

#[tokio::test]
async fn cmaf_restarts_when_a_new_track_requires_a_new_init_segment() {
    use stream_types::TrackSelection;
    for first in [TrackSelection::VideoOnly, TrackSelection::AudioOnly] {
        companion_after_publication("cmaf", cmaf_options(), first).await;
    }
}

#[tokio::test]
async fn cmaf_reconfiguration_obeys_the_previous_uploads_final_status() {
    use stream_types::TrackSelection;

    for (code, phase, retries) in [(403, JobPhase::Failed, 0), (503, JobPhase::Backoff, 1)] {
        let node = Node::new();
        let source = node.publish("in").await;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}/live/out", listener.local_addr().unwrap());
        let push = Push::try_with_options(stream("in"), &url, cmaf_options()).unwrap();
        let service = RelayService::new(
            node.center.clone(),
            RelayPlan::try_new(vec![("edge".into(), Transfer::Push(push))]).unwrap(),
        );
        let mut status = service.watch("edge").unwrap();
        let stop = CancellationToken::new();
        let check = async {
            let config = || AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into();
            let mut ts = 0;
            let mut wire = Vec::new();
            // First commit a video-only initialization segment.
            let mut peer = tokio::select! {
                _ = live::feed_tracks(&source, config(), TrackSelection::VideoOnly, &mut ts) => unreachable!(),
                peer = async {
                    let (mut peer, _) = listener.accept().await.unwrap();
                    while !wire.windows(4).any(|b| b == b"moov") {
                        assert!(wire.len() < 256 * 1024 && peer.read_buf(&mut wire).await.unwrap() > 0);
                    }
                    peer
                } => peer,
            };
            // Adding audio ends the old upload. Reject it only after the final chunk.
            tokio::select! {
                _ = live::feed_tracks(&source, config(), TrackSelection::Auto, &mut ts) => unreachable!(),
                _ = async {
                    while !wire.ends_with(b"\r\n0\r\n\r\n") {
                        assert!(wire.len() < 512 * 1024 && peer.read_buf(&mut wire).await.unwrap() > 0);
                    }
                } => {}
            }
            let response = format!(
                "HTTP/1.1 {code} Rejected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            peer.write_all(response.as_bytes()).await.unwrap();
            let state = wait(&mut status, phase).await;
            assert_eq!(state.last_error, Some("http.status"));
            assert_eq!((state.attempts, state.retries), (1, retries));
            assert_eq!(node.ready("in").await.subscriber_count, 0);
            stop.cancel();
        };
        let (result, ()) = timeout(LIMIT, async {
            tokio::join!(service.run_until(stop.clone()), check)
        })
        .await
        .unwrap();
        result.unwrap();
        source.close().await.unwrap();
        node.tasks.shutdown().await;
    }
}

#[tokio::test]
async fn cmaf_keeps_delivering_video_after_the_source_changes_rid() {
    use stream_types::TrackSelection;
    let node = Node::new();
    let mut edge = Node::new();
    let url = edge.serve("cmaf", "out").await;
    let push = Push::try_with_options(stream("in"), &url, cmaf_options()).unwrap();
    let service = RelayService::new(
        node.center.clone(),
        RelayPlan::try_new(vec![("edge".into(), Transfer::Push(push))]).unwrap(),
    );
    let mut status = service.watch("edge").unwrap();
    let stop = CancellationToken::new();
    let source = node.publish("in").await;
    let exercise = async {
        let config = || AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into();
        let mut ts = 0;
        tokio::select! {
            _ = live::feed_layer(&source, config(), TrackSelection::Auto, &mut ts, Some("first")) => unreachable!(),
            _ = edge.verify_media() => {}
        }
        let cutoff = ts;
        // Fresh audio keeps crossing the bridge while the old layer goes idle.
        // The next video must have been produced by the replacement RID.
        tokio::select! {
            _ = live::feed_layer(&source, config(), TrackSelection::Auto, &mut ts, Some("next")) => unreachable!(),
            _ = async {
                let mut viewer = edge.center.subscribe(SubscribeRequest::current(
                    PlayProtocol::RTMP, stream("out"), Default::default())).await.unwrap();
                let (mut video, mut audio) = (0, 0);
                while video < 3 || audio < 3 {
                    let frame = viewer.recv().await.unwrap().expect("unexpected outage during equivalent layer switch");
                    if frame.get_decode_timestamp_ms() <= cutoff {continue}
                    if frame.is_video_key_frame() {video += 1}
                    if matches!(frame, MediaFrame::Audio{..}) {audio += 1}
                }
                viewer.close().await.unwrap();
                assert_eq!(wait(&mut status, JobPhase::Delivering).await.attempts,1);
            } => {}
        }
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(service.run_until(stop.clone()), exercise)
    })
    .await
    .unwrap();
    result.unwrap();
    source.close().await.unwrap();
    tokio::join!(node.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test(start_paused = true)]
async fn whip_skips_quiet_generations_before_probing() {
    silent_generations_then_live(
        "whip",
        EndpointOptions {
            protocol: Some(Protocol::Whip),
            ..Default::default()
        },
    )
    .await;
}

async fn follow_webrtc_tracks(
    mode: Option<WhepSignalingMode>,
    first: Option<stream_types::TrackSelection>,
) {
    let mut origin = Node::new();
    let mut edge = Node::new();
    let publisher = origin.publish("in").await;
    let (center, transfer) = if let Some(mode) = mode {
        let url = origin.serve("whep", "in").await;
        let options = EndpointOptions {
            protocol: Some(Protocol::Whep),
            whep_mode: Some(mode),
            ..Default::default()
        };
        (
            edge.center.clone(),
            Transfer::Pull(Pull::try_with_options(&url, stream("out"), options).unwrap()),
        )
    } else {
        let url = edge.serve("whip", "out").await;
        let options = EndpointOptions {
            protocol: Some(Protocol::Whip),
            ..Default::default()
        };
        (
            origin.center.clone(),
            Transfer::Push(Push::try_with_options(stream("in"), &url, options).unwrap()),
        )
    };
    let plan = RelayPlan::try_new(vec![("relay".into(), transfer)]).unwrap();
    let service = RelayService::new(center, plan);
    let mut status = service.watch("relay").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        use stream_types::TrackSelection;
        let mut ts = 0;
        let opus = || OpusConfig::default().into();
        if let Some(first) = first {
            let initial = async {
                // Confirm the first negotiated track is actually playing before adding its companion.
                loop {
                    if let Ok(desc) = edge.center.describe(&stream("out")).await
                        && (desc.audio_config.is_some() || desc.video_config.is_some())
                    {
                        assert_eq!(desc.audio_config.is_some(), first.audio());
                        assert_eq!(desc.video_config.is_some(), first.video());
                        let mut sub = edge
                            .center
                            .subscribe(SubscribeRequest::same_publication(
                                PlayProtocol::RTMP,
                                desc.key(),
                                Default::default(),
                            ))
                            .await
                            .unwrap();
                        loop {
                            match sub.recv().await.unwrap().expect("first track ended") {
                                MediaFrame::Video { .. } => {
                                    assert!(first.video());
                                    break;
                                }
                                MediaFrame::Audio { .. } => {
                                    assert!(first.audio());
                                    break;
                                }
                                _ => {}
                            }
                        }
                        sub.close().await.unwrap();
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
                sleep(Duration::from_millis(650)).await;
            };
            tokio::select! {
                _ = live::feed_tracks(&publisher, opus(), first, &mut ts) => unreachable!(),
                _ = initial => {}
            }
            assert_eq!(status.snapshot().attempts, 1);
        } else {
            let state = wait(&mut status, JobPhase::Backoff).await;
            assert_eq!(state.last_error, Some("http.status"));
        }
        let both = async {
            edge.verify_tracks(AudioCodecCommon::OPUS).await;
            sleep(Duration::from_millis(300)).await;
            let state = status.snapshot();
            assert_eq!(state.phase, JobPhase::Delivering, "{state:?}");
            assert_eq!((state.attempts, state.retries), (2, 1), "{state:?}");
        };
        tokio::select! {
            _ = live::feed_tracks(&publisher, opus(), TrackSelection::Auto, &mut ts) => unreachable!(),
            _ = both => {}
        }
        stop.cancel();
    };
    let (result, checked) = tokio::join!(service.run_until(stop.clone()), async {
        let result = timeout(LIMIT, check).await;
        stop.cancel();
        result
    });
    result.unwrap();
    checked.unwrap_or_else(|_| panic!("mode={mode:?} first={first:?} {:?}", status.snapshot()));
    publisher.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn whep_recovers_when_the_source_is_registered_before_its_first_track() {
    for mode in [
        WhepSignalingMode::ClientOffer,
        WhepSignalingMode::ServerOffer,
    ] {
        Box::pin(follow_webrtc_tracks(Some(mode), None)).await;
    }
}

#[tokio::test]
async fn whip_reoffers_when_a_companion_track_arrives_late() {
    use stream_types::TrackSelection::*;
    for first in [VideoOnly, AudioOnly] {
        Box::pin(follow_webrtc_tracks(None, Some(first))).await;
    }
}

#[tokio::test]
async fn whep_reoffers_when_a_companion_track_arrives_late() {
    use stream_types::TrackSelection::*;
    for mode in [
        WhepSignalingMode::ClientOffer,
        WhepSignalingMode::ServerOffer,
    ] {
        for first in [VideoOnly, AudioOnly] {
            Box::pin(follow_webrtc_tracks(Some(mode), Some(first))).await;
        }
    }
}

#[tokio::test]
async fn whip_relays_negotiated_aac_with_video_and_releases_the_subscription() {
    let origin = Node::new();
    let publisher = origin.publish("in").await;
    let mut edge = Node::new();
    let url = edge.serve("whip", "out").await;
    let push = Push::try_with_options(
        stream("in"),
        &url,
        EndpointOptions {
            protocol: Some(Protocol::Whip),
            ..Default::default()
        },
    )
    .unwrap();
    let stop = CancellationToken::new();
    feed_until(&publisher, async {
        origin.ready("in").await;
        let verify = async {
            edge.verify_tracks(AudioCodecCommon::AAC).await;
            stop.cancel();
        };
        let (result, ()) = tokio::join!(Box::pin(push.run(&origin.center, stop.clone())), verify);
        assert_eq!(result.unwrap().end, SessionEnd::Stopped);
        assert_eq!(origin.ready("in").await.subscriber_count, 0);
    })
    .await;
    publisher.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn whip_video_only_does_not_offer_the_unselected_aac_from_the_source_snapshot() {
    use stream_types::{PlaybackOptions, TrackSelection};
    let origin = Node::new();
    let publisher = origin.publish("in").await;
    let mut edge = Node::new();
    let url = edge.serve("whip", "out").await;
    let options = EndpointOptions {
        protocol: Some(Protocol::Whip),
        ..Default::default()
    };
    let push = Push::try_with_options(stream("in"), &url, options)
        .unwrap()
        .with_playback(
            PlaybackOptions::new(
                TrackSelection::VideoOnly,
                Default::default(),
                Default::default(),
            )
            .unwrap(),
        );
    let stop = CancellationToken::new();
    feed_until(&publisher, async {
        origin.ready("in").await;
        let verify = async {
            loop {
                if let Ok(desc) = edge.center.describe(&stream("out")).await
                    && desc.video_config.is_some()
                {
                    assert_eq!(desc.snapshot.audio, stream_types::TrackState::Absent);
                    stop.cancel();
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        };
        let (result, ()) = tokio::join!(Box::pin(push.run(&origin.center, stop.clone())), verify);
        assert_eq!(result.unwrap().end, SessionEnd::Stopped);
    })
    .await;
    publisher.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn whep_source_eof_drains_the_relay_without_an_idle_timeout() {
    for mode in [
        WhepSignalingMode::ClientOffer,
        WhepSignalingMode::ServerOffer,
    ] {
        let mut origin = Node::new();
        let edge = Node::new();
        let publisher = origin.publish("in").await;
        let url = origin.serve("whep", "in").await;
        let options = EndpointOptions {
            protocol: Some(Protocol::Whep),
            whep_mode: Some(mode),
            ..Default::default()
        };
        let pull = Pull::try_with_options(&url, stream("out"), options).unwrap();
        let mut session = Box::pin(async {
            origin.ready("in").await;
            pull.run(&edge.center, CancellationToken::new()).await
        });
        feed_audio_until(&publisher, OpusConfig::default().into(), async {
            tokio::select! {
                result = &mut session => panic!("early WHEP exit: {result:?}"),
                _ = edge.verify_tracks(AudioCodecCommon::OPUS) => {}
            }
        })
        .await;
        publisher.close().await.unwrap();
        let report = timeout(Duration::from_secs(2), session)
            .await
            .expect("WHEP peer did not signal the end of the stream")
            .unwrap();
        assert_eq!(report.end, SessionEnd::SourceEnded);
        assert!(report.samples > 0);
        assert!(matches!(
            edge.center.describe(&stream("out")).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
        tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
    }
}

#[path = "cmaf_tracks.rs"]
mod cmaf_tracks;
