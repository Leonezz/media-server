use std::time::UNIX_EPOCH;

use axum::body::Body;
use http_body_util::BodyExt;
use media_event_dispatch::Reporter;
use media_events::{
    PublicationEnd, Publisher, ServerInfo, ServerState, SourceState, Versioned, relay,
};
use stream_center::stream_center::{StreamCenter, StreamCenterReader};
use stream_types::StreamIdentifier;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::node::{NodeEvents, NodeReader};

fn key(generation: u128) -> PublicationKey {
    PublicationKey {
        stream_id: StreamIdentifier::new("live".into(), "camera".into()).unwrap(),
        id: Uuid::from_u128(generation).into(),
    }
}

struct Reader<F> {
    streams: StreamCenterReader,
    at_sample: F,
}

impl<F: Fn() + Send + Sync> NodeReader for Reader<F> {
    fn server(&self) -> Option<ServerInfo> {
        (self.at_sample)();
        Some(ServerInfo {
            instance_id: Uuid::from_u128(1),
            started_at: UNIX_EPOCH,
            state: Versioned {
                revision: StateRevision(1),
                value: ServerState::Ready,
            },
            listeners: Arc::default(),
        })
    }

    fn streams(&self) -> &StreamCenterReader {
        &self.streams
    }
}

async fn next(body: &mut Body, name: &str) -> serde_json::Value {
    let bytes = body.frame().await.unwrap().unwrap().into_data().unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    let mut lines = text.lines();
    assert_eq!(lines.next().unwrap(), format!("event: {name}"));
    serde_json::from_str(lines.next().unwrap().strip_prefix("data: ").unwrap()).unwrap()
}

async fn open(endpoint: &NodeEndpoint) -> Body {
    endpoint.clone().watch().await.unwrap().into_body()
}

#[tokio::test]
async fn subscribed_before_the_first_read_and_synced_after_a_finite_prefix() {
    let mut reporter = Reporter::default();
    let events = NodeEvents::register(&mut reporter);
    let mut center = StreamCenter::new().with_media_events(reporter.clone());
    let during = reporter.clone();
    let endpoint = events.endpoint(Reader {
        streams: center.handle().reader(),
        at_sample: move || {
            // Both arrive after the directory sample. Only the server
            // transition is already covered by the snapshot.
            during
                .commit(&mut StateRevision(0))
                .server(ServerState::Ready);
            during.commit(&mut StateRevision(0)).published(
                &key(1),
                Publisher::Rtmp,
                UNIX_EPOCH,
                &SourceState::default(),
            );
        },
    });
    let stop = CancellationToken::new();
    let check = async {
        let mut body = open(&endpoint).await;
        // Already queued by the time the body is first polled, but newer
        // than the frozen catch-up prefix.
        reporter.commit(&mut StateRevision(1)).closing(&key(1));
        assert_eq!(
            next(&mut body, "snapshot").await["publications"]["revision"],
            0
        );
        assert_eq!(next(&mut body, "published").await["catalog_revision"], 1);
        next(&mut body, "synced").await;
        assert_eq!(next(&mut body, "closing").await["catalog_revision"], 2);
        stop.cancel();
    };
    let ((), exit) = tokio::join!(check, center.run_until(stop.cancelled()));
    exit.unwrap();
}

#[tokio::test]
async fn lag_invalidates_bootstrap_or_live_view_even_without_another_change() {
    let mut reporter = Reporter::default();
    let events = NodeEvents::register(&mut reporter);
    let mut center = StreamCenter::new().with_media_events(reporter.clone());
    let endpoint = events.endpoint(Reader {
        streams: center.handle().reader(),
        at_sample: || (),
    });
    let stop = CancellationToken::new();
    let check = async {
        let mut initial = open(&endpoint).await;
        next(&mut initial, "snapshot").await;
        let mut slow = open(&endpoint).await;
        let mut fast = open(&endpoint).await;
        for body in [&mut slow, &mut fast] {
            next(body, "snapshot").await;
            next(body, "synced").await;
        }
        let mut revision = StateRevision(1);
        for _ in 0..=WATCH_CAPACITY {
            reporter.commit(&mut revision).server(ServerState::Ready);
            assert_eq!(
                next(&mut fast, "server_changed").await["server_revision"],
                revision.0
            );
        }
        assert!(
            initial.frame().await.is_none(),
            "cannot announce synced across a gap"
        );
        assert!(
            slow.frame().await.is_none(),
            "lagged live reader must disconnect"
        );
        let sender = endpoint.events.upgrade().unwrap();
        assert_eq!(sender.receiver_count(), 1);
        let mut fresh = open(&endpoint).await;
        next(&mut fresh, "snapshot").await;
        next(&mut fresh, "synced").await;
        drop((fresh, fast));
        assert_eq!(sender.receiver_count(), 0);
        stop.cancel();
    };
    let ((), exit) = tokio::join!(check, center.run_until(stop.cancelled()));
    exit.unwrap();
}

#[tokio::test]
async fn draining_during_bootstrap_is_terminal_even_with_more_queued_events() {
    let mut reporter = Reporter::default();
    let events = NodeEvents::register(&mut reporter);
    let mut center = StreamCenter::new().with_media_events(reporter.clone());
    let endpoint = events.endpoint(Reader {
        streams: center.handle().reader(),
        at_sample: move || {
            let mut revision = StateRevision(1);
            reporter.commit(&mut revision).server(ServerState::Draining);
            reporter.commit(&mut revision).server(ServerState::Stopped);
        },
    });
    let stop = CancellationToken::new();
    let check = async {
        let mut live = open(&endpoint).await;
        next(&mut live, "snapshot").await;
        let last = next(&mut live, "server_changed").await;
        assert_eq!(last["state"], "draining");
        assert_eq!(last["server_revision"], 2);
        assert!(
            live.frame().await.is_none(),
            "must not send synced after drain"
        );
        assert_eq!(endpoint.events.upgrade().unwrap().receiver_count(), 0);
        stop.cancel();
    };
    let (_, exit) = tokio::join!(check, center.run_until(stop.cancelled()));
    exit.unwrap();
}

#[tokio::test]
async fn overflow_during_sampling_refuses_the_watch_before_headers() {
    let mut reporter = Reporter::default();
    let events = NodeEvents::register(&mut reporter);
    let mut center = StreamCenter::new();
    let endpoint = events.endpoint(Reader {
        streams: center.handle().reader(),
        at_sample: move || {
            let mut revision = StateRevision::default();
            for _ in 0..WATCH_CAPACITY + 3 {
                reporter.commit(&mut revision).server(ServerState::Ready);
            }
        },
    });
    let stop = CancellationToken::new();
    let check = async {
        assert!(matches!(
            endpoint.clone().watch().await,
            Err(NodeError::Gap(3))
        ));
        assert_eq!(endpoint.events.upgrade().unwrap().receiver_count(), 0);
        stop.cancel();
    };
    let ((), exit) = tokio::join!(check, center.run_until(stop.cancelled()));
    exit.unwrap();
}

#[tokio::test(start_paused = true)]
async fn snapshot_timeout_releases_subscription_before_headers() {
    let mut reporter = Reporter::default();
    let events = NodeEvents::register(&mut reporter);
    let center = StreamCenter::new();
    let endpoint = events.endpoint(Reader {
        streams: center.handle().reader(),
        at_sample: || (),
    });
    assert!(matches!(
        endpoint.clone().watch().await,
        Err(NodeError::Timeout(_))
    ));
    assert_eq!(endpoint.events.upgrade().unwrap().receiver_count(), 0);
    drop(reporter);
    assert!(matches!(
        endpoint.watch().await,
        Err(NodeError::Unavailable)
    ));
}

fn versions() -> Versions {
    Versions {
        server: StateRevision(1),
        publications: StateRevision(3),
        sources: HashMap::from([(key(1), StateRevision(7))]),
        relays: StateRevision(5),
        jobs: HashMap::from([("origin".to_owned(), (Uuid::from_u128(2), StateRevision(4)))]),
    }
}

#[test]
fn publishing_again_resets_only_the_new_generations_source_revision() {
    let mut seen = versions();
    let tracks = |generation, rev| MediaEvent::TracksChanged {
        state_revision: StateRevision(rev),
        key: key(generation),
        tracks: Default::default(),
        layers: Default::default(),
    };
    assert!(!seen.accept(&tracks(1, 7)).unwrap());
    assert!(seen.accept(&tracks(1, 8)).unwrap());
    assert!(
        seen.accept(&MediaEvent::Unpublished {
            catalog_revision: StateRevision(4),
            key: key(1),
            reason: PublicationEnd::SourceEnded,
        })
        .unwrap()
    );
    assert!(
        seen.accept(&MediaEvent::Published {
            catalog_revision: StateRevision(5),
            key: key(2),
            publisher: Publisher::Rtmp,
            started_at: UNIX_EPOCH,
            tracks: Default::default(),
            layers: Default::default(),
        })
        .unwrap()
    );
    assert!(!seen.accept(&tracks(1, 9)).unwrap());
    assert!(seen.accept(&tracks(2, 1)).unwrap());
    assert!(matches!(
        seen.accept(&tracks(2, u64::MAX)),
        Err(NodeError::Saturated)
    ));
}

#[test]
fn relay_directory_position_and_incarnation_are_independent_of_job_state() {
    let mut seen = versions();
    let change = |generation, admitted_at, version| MediaEvent::RelayChanged {
        job: relay::Job {
            id: "origin".into(),
            revision: Uuid::from_u128(generation),
            admitted_at: StateRevision(admitted_at),
            local: key(1).stream_id,
            direction: relay::Direction::Pull,
            protocol: relay::Protocol::Rtmp,
        },
        state_revision: StateRevision(version),
        state: Default::default(),
    };
    assert!(!seen.accept(&change(1, 0, 99)).unwrap());
    assert!(!seen.accept(&change(2, 4, 4)).unwrap());
    assert!(seen.accept(&change(2, 4, 5)).unwrap());
    assert!(seen.accept(&change(3, 6, 1)).unwrap());
    assert!(!seen.accept(&change(2, 4, 6)).unwrap());
    assert!(
        seen.accept(&MediaEvent::RelayRemoved {
            catalog_revision: StateRevision(7),
            id: "origin".into(),
            revision: Uuid::from_u128(3),
        })
        .unwrap()
    );
    assert!(!seen.accept(&change(3, 6, 2)).unwrap());
    assert!(seen.jobs.is_empty());
}
