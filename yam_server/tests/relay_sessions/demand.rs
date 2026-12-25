//! Demand owns an interest, not the publication. Exercise cancellation and
//! replacement against separate centers and a real upstream connection.
use stream_relay::{
    Activation, ControlError, DemandError, JobPhase, RelayPlan, RelayService, Transfer,
};
use stream_types::TrackSelection;
use tokio::{task::JoinSet, time::Instant};

use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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
