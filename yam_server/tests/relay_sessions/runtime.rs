//! Management uses only operator-approved routes. No protocol credentials
//! or socket ownership ever leave the service.
use media_event_dispatch::Dispatch;
use media_events::{EventKind, MediaEvent, Publisher};
use stream_relay::{
    Activation, ControlError, JobPhase, PlanError, RelayPlan, RelayService, Transfer,
};
use tokio::time::Instant;

use super::*;

fn assert_pull_lifecycle(
    inbox: &mut tokio::sync::mpsc::Receiver<std::sync::Arc<MediaEvent>>,
    monitor: &stream_relay::JobMonitor,
    deleted: bool,
) {
    let snapshot = monitor.snapshot();
    let publication = snapshot.publication.unwrap();
    let session = snapshot.session_id.unwrap();
    let mut phases = Vec::new();
    let mut published = 0;
    let mut unpublished = 0;
    let mut removed = 0;
    let mut bound = false;
    while let Ok(event) = inbox.try_recv() {
        match &*event {
            MediaEvent::RelayChanged {
                job,
                state,
                state_revision,
            } => {
                assert_eq!(state_revision.0, phases.len() as u64 + 1);
                assert_eq!(job.admitted_at, monitor.admitted_at);
                assert_eq!(job.id, monitor.id);
                assert_eq!(job.revision, monitor.revision);
                assert_eq!(job.local, monitor.local);
                assert_eq!(job.protocol, Protocol::Rtmp);
                if state.phase == JobPhase::Connecting && state.publication == Some(publication) {
                    assert_eq!(state.session_id, Some(session));
                    bound = true;
                }
                phases.push(state.phase);
            }
            MediaEvent::Published {
                key,
                publisher: Publisher::RelayPull(attempt),
                ..
            } => {
                assert_eq!(key.stream_id, monitor.local);
                assert_eq!(key.id, publication);
                assert_eq!(attempt.id, session);
                assert_eq!(attempt.job_revision, Some(monitor.revision));
                assert_eq!(attempt.protocol, Protocol::Rtmp);
                published += 1;
            }
            MediaEvent::Closing { key, .. } => assert_eq!(key.id, publication),
            MediaEvent::Unpublished { key, .. } => {
                assert_eq!(key.id, publication);
                unpublished += 1;
            }
            MediaEvent::RelayRemoved {
                id,
                revision,
                catalog_revision,
            } => {
                assert!(*catalog_revision > monitor.admitted_at);
                assert_eq!(id, &monitor.id);
                assert_eq!(*revision, monitor.revision);
                assert_eq!(phases.last(), Some(&JobPhase::Stopped));
                removed += 1;
            }
            _ => panic!("unexpected event {event:?}"),
        }
    }
    assert!(bound);
    assert_eq!(
        (published, unpublished, removed),
        (1, 1, usize::from(deleted))
    );
    assert_eq!(monitor.state().revision.0, phases.len() as u64);
    assert_eq!(monitor.state().value.phase, JobPhase::Stopped);
    assert_eq!(phases.first(), Some(&JobPhase::Pending));
    assert_eq!(phases.last(), Some(&JobPhase::Stopped));
    for phase in [JobPhase::Pending, JobPhase::Delivering, JobPhase::Stopped] {
        assert_eq!(
            phases.iter().filter(|p| **p == phase).count(),
            1,
            "{phases:?}"
        );
    }
}

fn deadline() -> Instant {
    Instant::now() + LIMIT
}

#[tokio::test(start_paused = true)]
async fn cancelled_push_claim_remains_attributable_without_counting_a_dial() {
    use media_events::Consumer;
    use stream_center::test_support;

    let mut dispatch = Dispatch::new();
    let (tx, mut inbox) = tokio::sync::mpsc::channel(16);
    let loss = dispatch.register([EventKind::Subscription, EventKind::Relay], tx);
    let events = dispatch.into_reporter();
    let node = Node::with_media_events(events.clone());
    let source = node.publish("in").await;
    let (proxy, mut requests) = test_support::channel();
    let push = Push::try_new(stream("in"), "rtmp://127.0.0.1:1/live/out").unwrap();
    let plan = RelayPlan::try_new(vec![("edge".into(), Transfer::Push(push))]).unwrap();
    let service = RelayService::with_media_events(proxy, plan, events);
    let handle = service.handle();
    let mut monitor = service.watch("edge").unwrap();
    let revision = monitor.revision;
    let shutdown = CancellationToken::new();
    let check = async {
        let request = requests.recv().await.unwrap();
        assert_eq!(monitor.snapshot().phase, JobPhase::Waiting);
        // Hold the submitted command until cancellation has won the race.
        let (stopped, ()) = tokio::join!(handle.stop("edge", revision, deadline()), async {
            monitor
                .wait_for(|s| s.phase == JobPhase::Releasing)
                .await
                .unwrap();
            test_support::forward(&node.center, request).unwrap();
        });
        let stopped = stopped.unwrap().snapshot();
        assert_eq!(stopped.phase, JobPhase::Stopped);
        assert_eq!(stopped.attempts, 0);
        assert_eq!(
            node.center
                .describe(&stream("in"))
                .await
                .unwrap()
                .subscriber_count,
            0
        );
        let mut phases = Vec::new();
        let mut subscribed = None;
        let mut released = None;
        while let Ok(event) = inbox.try_recv() {
            match &*event {
                MediaEvent::RelayChanged { job, state, .. } => {
                    assert_eq!(job.revision, revision);
                    assert!(state.session_id.is_none());
                    phases.push(state.phase);
                }
                MediaEvent::Subscribed {
                    key,
                    id,
                    consumer: Consumer::RelayPush(attempt),
                    count,
                    ..
                } => {
                    assert_eq!(key, source.key());
                    assert_eq!(*count, 1);
                    assert_eq!(attempt.job_revision, Some(revision));
                    assert_eq!(attempt.protocol, Protocol::Rtmp);
                    assert!(subscribed.replace(*id).is_none());
                }
                MediaEvent::Unsubscribed { key, id, count, .. } => {
                    assert_eq!(key, source.key());
                    assert_eq!(*count, 0);
                    assert_eq!(subscribed, Some(*id));
                    assert!(released.replace(*id).is_none());
                }
                _ => panic!("unexpected event {event:?}"),
            }
        }
        use JobPhase::*;
        assert_eq!(phases, [Pending, Waiting, Releasing, Stopped]);
        assert!(subscribed.is_some());
        assert_eq!(subscribed, released);
        assert_eq!(loss.pending(), 0);
        shutdown.cancel();
    };
    let (result, ()) = timeout(LIMIT, async {
        tokio::join!(service.run_until(shutdown.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    source.close().await.unwrap();
    node.tasks.shutdown().await;
}

#[tokio::test]
async fn dynamic_pull_is_idempotent_releases_before_ack_and_ignores_stale_commands() {
    let mut origin = Node::new();
    let mut dispatch = Dispatch::new();
    let (tx, mut inbox) = tokio::sync::mpsc::channel(32);
    let loss = dispatch.register([EventKind::Publication, EventKind::Relay], tx);
    let events = dispatch.into_reporter();
    let edge = Node::with_media_events(events.clone());
    let url = origin.serve("rtmp", "in").await;
    let pull = Transfer::Pull(Pull::try_new(&url, stream("out")).unwrap());
    let plan = RelayPlan::try_with_activation(vec![
        ("camera".into(), pull.clone(), Activation::Manual),
        ("alternate".into(), pull, Activation::Manual),
    ])
    .unwrap();
    let service = RelayService::with_media_events(edge.center.clone(), plan, events);
    let handle = service.handle();
    let shutdown = CancellationToken::new();
    let check = async {
        let reader = handle.reader();
        assert_eq!(reader.jobs().revision.0, 0);
        assert!(reader.jobs().value.is_empty());
        assert!(handle.monitors().is_empty());
        assert!(matches!(
            handle.create("a", "missing", deadline()).await,
            Err(ControlError::UnknownTemplate)
        ));
        assert!(matches!(
            handle.create("a", "camera", Instant::now()).await,
            Err(ControlError::Expired)
        ));
        let source = origin.publish("in").await;
        let (a, b) = tokio::join!(
            handle.create("a", "camera", deadline()),
            handle.create("a", "camera", deadline())
        );
        let mut first = a.unwrap();
        assert_eq!(b.unwrap().revision, first.revision);
        assert_eq!(reader.jobs().revision.0, 1);
        assert_eq!(first.admitted_at, reader.jobs().revision);
        assert_eq!(reader.watch("a").unwrap().revision, first.revision);
        assert_eq!(first.template.as_deref(), Some("camera"));
        assert!(matches!(
            handle.create("a", "alternate", deadline()).await,
            Err(ControlError::Conflict)
        ));
        assert!(matches!(
            handle.create("b", "alternate", deadline()).await,
            Err(ControlError::Plan(PlanError::DuplicateSource))
        ));
        assert_eq!(handle.monitors().len(), 1);
        super::supervised::feed_until(&source, async {
            edge.verify_media().await;
            assert_eq!(origin.ready("in").await.subscriber_count, 1);
            let (l, r) = tokio::join!(
                handle.stop("a", first.revision, deadline()),
                handle.stop("a", first.revision, deadline())
            );
            for end in [l, r] {
                assert_eq!(end.unwrap().snapshot().phase, JobPhase::Stopped);
            }
            assert!(matches!(
                timeout(
                    Duration::from_millis(200),
                    first.wait_for(|s| { s.phase == JobPhase::Delivering })
                )
                .await
                .expect("stopped revision never delivers again"),
                Err(stream_relay::JobWaitError::Terminated(JobPhase::Stopped))
            ));
            assert!(matches!(
                edge.center.describe(&stream("out")).await,
                Err(StreamCenterError::StreamNotFound(_))
            ));
            assert_pull_lifecycle(&mut inbox, &first, false);
            let restart = handle.start("a", first.revision, deadline()).await.unwrap();
            assert_ne!(restart.revision, first.revision);
            assert_eq!(reader.jobs().revision.0, 2);
            assert_eq!(restart.admitted_at, reader.jobs().revision);
            assert!(matches!(
                handle.delete("a", first.revision, deadline()).await,
                Err(ControlError::Stale)
            ));
            edge.verify_media().await;
            assert_ne!(restart.snapshot().publication, first.snapshot().publication);
            handle
                .delete("a", restart.revision, deadline())
                .await
                .unwrap();
            assert!(handle.watch("a").is_none());
            assert!(reader.watch("a").is_none());
            assert_eq!(reader.jobs().revision.0, 3);
            assert_pull_lifecycle(&mut inbox, &restart, true);
            let replacement = handle.create("a", "alternate", deadline()).await.unwrap();
            assert_eq!(replacement.template.as_deref(), Some("alternate"));
            assert_ne!(replacement.revision, restart.revision);
            assert_eq!(replacement.admitted_at.0, 4);
            assert!(matches!(
                handle.stop("a", restart.revision, deadline()).await,
                Err(ControlError::Stale)
            ));
            edge.verify_media().await;
            handle
                .delete("a", replacement.revision, deadline())
                .await
                .unwrap();
            assert_pull_lifecycle(&mut inbox, &replacement, true);
            assert_eq!(reader.jobs().revision.0, 5);
            assert!(reader.jobs().value.is_empty());
            assert_eq!(loss.pending(), 0);
            let reused = edge.publish("out").await;
            reused.close().await.unwrap();
        })
        .await;
        source.close().await.unwrap();
        shutdown.cancel();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(shutdown.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    assert!(matches!(
        handle.create("a", "camera", deadline()).await,
        Err(ControlError::Closed)
    ));
    tokio::join!(origin.tasks.shutdown(), edge.tasks.shutdown());
}

#[tokio::test]
async fn deleting_a_slow_output_does_not_interrupt_a_configured_sibling() {
    let source = Node::new();
    let mut edge = Node::new();
    let target = edge.serve("rtmp", "out").await;
    let blocked = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let stalled = format!("rtmp://{}/live/stalled", blocked.local_addr().unwrap());
    let push = |url: &str| Transfer::Push(Push::try_new(stream("in"), url).unwrap());
    let plan = RelayPlan::try_with_activation(vec![
        ("healthy".into(), push(&target), Activation::Always),
        ("slow".into(), push(&stalled), Activation::Manual),
        (
            "loop".into(),
            Transfer::Pull(Pull::try_new(&target, stream("in")).unwrap()),
            Activation::Manual,
        ),
    ])
    .unwrap();
    let service = RelayService::new(source.center.clone(), plan);
    let handle = service.handle();
    let shutdown = CancellationToken::new();
    let check = async {
        let good = handle.watch("healthy").unwrap();
        assert!(matches!(
            handle.delete("healthy", good.revision, deadline()).await,
            Err(ControlError::Configured)
        ));
        assert!(matches!(
            handle.create("loop", "loop", deadline()).await,
            Err(ControlError::Plan(PlanError::Cycle))
        ));
        let publisher = source.publish("in").await;
        super::supervised::feed_until(&publisher, async {
            edge.verify_media().await;
            let session = good.snapshot().session_id.unwrap();
            let slow = handle.create("other", "slow", deadline()).await.unwrap();
            let (_socket, _) = blocked.accept().await.unwrap();
            assert_eq!(source.ready("in").await.subscriber_count, 2);
            handle
                .delete("other", slow.revision, deadline())
                .await
                .unwrap();
            assert_eq!(source.ready("in").await.subscriber_count, 1);
            edge.verify_media().await;
            assert_eq!(good.snapshot().session_id, Some(session));
        })
        .await;
        publisher.close().await.unwrap();
        shutdown.cancel();
    };
    let (result, ()) = timeout(LIMIT * 2, async {
        tokio::join!(service.run_until(shutdown.clone()), check)
    })
    .await
    .unwrap();
    result.unwrap();
    tokio::join!(source.tasks.shutdown(), edge.tasks.shutdown());
}
