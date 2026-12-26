use std::time::Duration;

use media_events::{PublicationEnd, ServerState};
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
    events.send(EventKind::Relay, unreachable);
    events.server(ServerState::Ready);
    events.send(EventKind::Server, unreachable);
    assert_eq!(loss.take(), 1);
    assert_eq!(
        *inbox.try_recv().unwrap(),
        MediaEvent::Server(ServerState::Ready)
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
    events.closing(&key());
    events.server(ServerState::Draining);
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
    let key = key();
    events.closing(&key);
    let mut gap = Box::pin(loss.wait());
    assert!(timeout(Duration::ZERO, &mut gap).await.is_err());
    events.unpublished(&key, PublicationEnd::Shutdown);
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
    events.server(ServerState::Ready);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                for _ in 0..128 {
                    events.server(ServerState::Ready);
                }
            });
        }
    });
    rx.try_recv().unwrap();
    events.server(ServerState::Stopped);
    assert_eq!(loss.take(), 512);
    assert_eq!(loss.take(), 0);
    assert_eq!(
        *rx.try_recv().unwrap(),
        MediaEvent::Server(ServerState::Stopped)
    );
    drop(events);
    assert!(rx.is_closed());
}
