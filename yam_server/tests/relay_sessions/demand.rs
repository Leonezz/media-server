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
    RelayService::new(edge.center.clone(), demand_plan(url, idle_ms))
}

fn demand_plan(url: &str, idle_ms: u64) -> RelayPlan {
    let pull = Pull::try_new(url, stream("out")).unwrap();
    RelayPlan::try_with_activation(vec![(
        "source".into(),
        Transfer::Pull(pull),
        Activation::OnDemand,
    )])
    .unwrap()
    .try_with_idle_timeout(Duration::from_millis(idle_ms))
    .unwrap()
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
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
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
    use media_events::{EventKind, MediaEvent};
    let mut dispatch = media_event_dispatch::Dispatch::new();
    let (tx, mut inbox) = tokio::sync::mpsc::channel(16);
    let loss = dispatch.register([EventKind::Relay], tx);
    let service = RelayService::with_media_events(
        edge.center.clone(),
        demand_plan(&url, 250),
        dispatch.into_reporter(),
    );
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
            // A hundred interests share one delivery. The idle transition
            // must clear both the attempt and its generation from the view.
            let mut transitions = Vec::new();
            while let Ok(event) = inbox.try_recv() {
                let MediaEvent::RelayChanged { job, state, .. } = &*event else {
                    panic!("configured job removed");
                };
                assert_eq!(job.revision, monitor.revision);
                if state.phase == JobPhase::Dormant {
                    assert_eq!((state.session_id, state.publication), (None, None));
                    transitions.push(JobPhase::Dormant);
                } else if state.phase == JobPhase::Delivering {
                    assert_eq!(state.publication, Some(first.id));
                    assert!(state.session_id.is_some());
                    transitions.push(JobPhase::Delivering);
                }
            }
            assert_eq!(
                transitions,
                [JobPhase::Dormant, JobPhase::Delivering, JobPhase::Dormant]
            );
            assert_eq!(loss.pending(), 0);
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
async fn a_queued_local_probe_cannot_trigger_a_retry_during_backoff() {
    let edge = Node::new();
    let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/input.flv", upstream.local_addr().unwrap());
    let relay = service(&edge, &url, 1600);
    let mut monitor = relay.watch("source").unwrap();
    let demand = relay.demand();
    let stop = CancellationToken::new();
    let check = async {
        let id = stream("out");
        let first = demand.acquire(&id, TrackSelection::Auto);
        tokio::pin!(first);
        let (mut peer, _) = tokio::select! {
            _ = &mut first => panic!("unexpected source before the first dial"),
            incoming = upstream.accept() => incoming.unwrap(),
        };
        let mut head = [0; 1024];
        assert!(peer.read(&mut head).await.unwrap() > 0);
        peer.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
        drop(peer);
        let retry_at = monitor
            .wait_for(|s| s.phase == JobPhase::Backoff)
            .await
            .unwrap()
            .retry_at
            .unwrap();
        let local = edge.publish("out").await;
        assert_eq!(first.await.unwrap().unwrap().key(), local.key());
        assert_eq!(monitor.demand(), Some(0));

        // Block the local inspection across the real retry timer. Neither
        // occupying a registration slot nor queueing for one is live demand.
        let mut slots = Vec::new();
        for _ in 0..16 {
            slots.push(demand.registration(&id).unwrap().await.unwrap());
        }
        let next = demand.acquire(&id, TrackSelection::Auto);
        tokio::pin!(next);
        assert!(futures::poll!(&mut next).is_pending());
        assert_eq!(monitor.demand(), Some(0));
        tokio::select! {
            _ = &mut next => panic!("local inspection bypassed registration capacity"),
            _ = upstream.accept() => panic!("queued inspection redialed the upstream"),
            _ = tokio::time::sleep_until(retry_at + Duration::from_millis(100)) => {}
        }
        assert_eq!(monitor.snapshot().attempts, 1);
        drop(slots);
        assert_eq!(next.await.unwrap().unwrap().key(), local.key());
        assert_eq!(monitor.demand(), Some(0));
        local.close().await.unwrap();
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

#[tokio::test]
async fn one_hundred_cold_viewers_can_all_register_on_the_same_generation() {
    use futures::future::join_all;
    use server_utils::auth::PlayIntent;
    use stream_center::stream_center::CenterLimits;

    let (mut origin, mut edge) = (Node::new(), Node::new());
    let mut monitor = edge.on_demand(&origin.serve("rtmp", "in").await);
    let publisher = origin.publish("in").await;
    super::supervised::feed_until(&publisher, async {
        origin.ready("in").await;
        // All waiters observe the same first keyframe. Their Subscribe
        // commands must not overwhelm the per-source control queue.
        let open = || {
            edge.playback.subscribe(
                &edge.center,
                PlayProtocol::RTMP,
                PlayIntent {
                    stream: stream("out"),
                    options: Default::default(),
                },
                Default::default(),
                Default::default(),
            )
        };
        let mut subscriptions = join_all((0..100).map(|_| open()))
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("simultaneous live registrations");
        let desc = edge.ready("out").await;
        assert_eq!(desc.subscriber_count, 100);
        assert!(subscriptions.iter().all(|s| s.publication() == &desc.key()));
        assert_eq!(monitor.demand(), Some(100));
        assert_eq!(monitor.snapshot().attempts, 1);
        assert_eq!(origin.ready("in").await.subscriber_count, 1);

        // A short queue absorbs a burst. It must not bypass the actual
        // subscription limit, leak interest on refusal, or delay cleanup.
        let limit = CenterLimits::default().subscriptions_per_source;
        for result in join_all((subscriptions.len()..limit).map(|_| open())).await {
            subscriptions.push(result.unwrap());
        }
        assert!(matches!(open().await, Err(StreamCenterError::Busy)));
        assert_eq!(monitor.demand(), Some(limit));
        subscriptions.pop().unwrap().close().await.unwrap();
        assert_eq!(monitor.demand(), Some(limit - 1));
        let replacement = open().await.unwrap();
        assert_eq!(replacement.publication(), &desc.key());
        replacement.close().await.unwrap();
        assert_eq!(monitor.snapshot().attempts, 1);
        for viewer in subscriptions {
            viewer.close().await.unwrap();
        }
        monitor
            .wait_for(|s| s.phase == JobPhase::Dormant)
            .await
            .unwrap();
        assert_eq!(monitor.demand(), Some(0));
    })
    .await;
    publisher.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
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

async fn send_describe(url: &str) -> tokio::net::TcpStream {
    let authority = url
        .strip_prefix("rtsp://")
        .unwrap()
        .split_once('/')
        .unwrap()
        .0;
    let mut peer = tokio::net::TcpStream::connect(authority).await.unwrap();
    peer.write_all(
        format!("DESCRIBE {url} RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n").as_bytes(),
    )
    .await
    .unwrap();
    peer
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
    timeout(Duration::from_secs(2), async {
        let second = send_describe(&url).await;
        let (_stalled, _) = upstream.accept().await.unwrap();
        for bytes in [64, 16 * 1024, 16 * 1024 + 1] {
            let mut first = send_describe(&url).await;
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
async fn single_track_whep_waits_past_discovery_for_the_requested_rtmp_track() {
    use client_utils::http::{HttpMethod, HttpRequest};
    use webrtc_server::{
        cert::ServerCertificate,
        negotiate::{WhepClientOfferParams, apply_client_offer_answer, build_whep_client_offer},
    };

    for first in [TrackSelection::AudioOnly, TrackSelection::VideoOnly] {
        let mut origin = Node::new();
        let mut edge = Node::new();
        let url = origin.serve("rtmp", "in").await;
        let mut monitor = edge.on_demand(&url);
        let endpoint = edge.serve("whep", "out").await;
        let (port, path) = endpoint
            .strip_prefix("http://127.0.0.1:")
            .unwrap()
            .split_once('/')
            .unwrap();
        let port = port.parse().unwrap();
        let publisher = origin.publish("in").await;
        let mut offer = build_whep_client_offer(WhepClientOfferParams {
            local_ufrag: "viewerIce",
            local_pwd: "viewerPassword1234567890123",
            cert_fingerprint: &ServerCertificate::generate().unwrap().sha256_fingerprint,
            local_candidates: &[],
            want_video: !first.video(),
            want_audio: !first.audio(),
            preferred_video_codec: None,
            enable_trickle: true,
        })
        .unwrap();
        let post = HttpRequest::new(HttpMethod::Post, format!("/{path}"))
            .with_header("Content-Type", "application/sdp")
            .with_body(offer.local_sdp.clone());
        let response = loopback::exchange(port, post);
        tokio::pin!(response);
        let mut ts = 0;
        let initial = async {
            // Observe the other track at the edge, then let the full Auto
            // discovery interval elapse without a compatible sample.
            monitor
                .wait_for(|s| s.phase == JobPhase::Delivering)
                .await
                .unwrap();
            let seen = edge
                .playback
                .acquire(&stream("out"), first)
                .await
                .unwrap()
                .unwrap();
            let key = seen.key().clone();
            let applied = seen.tracks().unwrap().current().unwrap();
            assert_eq!(applied.audio_sample.is_some(), first.audio());
            assert_eq!(applied.video_key.is_some(), first.video());
            drop(seen);
            sleep(Duration::from_millis(300)).await;
            assert_eq!(monitor.demand(), Some(1));
            assert_eq!(
                edge.center
                    .describe(&stream("out"))
                    .await
                    .unwrap()
                    .subscriber_count,
                0
            );
            key
        };
        let key = tokio::select! {
            _ = live::feed_tracks(&publisher, OpusConfig::default().into(), first, &mut ts) => unreachable!(),
            (head, _) = &mut response => panic!("early WHEP status {} after {first:?}", head.status),
            key = initial => key,
        };
        let (head, body) = tokio::select! {
            _ = live::feed_tracks(&publisher, OpusConfig::default().into(), TrackSelection::Auto, &mut ts) => unreachable!(),
            reply = &mut response => reply,
        };
        assert_eq!(head.status, 201, "first={first:?}");
        apply_client_offer_answer(&mut offer, &body).unwrap();
        assert_eq!(offer.video.is_some(), !first.video());
        assert_eq!(offer.audio.is_some(), !first.audio());
        let desc = edge.center.describe(&stream("out")).await.unwrap();
        assert_eq!(desc.key(), key);
        assert_eq!(desc.subscriber_count, 1);
        assert_eq!(monitor.snapshot().attempts, 1);
        let location = head.location().unwrap().unwrap();
        let mut delete = HttpRequest::new(HttpMethod::Delete, location);
        if let Some(token) = head.header("whep-resource-token") {
            delete = delete.with_header("Authorization", format!("Bearer {token}"));
        }
        let (deleted, _) = loopback::exchange(port, delete).await;
        assert_eq!(deleted.status, 200);
        timeout(LIMIT, monitor.wait_for(|s| s.phase == JobPhase::Dormant))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(monitor.demand(), Some(0));
        publisher.close().await.unwrap();
        tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
    }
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
async fn full_manifest_requests_cannot_extend_an_existing_pull_idle_deadline() {
    use super::supervised::feed_until;
    use client_utils::http::{HttpMethod, HttpRequest};
    use http_server::sessions::cmaf_packager::CmafPackagerConfig;

    let mut origin = Node::new();
    let mut edge = Node::new();
    let upstream = origin.serve("rtmp", "in").await;
    let relay = service(&edge, &upstream, 500);
    let monitor = relay.watch("source").unwrap();
    edge.playback = yam_server::relay_playback(&relay);
    edge.tasks.start(|stop| relay.run_until(stop));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = HttpServer::try_new(
        listener,
        edge.center.clone(),
        None,
        AdmissionService::local_development(),
    )
    .unwrap()
    .with_cmaf_packager_config(
        CmafPackagerConfig::builder()
            .max_packagers(1)
            .build()
            .unwrap(),
    )
    .with_playback(edge.playback.clone());
    edge.tasks.start(|stop| server.run_until(stop));
    let upstream = origin.publish("in").await;
    let other = edge.publish("other").await;
    let check = async {
        let get = |path| loopback::exchange(port, HttpRequest::new(HttpMethod::Get, path));
        origin.ready("in").await;
        edge.ready("other").await;
        assert_eq!(get("/hls/v1/live/other/index.m3u8").await.0.status, 200);
        let last = edge
            .playback
            .acquire(&stream("out"), TrackSelection::VideoOnly)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(monitor.demand(), Some(1));
        drop(last);
        let paths = [
            "/hls/v1/live/out/master.m3u8",
            "/hls/v1/live/out/index.m3u8",
            "/dash/v1/live/out/manifest.mpd",
        ];
        timeout(Duration::from_secs(2), async {
            let mut rejected = 0;
            while monitor.snapshot().phase != JobPhase::Dormant {
                let (head, _) = get(paths[rejected % paths.len()]).await;
                assert_eq!(head.status, 503);
                assert_eq!(monitor.demand(), Some(0));
                rejected += 1;
                sleep(Duration::from_millis(25)).await;
            }
            assert!(rejected >= paths.len());
        })
        .await
        .expect("failed manifests renewed the relay idle deadline");
        assert_eq!(monitor.snapshot().attempts, 1);
        assert!(matches!(
            edge.center.describe(&stream("out")).await,
            Err(StreamCenterError::StreamNotFound(_))
        ));
        assert_eq!(get("/hls/v1/live/other/index.m3u8").await.0.status, 200);
    };
    feed_until(&upstream, feed_until(&other, check)).await;
    upstream.close().await.unwrap();
    other.close().await.unwrap();
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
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
    let quic_stop = CancellationToken::new();
    let wt_stop = CancellationToken::new();
    super::supervised::feed_until(&publisher, async {
        origin.ready("in").await;
        let verify = async {
            tokio::join!(quic_view.verify_media(), wt_view.verify_media());
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(monitor.demand(), Some(2));
            assert_eq!(origin.ready("in").await.subscriber_count, 1);
            // Both sessions read one MoQ timeline, but each holds its own demand lease.
            assert_eq!(edge.ready("out").await.subscriber_count, 1);
            quic_stop.cancel();
            while monitor.demand() != Some(1) {
                sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(monitor.snapshot().attempts, 1);
            assert_eq!(edge.ready("out").await.subscriber_count, 1);
            wt_stop.cancel();
        };
        let (a, b, ()) = tokio::join!(
            Box::pin(async {
                quic.run(&quic_view.center, quic_stop.clone())
                    .await
                    .expect("MoQ QUIC")
            }),
            Box::pin(async {
                wt.run(&wt_view.center, wt_stop.clone())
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

#[tokio::test]
async fn old_rtsp_description_cannot_keep_a_republished_cascade_alive() {
    use futures::StreamExt;
    use rtsp_formats::{RtspMessage, RtspMessageFramed, consts::status::RtspStatus};
    use tokio_util::codec::Framed;

    async fn describe(url: &str) -> Framed<tokio::net::TcpStream, RtspMessageFramed> {
        let mut peer = Framed::new(send_describe(url).await, RtspMessageFramed::default());
        let RtspMessage::Response(reply) = peer.next().await.unwrap().unwrap() else {
            panic!("expected RTSP DESCRIBE response");
        };
        assert_eq!(reply.status(), RtspStatus::OK);
        assert_eq!(reply.headers().cseq(), Some(1));
        peer
    }

    let (mut origin, mut middle, mut edge) = (Node::new(), Node::new(), Node::new());
    let mut parent = middle.on_demand(&origin.serve("rtmp", "in").await);
    let mut leaf = edge.on_demand(&middle.serve("rtmp", "out").await);
    let url = edge.serve("rtsp", "out").await;
    let first = origin.publish("in").await;
    let mut stale = super::supervised::feed_until(&first, describe(&url)).await;
    let old_edge = leaf.snapshot().publication.unwrap();
    let old_middle = parent.snapshot().publication.unwrap();
    assert_eq!(leaf.demand(), Some(1));
    assert_eq!(parent.demand(), Some(1));
    // The viewer has not sent PLAY or closed its control connection. EOS
    // must invalidate its interest at both hops without a speculative redial.
    first.close().await.unwrap();
    timeout(LIMIT, async {
        for job in [&mut leaf, &mut parent] {
            job.wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
            assert_eq!(job.snapshot().attempts, 1);
            assert_eq!(job.demand(), Some(0));
        }
    })
    .await
    .unwrap();

    let fresh = origin.publish("in").await;
    super::supervised::feed_until(&fresh, async {
        let current = describe(&url).await;
        assert_ne!(leaf.snapshot().publication.unwrap(), old_edge);
        assert_ne!(parent.snapshot().publication.unwrap(), old_middle);
        assert_eq!(leaf.demand(), Some(1));
        assert_eq!(origin.ready("in").await.subscriber_count, 1);
        drop(current);
        for job in [&mut leaf, &mut parent] {
            job.wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
            assert_eq!(job.snapshot().attempts, 2);
            assert_eq!(job.demand(), Some(0));
        }
        while origin.ready("in").await.subscriber_count != 0 {
            sleep(Duration::from_millis(5)).await;
        }
        // Prove the first control connection outlived the second generation.
        stale
            .get_mut()
            .write_all(b"OPTIONS * RTSP/1.0\r\nCSeq: 2\r\n\r\n")
            .await
            .unwrap();
        let RtspMessage::Response(reply) = stale.next().await.unwrap().unwrap() else {
            panic!("expected RTSP OPTIONS response");
        };
        assert_eq!(reply.status(), RtspStatus::OK);
        assert_eq!(reply.headers().cseq(), Some(2));
        assert_eq!(leaf.snapshot().attempts, 2);
    })
    .await;
    drop(stale);
    fresh.close().await.unwrap();
    tokio::join!(
        origin.tasks.shutdown(),
        middle.tasks.shutdown(),
        edge.tasks.shutdown()
    );
}

// The middle node sees only its own source and subscribers. The complete
// topology is chosen here by the test, outside of all three relay owners.
#[tokio::test]
async fn a_rejoining_edge_reuses_the_parent_until_both_branches_go_idle() {
    fn play_until<T>(
        pull: &Pull,
        viewer: &Node,
        check: impl Future<Output = T>,
    ) -> impl Future<Output = T> {
        // Nested branches must not inline all of their protocol futures on
        // the test thread's stack. Always await release before reusing a name.
        let check = Box::pin(check);
        async move {
            let stop = CancellationToken::new();
            let (result, value) =
                tokio::join!(Box::pin(pull.run(&viewer.center, stop.clone())), async {
                    let value = check.await;
                    stop.cancel();
                    value
                });
            assert_eq!(result.unwrap().end, SessionEnd::Stopped);
            value
        }
    }

    let (mut origin, mut middle) = (Node::new(), Node::new());
    let (mut left, mut right) = (Node::new(), Node::new());
    let (a, b) = (Node::new(), Node::new());
    let mut parent = middle.on_demand(&origin.serve("rtmp", "in").await);
    let shared = middle.serve("rtmp", "out").await;
    let mut left_job = left.on_demand(&shared);
    let mut right_job = right.on_demand(&shared);
    let flv = Pull::try_new(&left.serve("http", "out").await, stream("out")).unwrap();
    let rtmp = Pull::try_new(&right.serve("rtmp", "out").await, stream("out")).unwrap();
    let publisher = origin.publish("in").await;

    super::supervised::feed_until(&publisher, async {
        origin.ready("in").await;
        for job in [&parent, &left_job, &right_job] {
            assert_eq!(job.snapshot().attempts, 0);
            assert_eq!(job.demand(), Some(0));
        }
        let original = play_until(&rtmp, &b, async {
            let (root, old_left, sibling) = play_until(&flv, &a, async {
                tokio::join!(a.verify_media(), b.verify_media());
                let root = middle.ready("out").await;
                assert_eq!(root.subscriber_count, 2);
                assert_eq!(parent.demand(), Some(2));
                assert_eq!(parent.snapshot().attempts, 1);
                assert_eq!(origin.ready("in").await.subscriber_count, 1);
                (
                    root.key(),
                    left.ready("out").await.key(),
                    right.ready("out").await.key(),
                )
            })
            .await;

            left_job
                .wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
            while parent.demand() != Some(1) {
                sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(left_job.demand(), Some(0));
            assert!(matches!(
                left.center.describe(&stream("out")).await,
                Err(StreamCenterError::StreamNotFound(_))
            ));
            b.verify_media().await;
            assert_eq!(right.ready("out").await.key(), sibling);

            play_until(&flv, &a, async {
                tokio::join!(a.verify_media(), b.verify_media());
                assert_ne!(left.ready("out").await.key(), old_left);
                assert_eq!(right.ready("out").await.key(), sibling);
                assert_eq!(middle.ready("out").await.key(), root);
                assert_eq!(parent.demand(), Some(2));
                assert_eq!(parent.snapshot().attempts, 1);
                assert_eq!(left_job.snapshot().attempts, 2);
                assert_eq!(right_job.snapshot().attempts, 1);
                assert_eq!(origin.ready("in").await.subscriber_count, 1);
            })
            .await;
            root
        })
        .await;
        for job in [&mut left_job, &mut right_job, &mut parent] {
            job.wait_for(|s| s.phase == JobPhase::Dormant)
                .await
                .unwrap();
            assert_eq!(job.demand(), Some(0));
        }
        while origin.ready("in").await.subscriber_count != 0 {
            sleep(Duration::from_millis(10)).await;
        }

        // Once the whole path has drained, only the requested branch and
        // the common parent may start a new generation.
        play_until(&rtmp, &b, async {
            b.verify_media().await;
            assert_ne!(middle.ready("out").await.key(), original);
            assert_eq!(parent.snapshot().attempts, 2);
            assert_eq!(parent.demand(), Some(1));
            assert_eq!(right_job.snapshot().attempts, 2);
            assert_eq!(left_job.snapshot().phase, JobPhase::Dormant);
            assert_eq!(left_job.snapshot().attempts, 2);
        })
        .await;
        parent
            .wait_for(|s| s.phase == JobPhase::Dormant)
            .await
            .unwrap();
        assert_eq!(parent.demand(), Some(0));
    })
    .await;
    publisher.close().await.unwrap();
    tokio::join!(
        origin.tasks.shutdown(),
        middle.tasks.shutdown(),
        left.tasks.shutdown(),
        right.tasks.shutdown(),
        a.tasks.shutdown(),
        b.tasks.shutdown()
    );
}
