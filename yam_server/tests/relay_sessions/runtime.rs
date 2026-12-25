//! Management uses only operator-approved routes. No protocol credentials
//! or socket ownership ever leave the service.
use stream_relay::{
    Activation, ControlError, JobPhase, PlanError, RelayPlan, RelayService, Transfer,
};
use tokio::time::Instant;

use super::*;

fn deadline() -> Instant {
    Instant::now() + LIMIT
}

#[tokio::test]
async fn dynamic_pull_is_idempotent_releases_before_ack_and_ignores_stale_commands() {
    let mut origin = Node::new();
    let edge = Node::new();
    let url = origin.serve("rtmp", "in").await;
    let pull = Transfer::Pull(Pull::try_new(&url, stream("out")).unwrap());
    let plan = RelayPlan::try_with_activation(vec![
        ("camera".into(), pull.clone(), Activation::Manual),
        ("alternate".into(), pull, Activation::Manual),
    ])
    .unwrap();
    let service = RelayService::new(edge.center.clone(), plan);
    let handle = service.handle();
    let shutdown = CancellationToken::new();
    let check = async {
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
            let restart = handle.start("a", first.revision, deadline()).await.unwrap();
            assert_ne!(restart.revision, first.revision);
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
            let replacement = handle.create("a", "alternate", deadline()).await.unwrap();
            assert_eq!(replacement.template.as_deref(), Some("alternate"));
            assert_ne!(replacement.revision, restart.revision);
            assert!(matches!(
                handle.stop("a", restart.revision, deadline()).await,
                Err(ControlError::Stale)
            ));
            edge.verify_media().await;
            handle
                .delete("a", replacement.revision, deadline())
                .await
                .unwrap();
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
