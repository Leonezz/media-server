use std::{sync::Arc, time::UNIX_EPOCH};

use serde_json::{Value, json, to_value};

use media_events::{Consumer, Listener, ServerInfo, SourceState, SubscriptionEnd};
use stream_types::{StreamIdentifier, SubscriptionId, TrackRevision};

use super::*;

fn key() -> PublicationKey {
    PublicationKey {
        stream_id: StreamIdentifier::new("live".into(), "cam".into()).unwrap(),
        id: Uuid::from_u128(1).into(),
    }
}

fn node() -> NodeSnapshot {
    NodeSnapshot {
        server: ServerInfo {
            instance_id: Uuid::from_u128(2),
            started_at: UNIX_EPOCH,
            state: Versioned {
                revision: StateRevision(3),
                value: ServerState::Ready,
            },
            listeners: Arc::from([Listener {
                protocol: ListenerProtocol::WebRtcUdp,
                port: 5000_u16.try_into().unwrap(),
            }]),
        },
        publications: Versioned::default(),
        relays: None,
        capacity: StreamCapacity {
            publications: Capacity {
                limit: 5,
                available: 2,
            },
            subscriptions: Capacity {
                limit: 10,
                available: 7,
            },
            cache_bytes: Capacity {
                limit: 256,
                available: 128,
            },
            delivery_bytes: Capacity {
                limit: 512,
                available: 0,
            },
        },
    }
}

fn data(fact: MediaEvent, expected_name: &str) -> Value {
    let (name, body) = event(&fact);
    assert_eq!(name, expected_name);
    to_value(body).unwrap()
}

fn decode(name: &str, value: &Value) -> Event {
    Event::decode(name, &serde_json::to_vec(value).unwrap())
        .unwrap()
        .unwrap()
}

#[test]
fn node_separates_server_lifecycle_directories_and_instantaneous_capacity() {
    let mut node = node();
    let resources = json!({
        "publications":{"limit":5,"available":2},
        "subscriptions":{"limit":10,"available":7},
        "cache_bytes":{"limit":256,"available":128},
        "delivery_bytes":{"limit":512,"available":0},
    });
    assert_eq!(to_value(capacity(&node.capacity)).unwrap(), resources);
    assert_eq!(
        to_value(snapshot(&node)).unwrap(),
        json!({
            "instance_id":Uuid::from_u128(2),
            "state":"ready","server_revision":3,"started_at":"1970-01-01T00:00:00Z",
            "listeners":[{"protocol":"webrtc_udp","port":5000}],
            "capacity":resources,
            "publications":{"revision":0,"items":[]}, "relays":null
        })
    );
    node.relays = Some(Versioned::default());
    assert_eq!(
        to_value(snapshot(&node)).unwrap()["relays"],
        json!({"revision":0,"items":[]})
    );
    let draining = MediaEvent::Server(Versioned {
        revision: StateRevision(4),
        value: ServerState::Draining,
    });
    let change = data(draining, "server_changed");
    assert_eq!(change, json!({"state":"draining","server_revision":4}));
    assert!(matches!(
        decode("server_changed", &change),
        Event::ServerChanged(Server {
            state: node::ServerState::Draining,
            server_revision: 4
        })
    ));
}

#[test]
fn publication_and_changes_share_identity_tracks_and_session_without_equating_revisions() {
    let tracks = PrimaryTracks {
        primary_rid: Some("high".parse().unwrap()),
        audio: TrackState::Absent,
        video: TrackState::Present {
            codec: VideoCodecCommon::AVC,
            revision: TrackRevision(7),
        },
        audio_sample: None,
        video_key: Some(TrackRevision(7)),
    };
    let layers: VideoLayers = Arc::new(
        [
            ("low".into(), TrackState::Unknown),
            ("high".into(), tracks.video),
        ]
        .into(),
    );
    let publisher = Publisher::RelayPull(relay::Session {
        id: Uuid::from_u128(3),
        job_revision: Some(Uuid::from_u128(4)),
        protocol: relay::Protocol::MoqWt,
    });
    let mut node = node();
    node.publications = Versioned {
        revision: StateRevision(17),
        value: vec![PublicationInfo {
            key: key(),
            publisher,
            started_at: UNIX_EPOCH,
            phase: PublicationPhase::Closing,
            source: Versioned {
                revision: StateRevision(9),
                value: SourceState {
                    tracks: tracks.clone(),
                    layers: layers.clone(),
                    subscriptions: 2,
                },
            },
            subscription_slots: Capacity {
                limit: 6,
                available: 3,
            },
        }],
    };
    let json = to_value(snapshot(&node)).unwrap();
    let Event::Snapshot(view) = decode("snapshot", &json) else {
        panic!("expected snapshot")
    };
    assert_eq!(view.instance_id, node.server.instance_id);
    assert_eq!(view.publications.revision, 17);
    let entry = &view.publications.items[0];
    assert_eq!(entry.key.stream_id, key().stream_id);
    assert_eq!(entry.key.publication_id, Uuid::from_u128(1).into());
    assert_eq!(entry.source_revision, 9);
    assert_eq!(entry.phase, Phase::Closing);
    assert!(entry.tracks.ready());
    let directory = &json["publications"];
    assert_eq!(directory["revision"], 17);
    let row = &directory["items"][0];
    assert_eq!(
        row,
        &json!({
            "key":{"app":"live","stream":"cam","publication_id":Uuid::from_u128(1)},
            "publisher":{"kind":"relay_pull","session_id":Uuid::from_u128(3),
                         "job_revision":Uuid::from_u128(4),"protocol":"moq-wt"},
            "started_at":"1970-01-01T00:00:00Z","phase":"closing","source_revision":9,
            "subscriptions":2, "subscription_slots":{"limit":6,"available":3},
            "tracks":{"primary_rid":"high","audio":{"state":"absent"},
                      "video":{"state":"present","codec":"AVC","revision":7},
                      "audio_sample":null,"video_key":7},
            "layers":{"low":{"state":"unknown"},"high":{"state":"present","codec":"AVC","revision":7}}
        })
    );
    let published = data(
        MediaEvent::Published {
            catalog_revision: StateRevision(16),
            key: key(),
            publisher,
            started_at: UNIX_EPOCH,
            tracks: tracks.clone(),
            layers: layers.clone(),
        },
        "published",
    );
    assert_eq!(
        published,
        json!({
            "catalog_revision":16, "key":row["key"], "publisher":row["publisher"],
            "started_at":row["started_at"], "tracks":row["tracks"], "layers":row["layers"]
        })
    );
    assert!(matches!(
        decode("published", &published),
        Event::Published(fact) if fact.key == entry.key && fact.catalog_revision == 16 && fact.tracks.ready()
    ));
    let changed = data(
        MediaEvent::TracksChanged {
            state_revision: StateRevision(8),
            key: key(),
            tracks,
            layers,
        },
        "tracks_changed",
    );
    assert_eq!(
        changed,
        json!({
            "source_revision":8, "key":row["key"], "tracks":row["tracks"], "layers":row["layers"]
        })
    );
    assert!(matches!(
        decode("tracks_changed", &changed),
        Event::TracksChanged(fact) if fact.key == entry.key && fact.source_revision == 8 && fact.tracks.ready()
    ));
    let closing = data(
        MediaEvent::Closing {
            catalog_revision: StateRevision(17),
            key: key(),
        },
        "closing",
    );
    assert_eq!(closing, json!({"catalog_revision":17,"key":row["key"]}));
    assert!(matches!(
        decode("closing", &closing),
        Event::Closing(fact) if fact.key == entry.key && fact.catalog_revision == 17
    ));
    let ended = data(
        MediaEvent::Unpublished {
            catalog_revision: StateRevision(18),
            key: key(),
            reason: PublicationEnd::SourceFailed,
        },
        "unpublished",
    );
    assert_eq!(
        ended,
        json!({"catalog_revision":18,"key":row["key"], "reason":"source_failed"})
    );
    assert!(matches!(
        decode("unpublished", &ended),
        Event::Unpublished(fact) if fact.key == entry.key && fact.catalog_revision == 18
    ));
}

#[test]
fn announcement_does_not_imply_sample_readiness_or_a_selected_layer() {
    let body = data(
        MediaEvent::Published {
            catalog_revision: StateRevision(1),
            key: key(),
            publisher: Publisher::WebRtc,
            started_at: UNIX_EPOCH,
            tracks: PrimaryTracks {
                audio: TrackState::Present {
                    codec: AudioCodecCommon::OPUS,
                    revision: TrackRevision(0),
                },
                ..Default::default()
            },
            layers: VideoLayers::default(),
        },
        "published",
    );
    assert_eq!(body["publisher"], json!({"kind":"webrtc"}));
    assert!(matches!(
        decode("published", &body),
        Event::Published(fact) if !fact.tracks.ready()
    ));
    assert_eq!(
        body["tracks"],
        json!({
            "primary_rid":null, "audio":{"state":"present","codec":"OPUS","revision":0},
            "video":{"state":"unknown"}, "audio_sample":null, "video_key":null
        })
    );
    assert_eq!(body["layers"], json!({}));
}

#[test]
fn subscription_changes_only_disclose_a_generation_scoped_absolute_count() {
    let id = SubscriptionId::from(Uuid::from_u128(5));
    let entered = MediaEvent::Subscribed {
        state_revision: StateRevision(4),
        key: key(),
        id,
        count: 3,
        consumer: Consumer::RelayPush(relay::Session {
            id: Uuid::from_u128(6),
            job_revision: None,
            protocol: relay::Protocol::Whip,
        }),
    };
    let left = MediaEvent::Unsubscribed {
        state_revision: StateRevision(5),
        key: key(),
        id,
        count: 2,
        reason: SubscriptionEnd::Overloaded,
    };
    for (fact, revision, count) in [(entered, 4, 3), (left, 5, 2)] {
        assert_eq!(
            data(fact, "subscription_count_changed"),
            json!({
                "key":{"app":"live","stream":"cam","publication_id":Uuid::from_u128(1)},
                "source_revision":revision,"count":count
            })
        );
    }
}

#[test]
fn relay_change_and_directory_agree_on_admission_incarnation_and_local_revision() {
    let job = relay::Job {
        id: "origin".into(),
        revision: Uuid::from_u128(7),
        admitted_at: StateRevision(11),
        local: key().stream_id,
        direction: relay::Direction::Pull,
        protocol: relay::Protocol::MoqQuic,
    };
    let state = Versioned {
        revision: StateRevision(5),
        value: relay::State {
            phase: relay::JobPhase::Backoff,
            session_id: Some(Uuid::from_u128(8)),
            publication: Some(key().id),
            last_error: Some("relay.timeout"),
        },
    };
    let mut node = node();
    node.relays = Some(Versioned {
        revision: StateRevision(13),
        value: vec![NodeJob {
            job: job.clone(),
            state,
        }],
    });
    let changed = data(
        MediaEvent::RelayChanged {
            state_revision: state.revision,
            job: job.clone(),
            state: state.value,
        },
        "relay_changed",
    );
    assert_eq!(
        changed,
        json!({
            "job":{"id":"origin","revision":job.revision,"admitted_at":11,"app":"live",
                   "stream":"cam","direction":"pull","protocol":"moq-quic"},
            "state_revision":5,
            "state":{"phase":"backoff","session_id":Uuid::from_u128(8),
                     "publication_id":Uuid::from_u128(1),"last_error":"relay.timeout"}
        })
    );
    assert_eq!(
        to_value(snapshot(&node)).unwrap()["relays"],
        json!({"revision":13,"items":[changed]})
    );
    let removed = data(
        MediaEvent::RelayRemoved {
            catalog_revision: StateRevision(14),
            id: job.id,
            revision: job.revision,
        },
        "relay_removed",
    );
    assert_eq!(
        removed,
        json!({"catalog_revision":14,"id":"origin","revision":job.revision})
    );
}
