use std::time::Duration;

use media_events::{PublicationEnd, ServerState, StateRevision, Versioned};
use stream_types::{PublicationId, PublicationKey, StreamIdentifier};
use tokio::time::timeout;
use uuid::Uuid;

use super::*;

fn key() -> PublicationKey {
    PublicationKey {
        stream_id: StreamIdentifier::new("live".into(), "cam".into()).unwrap(),
        id: PublicationId::from(Uuid::from_u128(1)),
    }
}

#[test]
fn no_receiving_slot_means_no_construction() {
    let unreachable = || panic!("building an undeliverable event");
    Reporter::default().send(EventKind::Server, unreachable);
    Dispatch::new()
        .into_reporter()
        .send(EventKind::Server, unreachable);

    let mut dispatch = Dispatch::new();
    let (tx, mut inbox) = mpsc::channel(1);
    let mut loss = dispatch.register([EventKind::Server], tx);
    let events = dispatch.into_reporter();
    let mut revision = StateRevision::default();
    events.send(EventKind::Relay, unreachable);
    events.commit(&mut revision).server(ServerState::Ready);
    events.send(EventKind::Server, unreachable);
    assert_eq!(loss.take(), 1);
    assert_eq!(
        *inbox.try_recv().unwrap(),
        MediaEvent::Server(Versioned {
            revision: StateRevision(1),
            value: ServerState::Ready
        })
    );
    drop(inbox);
    events.send(EventKind::Server, unreachable);
    assert_eq!(loss.pending(), 0);
}

#[test]
fn one_allocation_for_interested_subscribers_and_no_duplicate_routes() {
    let mut dispatch = Dispatch::new();
    let (a, mut first) = mpsc::channel(2);
    let (b, mut second) = mpsc::channel(2);
    let left = dispatch.register([EventKind::Server, EventKind::Server], a);
    let right = dispatch.register([EventKind::Server, EventKind::Publication], b);
    let events = dispatch.into_reporter();
    let mut revision = StateRevision::default();
    events.commit(&mut revision).closing(&key());
    events.commit(&mut revision).server(ServerState::Draining);
    assert_eq!(second.try_recv().unwrap().kind(), EventKind::Publication);
    assert!(Arc::ptr_eq(
        &first.try_recv().unwrap(),
        &second.try_recv().unwrap()
    ));
    assert!(first.is_empty());
    assert_eq!((left.pending(), right.pending()), (0, 0));
}

#[tokio::test(start_paused = true)]
async fn even_a_lost_final_event_wakes_only_its_own_subscriber() {
    let (slow, mut backlog) = mpsc::channel(1);
    let (fast, mut live) = mpsc::channel(2);
    let mut dispatch = Dispatch::new();
    let mut loss = dispatch.register([EventKind::Publication], slow);
    let healthy = dispatch.register([EventKind::Publication], fast);
    let events = dispatch.into_reporter();
    let mut revision = StateRevision::default();
    let key = key();
    events.commit(&mut revision).closing(&key);
    let mut gap = Box::pin(loss.wait());
    assert!(timeout(Duration::ZERO, &mut gap).await.is_err());
    events
        .commit(&mut revision)
        .unpublished(&key, PublicationEnd::Shutdown);
    timeout(Duration::from_secs(1), gap).await.unwrap();
    assert_eq!(loss.pending(), 1);
    loss.wait().await;
    assert_eq!(loss.take(), 1);
    assert_eq!(healthy.pending(), 0);
    assert!(Arc::ptr_eq(
        &backlog.try_recv().unwrap(),
        &live.try_recv().unwrap()
    ));
    assert_eq!(
        *live.try_recv().unwrap(),
        MediaEvent::Unpublished {
            catalog_revision: StateRevision(2),
            key,
            reason: PublicationEnd::Shutdown
        }
    );
    assert!(timeout(Duration::from_secs(1), loss.wait()).await.is_err());
}

#[test]
fn concurrent_overflow_is_counted_and_a_later_success_does_not_hide_it() {
    let (tx, mut rx) = mpsc::channel(1);
    let mut dispatch = Dispatch::new();
    let mut loss = dispatch.register([EventKind::Server], tx);
    let events = dispatch.into_reporter();
    let mut revision = StateRevision::default();
    events.commit(&mut revision).server(ServerState::Ready);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let mut revision = StateRevision::default();
                for _ in 0..128 {
                    events.commit(&mut revision).server(ServerState::Ready);
                }
            });
        }
    });
    rx.try_recv().unwrap();
    events.commit(&mut revision).server(ServerState::Stopped);
    assert_eq!(loss.take(), 512);
    assert_eq!(loss.take(), 0);
    assert_eq!(
        *rx.try_recv().unwrap(),
        MediaEvent::Server(Versioned {
            revision: StateRevision(2),
            value: ServerState::Stopped
        })
    );
    drop(events);
    assert!(rx.is_closed());
}

#[tokio::test]
async fn state_is_current_before_notification_and_survives_delivery_loss() {
    let (tx, mut inbox) = mpsc::channel(1);
    let mut dispatch = Dispatch::new();
    let mut loss = dispatch.register([EventKind::Server], tx);
    let writer = StateWriter::new((ServerState::Ready, 0), dispatch.into_reporter());
    let mut reader = writer.reader();
    writer.update(
        |v| {
            v.1 += 1;
            None::<()>
        },
        |_, _| panic!("private change"),
    );
    reader.changed().await.unwrap();
    assert_eq!(reader.snapshot().revision, StateRevision(0));
    for state in [ServerState::Draining, ServerState::Stopped] {
        writer.update(
            |v| {
                v.0 = state;
                Some(state)
            },
            |commit, value| {
                // Reporting must not hold the writer lock.
                assert_eq!(reader.snapshot().value, (value, 1));
                commit.server(value);
            },
        );
    }
    assert_eq!(loss.take(), 1);
    assert_eq!(
        *inbox.try_recv().unwrap(),
        MediaEvent::Server(Versioned {
            revision: StateRevision(1),
            value: ServerState::Draining
        })
    );
    drop(writer);
    assert_eq!(
        reader.snapshot_and_update(),
        Versioned {
            revision: StateRevision(2),
            value: (ServerState::Stopped, 1)
        }
    );
    assert!(reader.changed().await.is_err());
    assert!(inbox.is_closed());
}

#[test]
fn no_routes_or_readers_still_commit_latest_state() {
    let writer = StateWriter::new(ServerState::Ready, Reporter::default());
    writer.update(
        |state| {
            *state = ServerState::Stopped;
            Some(*state)
        },
        |commit, state| commit.server(state),
    );
    assert_eq!(
        writer.reader().snapshot(),
        Versioned {
            revision: StateRevision(1),
            value: ServerState::Stopped
        }
    );
}

#[tokio::test]
async fn live_inbox_is_lazy_and_preserves_other_consumers_and_reporter_clones() {
    let mut dispatch = Dispatch::new();
    let (tx, mut inbox) = mpsc::channel(2);
    let loss = dispatch.register([EventKind::Server], tx);
    let original = dispatch.into_reporter();
    let mut reporter = original.clone();
    let feed = broadcast::Sender::new(1);
    reporter.attach_live(feed.clone());
    let unused = || panic!("allocated with no live readers");
    reporter.send(EventKind::Relay, unused);
    let mut slow = feed.subscribe();
    let mut revision = StateRevision::default();
    original.commit(&mut revision).server(ServerState::Ready);
    assert!(slow.is_empty());
    assert_eq!(inbox.try_recv().unwrap().kind(), EventKind::Server);

    reporter.commit(&mut revision).closing(&key());
    let mut fast = feed.subscribe();
    assert!(fast.is_empty());
    reporter.commit(&mut revision).server(ServerState::Draining);
    assert!(Arc::ptr_eq(
        &fast.recv().await.unwrap(),
        &inbox.recv().await.unwrap()
    ));
    assert_eq!(
        slow.recv().await.unwrap_err(),
        broadcast::error::RecvError::Lagged(1)
    );
    assert_eq!(loss.pending(), 0);
    drop((fast, slow));
    reporter.send(EventKind::Relay, unused);
}
