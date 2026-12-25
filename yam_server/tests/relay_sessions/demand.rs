//! Demand owns an interest, not the publication. Exercise cancellation and
//! replacement against separate centers and a real upstream connection.
use stream_relay::{
    Activation, ControlError, DemandError, JobPhase, RelayPlan, RelayService, Transfer,
};
use stream_types::TrackSelection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::{task::JoinSet, time::Instant};

use super::*;

pub(super) fn service(edge: &Node, url: &str, idle_ms: u64) -> RelayService {
    let pull = Pull::try_new(url, stream("out")).unwrap();
    let plan = RelayPlan::try_with_activation(vec![(
        "source".into(),
        Transfer::Pull(pull),
        Activation::OnDemand,
    )])
    .unwrap()
    .try_with_idle_timeout(Duration::from_millis(idle_ms))
    .unwrap();
    RelayService::new(edge.center.clone(), plan)
}

#[tokio::test]
async fn local_publisher_wins_during_connect_and_after_terminal_refusal() {
    for denied in [false, true] {
        let edge = Node::new();
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!("http://{}/live.flv", upstream.local_addr().unwrap());
        let service = service(&edge, &url, 50);
        let mut monitor = service.watch("source").unwrap();
        let demand = service.demand();
        let stop = CancellationToken::new();
        let check = async {
            let stream = stream("out");
            let first = demand.acquire(&stream, TrackSelection::Auto);
            tokio::pin!(first);
            let (mut connection, _) = tokio::select! {
                _ = &mut first => panic!("no source yet"),
                incoming = upstream.accept() => incoming.unwrap(),
            };
            if denied {
                let mut bytes = [0; 1024];
                assert!(connection.read(&mut bytes).await.unwrap() > 0);
                connection
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                assert!(matches!(
                    (&mut first).await,
                    Err(DemandError::Failed {
                        code: "http.status"
                    })
                ));
            }
            let local = edge.publish("out").await;
            if !denied {
                let lease = timeout(Duration::from_secs(1), &mut first)
                    .await
                    .expect("a stalled upstream must not hide local arrival")
                    .unwrap()
                    .unwrap();
                assert_eq!(lease.key(), local.key());
            }
            let another = demand
                .acquire(&stream, TrackSelection::Auto)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(another.key(), local.key());
            assert_eq!(monitor.demand(), Some(0));
            if denied {
                assert_eq!(monitor.snapshot().phase, JobPhase::Failed);
            } else {
                monitor
                    .wait_for(|s| s.phase == JobPhase::Dormant)
                    .await
                    .unwrap();
            }
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(
                edge.center.describe(&stream).await.unwrap().key(),
                *local.key()
            );
            local.close().await.unwrap();
            stop.cancel();
        };
        let (result, ()) = timeout(LIMIT, async {
            tokio::join!(service.run_until(stop.clone()), check)
        })
        .await
        .unwrap();
        result.unwrap();
        edge.tasks.shutdown().await;
    }
}

#[tokio::test]
async fn an_interrupted_live_pull_reports_its_cause_once_without_redialing() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for truncated in [true, false] {
        let edge = Node::new();
        let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let url = format!(
            "http://{}/in.flv?token=private-input",
            origin.local_addr().unwrap()
        );
        let relay = service(&edge, &url, 100);
        let mut monitor = relay.watch("source").unwrap();
        let demand = relay.demand();
        let stop = CancellationToken::new();
        let check = async {
            let id = stream("out");
            let first = demand.acquire(&id, TrackSelection::AudioOnly);
            tokio::pin!(first);
            let (mut conn, _) = tokio::select! {
                _ = &mut first => panic!("no samples yet"),
                incoming = origin.accept() => incoming.unwrap(),
            };
            assert!(conn.read(&mut [0; 1024]).await.unwrap() > 0);
            // FLV header, AAC AudioSpecificConfig, one coded audio packet.
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nConnection: close\r\n\r\n\
                FLV\x01\x04\0\0\0\x09\0\0\0\0\
                \x08\0\0\x04\0\0\0\0\0\0\0\xaf\0\x12\x10\0\0\0\x0f\
                \x08\0\0\x06\0\0\0\0\0\0\0\xaf\x01\xfc\x10\x20\x30\0\0\0\x11",
            )
            .await
            .unwrap();
            let _viewer = first.await.unwrap().unwrap();
            assert_eq!(monitor.demand(), Some(1));
            if truncated {
                conn.write_all(&[8, 0, 0]).await.unwrap();
            }
            conn.shutdown().await.unwrap();
            let state = monitor
                .wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
            assert_eq!(state.last_error, truncated.then_some("flv.unexpected_eof"));
            assert_eq!(
                (state.attempts, state.retries, monitor.demand()),
                (1, 0, Some(0))
            );
            stop.cancel();
        };
        let (result, ()) = timeout(LIMIT, async {
            tokio::join!(relay.run_until(stop.clone()), check)
        })
        .await
        .unwrap();
        result.unwrap();
        edge.tasks.shutdown().await;
    }
    let output = logs.contents();
    assert_eq!(output.matches("relay.interrupted").count(), 1, "{output}");
    for field in ["flv.unexpected_eof", "buffered", "session_id", "job_id"] {
        assert!(output.contains(field), "{output}");
    }
    assert!(!output.contains("private-input"));
}

#[tokio::test]
async fn previous_generation_cannot_redial_or_release_the_next_generation() {
    let mut origin = Node::new();
    let edge = Node::new();
    let url = origin.serve("rtmp", "in").await;
    let service = service(&edge, &url, 40);
    let demand = service.demand();
    let mut monitor = service.watch("source").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        let stream = stream("out");
        let source = origin.publish("in").await;
        let first = super::supervised::feed_until(&source, async {
            demand
                .acquire(&stream, TrackSelection::VideoOnly)
                .await
                .unwrap()
                .unwrap()
        })
        .await;
        source.close().await.unwrap();
        timeout(
            Duration::from_secs(2),
            monitor.wait_for(|s| s.phase == JobPhase::Dormant),
        )
        .await
        .expect("a bound lease cannot request a new generation")
        .unwrap();
        assert_eq!(monitor.snapshot().attempts, 1);
        assert_eq!(monitor.demand(), Some(0));
        let next = origin.publish("in").await;
        super::supervised::feed_until(&next, async {
            let second = demand
                .acquire(&stream, TrackSelection::VideoOnly)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(first.key(), second.key());
            drop(first);
            sleep(Duration::from_millis(100)).await;
            assert_eq!(monitor.demand(), Some(1));
            assert_eq!(monitor.snapshot().publication, Some(second.key().id));
            drop(second);
            monitor
                .wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
        })
        .await;
        next.close().await.unwrap();
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn first_viewers_share_one_dial_and_idle_reentry_pins_the_right_generation() {
    let mut origin = Node::new();
    let edge = Node::new();
    let url = origin.serve("rtmp", "in").await;
    let source = origin.publish("in").await;
    let service = service(&edge, &url, 250);
    let demand = service.demand();
    let handle = service.handle();
    let mut monitor = service.watch("source").unwrap();
    let stop = CancellationToken::new();
    let check = async {
        monitor
            .wait_for(|s| s.phase == JobPhase::Dormant)
            .await
            .unwrap();
        assert!(
            demand
                .acquire(&stream("elsewhere"), TrackSelection::Auto)
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            handle
                .stop("source", monitor.revision, Instant::now() + LIMIT)
                .await,
            Err(ControlError::Configured)
        ));
        let local = edge.publish("out").await;
        let ordinary = demand
            .acquire(&stream("out"), TrackSelection::Auto)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ordinary.key().id, local.id());
        assert!(demand.retain(ordinary.key()).unwrap().is_none());
        assert_eq!(monitor.demand(), Some(0));
        drop(ordinary);
        local.close().await.unwrap();
        assert_eq!(monitor.snapshot().attempts, 0);
        super::supervised::feed_until(&source, async {
            let mut viewers = JoinSet::new();
            for i in 0..100 {
                let demand = demand.clone();
                viewers.spawn(async move {
                    let tracks = if i % 2 == 0 {
                        TrackSelection::AudioOnly
                    } else {
                        TrackSelection::VideoOnly
                    };
                    demand
                        .acquire(&stream("out"), tracks)
                        .await
                        .unwrap()
                        .unwrap()
                });
            }
            let mut leases = Vec::new();
            while let Some(result) = viewers.join_next().await {
                leases.push(result.unwrap());
            }
            let first = edge.ready("out").await.key();
            assert!(leases.iter().all(|lease| lease.key() == &first));
            assert_eq!(monitor.demand(), Some(100));
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(origin.ready("in").await.subscriber_count, 1);
            edge.verify_media().await;

            leases.truncate(1);
            assert_eq!(monitor.demand(), Some(1));
            drop(leases);
            assert_eq!(monitor.demand(), Some(0));
            let resumed = demand
                .acquire(&stream("out"), TrackSelection::Auto)
                .await
                .unwrap()
                .unwrap();
            sleep(Duration::from_millis(320)).await;
            assert_eq!(resumed.key(), &first);
            assert_eq!(edge.ready("out").await.key(), first);
            assert_eq!(monitor.snapshot().attempts, 1);
            drop(resumed);
            monitor
                .wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
            assert!(matches!(
                edge.center.describe(&stream("out")).await,
                Err(StreamCenterError::StreamNotFound(_))
            ));
            let fresh = demand
                .acquire(&stream("out"), TrackSelection::VideoOnly)
                .await
                .unwrap()
                .unwrap();
            assert_ne!(fresh.key(), &first);
            assert!(matches!(
                demand.retain(&first),
                Err(StreamCenterError::PublicationChanged)
            ));
            assert_eq!(monitor.demand(), Some(1));
            assert_eq!(monitor.snapshot().attempts, 2);
            assert!(matches!(
                edge.center
                    .subscribe(SubscribeRequest::same_publication(
                        PlayProtocol::RTMP,
                        first,
                        Default::default()
                    ))
                    .await,
                Err(StreamCenterError::PublicationChanged)
            ));
            edge.verify_media().await;
            drop(fresh);
        })
        .await;
        stop.cancel();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(matches!(
        demand.acquire(&stream("out"), TrackSelection::Auto).await,
        Err(DemandError::Closed)
    ));
    source.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn cancelling_one_waiter_keeps_the_other_alive_and_shutdown_releases_both() {
    let edge = Node::new();
    let stalled = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("rtmp://{}/live/in", stalled.local_addr().unwrap());
    let service = service(&edge, &url, 20);
    let monitor = service.watch("source").unwrap();
    let demand = service.demand();
    let stop = CancellationToken::new();
    let check = async {
        let acquire = || {
            let demand = demand.clone();
            tokio::spawn(async move { demand.acquire(&stream("out"), TrackSelection::Auto).await })
        };
        let first = acquire();
        let second = acquire();
        let (_peer, _) = stalled.accept().await.unwrap();
        while monitor.demand() != Some(2) {
            tokio::task::yield_now().await;
        }
        first.abort();
        assert!(matches!(first.await, Err(error) if error.is_cancelled()));
        sleep(Duration::from_millis(60)).await;
        assert_eq!(monitor.demand(), Some(1));
        assert_eq!(monitor.snapshot().attempts, 1);
        assert!(!second.is_finished());
        stop.cancel();
        assert!(matches!(second.await.unwrap(), Err(DemandError::Closed)));
        assert_eq!(monitor.demand(), Some(0));
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(service.run_until(stop.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    edge.tasks.shutdown().await;
}

impl Node {
    pub(super) fn on_demand(&mut self, url: &str) -> stream_relay::JobMonitor {
        let service = service(self, url, 100);
        let monitor = service.watch("source").unwrap();
        self.playback = yam_server::relay_playback(&service);
        self.tasks.start(|stop| service.run_until(stop));
        monitor
    }
}

#[tokio::test]
async fn repeated_local_subscriptions_do_not_keep_a_stalled_pull_alive() {
    use server_utils::auth::PlayIntent;

    let mut edge = Node::new();
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let monitor = edge.on_demand(&format!(
        "http://{}/input.flv",
        upstream.local_addr().unwrap()
    ));
    let id = stream("out");
    let subscribe = || {
        edge.playback.subscribe(
            &edge.center,
            PlayProtocol::HTTPFLV,
            PlayIntent {
                stream: id.clone(),
                options: Default::default(),
            },
            Default::default(),
            Default::default(),
        )
    };
    timeout(LIMIT, async {
        let first = subscribe();
        tokio::pin!(first);
        let (_stalled, _) = tokio::select! {
            _ = &mut first => panic!("no publication yet"),
            incoming = upstream.accept() => incoming.unwrap(),
        };
        let local = edge.publish("out").await;
        let first = first.await.unwrap();
        assert_eq!(first.publication(), local.key());
        assert_eq!(monitor.demand(), Some(0));
        // Keep the first viewer and add a new one more often than the 100ms idle limit.
        for _ in 0..10 {
            sleep(Duration::from_millis(25)).await;
            let extra = subscribe().await.unwrap();
            assert_eq!(extra.publication(), local.key());
            assert_eq!(monitor.demand(), Some(0));
            extra.close().await.unwrap();
        }
        assert_eq!(monitor.snapshot().phase, JobPhase::Dormant);
        assert_eq!(monitor.snapshot().attempts, 1);
        assert_eq!(edge.center.describe(&id).await.unwrap().subscriber_count, 1);
        first.close().await.unwrap();
        local.close().await.unwrap();
    })
    .await
    .unwrap();
    edge.tasks.shutdown().await;
}

#[tokio::test]
async fn http_flv_can_play_a_local_publisher_after_a_terminal_upstream_denial() {
    use httpflv_client::errors::HttpFlvClientError;
    let mut edge = Node::new();
    let viewer = Node::new();
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream_url = format!("http://{}/input.flv", upstream.local_addr().unwrap());
    let monitor = edge.on_demand(&upstream_url);
    let pull = Pull::try_new(&edge.serve("http", "out").await, stream("out")).unwrap();
    let deny = async {
        let (mut conn, _) = upstream.accept().await.unwrap();
        let mut request = [0; 1024];
        assert!(conn.read(&mut request).await.unwrap() > 0);
        conn.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    };
    let (first, ()) = timeout(LIMIT, async {
        tokio::join!(
            Box::pin(pull.run(&viewer.center, CancellationToken::new())),
            deny
        )
    })
    .await
    .unwrap();
    assert!(matches!(
        first,
        Err(RelayError::HttpFlv(
            HttpFlvClientError::UnexpectedHttpStatus { status: 503 }
        ))
    ));
    assert_eq!(monitor.snapshot().phase, JobPhase::Failed);
    let local = edge.publish("out").await;
    let stop = CancellationToken::new();
    super::supervised::feed_until(&local, async {
        let (played, ()) = tokio::join!(Box::pin(pull.run(&viewer.center, stop.clone())), async {
            viewer.verify_media().await;
            assert_eq!(monitor.demand(), Some(0));
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(monitor.snapshot().phase, JobPhase::Failed);
            stop.cancel();
        });
        assert_eq!(played.unwrap().end, SessionEnd::Stopped);
    })
    .await;
    local.close().await.unwrap();
    tokio::join!(edge.tasks.shutdown(), viewer.tasks.shutdown());
}

#[tokio::test]
async fn rtmp_flv_and_fmp4_share_one_upstream_until_the_last_body_drops() {
    let mut origin = Node::new();
    let mut edge = Node::new();
    let (a, b, c) = (Node::new(), Node::new(), Node::new());
    let url = origin.serve("rtmp", "in").await;
    let mut monitor = edge.on_demand(&url);
    let rtmp = Pull::try_new(&edge.serve("rtmp", "out").await, stream("out")).unwrap();
    let flv = Pull::try_new(&edge.serve("http", "out").await, stream("out")).unwrap();
    let fmp4 = Pull::try_with_options(
        &edge.serve("httpfmp4", "out").await,
        stream("out"),
        EndpointOptions {
            protocol: Some(Protocol::HttpFmp4),
            ..Default::default()
        },
    )
    .unwrap();
    let publisher = origin.publish("in").await;
    let first = CancellationToken::new();
    let rest = CancellationToken::new();
    assert_eq!(monitor.snapshot().attempts, 0);
    super::supervised::feed_until(&publisher, async {
        let check = async {
            tokio::join!(a.verify_media(), b.verify_media(), c.verify_media());
            assert_eq!(monitor.demand(), Some(3));
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(origin.ready("in").await.subscriber_count, 1);
            let generation = edge.ready("out").await;
            assert_eq!(generation.subscriber_count, 3);
            first.cancel();
            while monitor.demand() != Some(2) {
                sleep(Duration::from_millis(5)).await;
            }
            sleep(Duration::from_millis(150)).await;
            assert_eq!(edge.ready("out").await.key(), generation.key());
            tokio::join!(b.verify_media(), c.verify_media());
            rest.cancel();
            monitor
                .wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
            assert_eq!(monitor.demand(), Some(0));
            assert!(matches!(
                edge.center.describe(&stream("out")).await,
                Err(StreamCenterError::StreamNotFound(_))
            ));
        };
        let (rtmp, flv, fmp4, ()) = tokio::join!(
            Box::pin(rtmp.run(&a.center, first.clone())),
            Box::pin(flv.run(&b.center, rest.clone())),
            Box::pin(fmp4.run(&c.center, rest.clone())),
            check,
        );
        for result in [rtmp, flv, fmp4] {
            assert_eq!(result.unwrap().end, SessionEnd::Stopped);
        }
    })
    .await;
    publisher.close().await.unwrap();
    tokio::join!(
        origin.tasks.shutdown(),
        edge.tasks.shutdown(),
        a.tasks.shutdown(),
        b.tasks.shutdown(),
        c.tasks.shutdown()
    );
}

#[tokio::test]
async fn closing_an_rtsp_describe_cancels_only_that_waiter_before_the_open_timeout() {
    let mut edge = Node::new();
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut monitor = edge.on_demand(&format!(
        "rtmp://{}/live/stalled",
        upstream.local_addr().unwrap()
    ));
    let url = edge.serve("rtsp", "out").await;
    let dial = || async {
        let authority = url
            .strip_prefix("rtsp://")
            .unwrap()
            .split_once('/')
            .unwrap()
            .0;
        let mut peer = tokio::net::TcpStream::connect(authority).await.unwrap();
        peer.write_all(
            format!("DESCRIBE {url} RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        peer
    };
    timeout(Duration::from_secs(2), async {
        let second = dial().await;
        let (_stalled, _) = upstream.accept().await.unwrap();
        for bytes in [64, 16 * 1024, 16 * 1024 + 1] {
            let mut first = dial().await;
            while monitor.demand() != Some(2) {
                tokio::task::yield_now().await;
            }
            // FIN must remain observable even at the exact lookahead limit.
            let mut pipeline = b"OPTIONS * RTSP/1.0\r\nCSeq: 2\r\nUser-Agent: ".to_vec();
            pipeline.resize(bytes - 4, b'x');
            pipeline.extend_from_slice(b"\r\n\r\n");
            first.write_all(&pipeline).await.unwrap();
            drop(first);
            while monitor.demand() != Some(1) {
                tokio::task::yield_now().await;
            }
            assert_eq!(monitor.snapshot().phase, JobPhase::Connecting);
        }
        drop(second);
        monitor
            .wait_for(|s| s.phase == JobPhase::Dormant)
            .await
            .unwrap();
        assert_eq!(monitor.demand(), Some(0));
        assert_eq!(monitor.snapshot().attempts, 1);
    })
    .await
    .expect("RTSP disconnect must not wait for the five-second source deadline");
    edge.tasks.shutdown().await;
}

#[tokio::test]
async fn rtsp_and_whep_keep_the_same_live_source_across_negotiation() {
    let mut origin = Node::new();
    let mut edge = Node::new();
    let (rtsp_view, whep_view) = (Node::new(), Node::new());
    let url = origin.serve("rtsp", "in").await;
    let mut monitor = edge.on_demand(&url);
    let rtsp = Pull::try_new(&edge.serve("rtsp", "out").await, stream("out")).unwrap();
    let whep = Pull::try_with_options(
        &edge.serve("whep", "out").await,
        stream("out"),
        EndpointOptions {
            protocol: Some(Protocol::Whep),
            ..Default::default()
        },
    )
    .unwrap();
    let publisher = origin.publish("in").await;
    let stop = CancellationToken::new();
    let viewers = async {
        origin.ready("in").await;
        let verify = async {
            tokio::join!(
                rtsp_view.verify_tracks(AudioCodecCommon::OPUS),
                whep_view.verify_tracks(AudioCodecCommon::OPUS)
            );
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(monitor.demand(), Some(2));
            assert_eq!(origin.ready("in").await.subscriber_count, 1);
            assert_eq!(edge.ready("out").await.subscriber_count, 2);
            stop.cancel();
        };
        let (a, b, ()) = tokio::join!(
            Box::pin(async {
                rtsp.run(&rtsp_view.center, stop.clone())
                    .await
                    .expect("RTSP")
            }),
            Box::pin(async {
                whep.run(&whep_view.center, stop.clone())
                    .await
                    .expect("WHEP")
            }),
            verify,
        );
        assert_eq!(a.end, SessionEnd::Stopped);
        assert_eq!(b.end, SessionEnd::Stopped);
        monitor
            .wait_for(|s| s.phase == JobPhase::Dormant)
            .await
            .unwrap();
        assert_eq!(monitor.demand(), Some(0));
    };
    tokio::select! {
        _ = live::feed(&publisher, OpusConfig::default().into()) => unreachable!(),
        result = timeout(LIMIT, viewers) => result.unwrap(),
    }
    publisher.close().await.unwrap();
    tokio::join!(
        origin.tasks.shutdown(),
        edge.tasks.shutdown(),
        rtsp_view.tasks.shutdown(),
        whep_view.tasks.shutdown()
    );
}

#[tokio::test]
async fn hls_and_dash_share_one_upstream_until_the_packager_goes_idle() {
    let mut origin = Node::new();
    let mut edge = Node::new();
    let (a, b) = (Node::new(), Node::new());
    let url = origin.serve("rtmp", "in").await;
    let mut monitor = edge.on_demand(&url);
    let master = edge.serve("hls", "out").await;
    let base = master.strip_suffix("/hls/v1/live/out/master.m3u8").unwrap();
    let input = |url: &str, protocol| {
        Pull::try_with_options(
            url,
            stream("out"),
            EndpointOptions {
                protocol: Some(protocol),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let hls = input(&master, Protocol::Hls);
    let dash = input(
        &format!("{base}/dash/v1/live/out/manifest.mpd"),
        Protocol::Dash,
    );
    let publisher = origin.publish("in").await;
    let stop = CancellationToken::new();
    super::supervised::feed_until(&publisher, async {
        origin.ready("in").await;
        let verify = async {
            tokio::join!(a.verify_media(), b.verify_media());
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(origin.ready("in").await.subscriber_count, 1);
            assert_eq!(edge.ready("out").await.subscriber_count, 1);
            stop.cancel();
        };
        let (a, b, ()) = tokio::join!(
            Box::pin(async { hls.run(&a.center, stop.clone()).await.expect("HLS") }),
            Box::pin(async { dash.run(&b.center, stop.clone()).await.expect("DASH") }),
            verify,
        );
        assert_eq!(a.end, SessionEnd::Stopped);
        assert_eq!(b.end, SessionEnd::Stopped);
        // The HTTP requests ended. The shared segmenter still owns a live slot.
        assert_eq!(monitor.demand(), Some(1));
        monitor
            .wait_for(|s| s.phase == JobPhase::Dormant)
            .await
            .unwrap();
        assert_eq!(monitor.demand(), Some(0));
        assert!(matches!(
            edge.center.describe(&stream("out")).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
    })
    .await;
    publisher.close().await.unwrap();
    tokio::join!(
        origin.tasks.shutdown(),
        edge.tasks.shutdown(),
        a.tasks.shutdown(),
        b.tasks.shutdown()
    );
}

#[tokio::test]
async fn moq_underlays_share_one_pull_and_count_sessions_not_track_aliases() {
    let mut origin = Node::new();
    let mut edge = Node::new();
    let (quic_view, wt_view) = (Node::new(), Node::new());
    let url = origin.serve("rtmp", "in").await;
    let mut monitor = edge.on_demand(&url);
    let mut options = EndpointOptions {
        protocol: Some(Protocol::MoqQuic),
        ..Default::default()
    };
    let quic_url = edge.endpoint("moq-quic", "out", &mut options).await;
    let wt_url = quic_url.replacen("moqt://", "https://", 1);
    let quic = Pull::try_with_options(&quic_url, stream("out"), options.clone()).unwrap();
    options.protocol = Some(Protocol::MoqWt);
    let wt = Pull::try_with_options(&wt_url, stream("out"), options).unwrap();
    let publisher = origin.publish("in").await;
    let stop = CancellationToken::new();
    super::supervised::feed_until(&publisher, async {
        origin.ready("in").await;
        let verify = async {
            tokio::join!(quic_view.verify_media(), wt_view.verify_media());
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(monitor.demand(), Some(2));
            assert_eq!(origin.ready("in").await.subscriber_count, 1);
            assert_eq!(edge.ready("out").await.subscriber_count, 2);
            stop.cancel();
        };
        let (a, b, ()) = tokio::join!(
            Box::pin(async {
                quic.run(&quic_view.center, stop.clone())
                    .await
                    .expect("MoQ QUIC")
            }),
            Box::pin(async {
                wt.run(&wt_view.center, stop.clone())
                    .await
                    .expect("MoQ WebTransport")
            }),
            verify,
        );
        assert_eq!(a.end, SessionEnd::Stopped);
        assert_eq!(b.end, SessionEnd::Stopped);
        monitor
            .wait_for(|s| s.phase == JobPhase::Dormant)
            .await
            .unwrap();
        assert_eq!(monitor.demand(), Some(0));
        assert!(matches!(
            edge.center.describe(&stream("out")).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
        // The RTMP peer handles EOF on a separate event loop. Check that
        // side as well within feed_until's deadline.
        while origin.ready("in").await.subscriber_count != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    publisher.close().await.unwrap();
    tokio::join!(
        origin.tasks.shutdown(),
        edge.tasks.shutdown(),
        quic_view.tasks.shutdown(),
        wt_view.tasks.shutdown()
    );
}
