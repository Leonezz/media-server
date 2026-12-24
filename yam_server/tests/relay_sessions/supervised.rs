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

async fn feed_until(publisher: &Publication, done: impl Future<Output = ()>) {
    let config = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into();
    tokio::select! {
        _ = live::feed(publisher, config) => unreachable!(),
        result = timeout(LIMIT, done) => result.unwrap(),
    }
}

#[tokio::test]
async fn push_follows_republication_and_a_blocked_sibling_has_its_own_lifetime() {
    let node = Node::new();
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
async fn authorization_failure_is_terminal_and_does_not_end_the_service() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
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
    let origin = Node::new();
    let mut edge = Node::new();
    let url = edge.serve("rtmp", "out").await;
    // The previous sender has ended locally, but its unpublish is still in transit.
    let incumbent = edge.publish("out").await;
    let source = origin.publish("in").await;
    let plan = RelayPlan::try_new(vec![(
        "edge".into(),
        Transfer::Push(Push::try_new(stream("in"), &url).unwrap()),
    )])
    .unwrap();
    let service = RelayService::new(origin.center.clone(), plan);
    let mut status = service.watch("edge").unwrap();
    let stop = CancellationToken::new();
    let exercise = async {
        feed_until(&source, async {
            let rejected = wait(&mut status, JobPhase::Backoff).await;
            assert_eq!(rejected.last_error, Some("rtmp.publish_busy"));
            assert_eq!(
                edge.center.describe(&stream("out")).await.unwrap().key(),
                *incumbent.key()
            );
            incumbent.close().await.unwrap();
            edge.verify_media().await;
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
        for (generation, quiet) in [0, 6, 7].into_iter().enumerate() {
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
        feed_until(&publisher, async {
            edge.verify_media().await;
            let state = wait(&mut status, JobPhase::Delivering).await;
            assert_eq!((state.attempts, state.retries), (4, 0));
        })
        .await;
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

#[tokio::test]
async fn truncated_fmp4_download_retries_but_a_permanent_denial_stops_the_job() {
    let node = Node::new();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/resource", listener.local_addr().unwrap());
    let options = EndpointOptions {
        protocol: Some(Protocol::HttpFmp4),
        ..Default::default()
    };
    let pull = Pull::try_with_options(&url, stream("copy"), options).unwrap();
    let plan = RelayPlan::try_new(vec![("resource".into(), Transfer::Pull(pull))]).unwrap();
    let service = RelayService::new(node.center.clone(), plan);
    let mut status = service.watch("resource").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        for response in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 200\r\nConnection: close\r\n\r\n\x00\x00"
                .as_slice(),
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\x00\x00",
            b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
        ] {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            while !data.ends_with(b"\r\n\r\n") {
                assert!(conn.read_buf(&mut data).await.unwrap() > 0 && data.len() <= 8192);
            }
            conn.write_all(response).await.unwrap();
            conn.shutdown().await.unwrap();
        }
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
    silent_generations_then_live(
        "cmaf",
        EndpointOptions {
            protocol: Some(Protocol::Cmaf),
            ..Default::default()
        },
    )
    .await;
}

#[tokio::test]
async fn interrupted_tls_handshakes_back_off_for_each_http_reader() {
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
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut hello = [0; 512];
            assert!(socket.read(&mut hello).await.unwrap() > 0);
            socket.shutdown().await.unwrap();
            let state = wait(&mut status, JobPhase::Backoff).await;
            assert_eq!(state.retries, 1);
            assert!(state.publication.is_none());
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
}
