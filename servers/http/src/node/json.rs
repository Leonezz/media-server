//! The HTTP contract is a projection of committed facts. In particular,
//! subscription identity and consumer metadata never cross this boundary.
use std::time::SystemTime;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Serialize, Serializer};
use uuid::Uuid;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use media_events::{
    Capacity, ListenerProtocol, MediaEvent, PrimaryTracks, PublicationEnd, PublicationInfo,
    PublicationPhase, Publisher, ServerState, StateRevision, StreamCapacity, Versioned,
    VideoLayers, relay,
};
use stream_types::{PublicationId, PublicationKey, TrackState};

use super::{NodeJob, NodeSnapshot};

#[cfg(test)]
mod tests;

fn timestamp(at: SystemTime) -> String {
    DateTime::<Utc>::from(at).to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

// Serialize from borrowed slices one row at a time, without building a second
// copy of the publication and relay directories.
struct Items<I>(I);

impl<I: Iterator + Clone> Serialize for Items<I>
where
    I::Item: Serialize,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.clone())
    }
}

#[derive(Serialize)]
struct Catalog<T> {
    revision: u64,
    items: T,
}

#[derive(Serialize)]
struct Server {
    server_revision: u64,
    state: &'static str,
}

impl From<Versioned<ServerState>> for Server {
    fn from(server: Versioned<ServerState>) -> Self {
        Self {
            server_revision: server.revision.0,
            state: match server.value {
                ServerState::Starting => "starting",
                ServerState::Ready => "ready",
                ServerState::Draining => "draining",
                ServerState::Stopped => "stopped",
                ServerState::Failed => "failed",
            },
        }
    }
}

pub(super) fn snapshot(source: &NodeSnapshot) -> impl Serialize + '_ {
    #[derive(Serialize)]
    struct Snapshot<L, C, P, R> {
        instance_id: Uuid,
        #[serde(flatten)]
        server: Server,
        started_at: String,
        listeners: L,
        capacity: C,
        publications: Catalog<P>,
        relays: Option<Catalog<R>>,
    }

    #[derive(Serialize)]
    struct Listener {
        protocol: &'static str,
        port: u16,
    }

    let server = &source.server;
    Snapshot {
        instance_id: server.instance_id,
        server: server.state.into(),
        started_at: timestamp(server.started_at),
        listeners: Items(server.listeners.iter().map(|listener| Listener {
            protocol: match listener.protocol {
                ListenerProtocol::Http => "http",
                ListenerProtocol::Https => "https",
                ListenerProtocol::Http3 => "http3",
                ListenerProtocol::Rtmp => "rtmp",
                ListenerProtocol::Rtmps => "rtmps",
                ListenerProtocol::Rtsp => "rtsp",
                ListenerProtocol::Rtsps => "rtsps",
                ListenerProtocol::WebRtcUdp => "webrtc_udp",
                ListenerProtocol::MoqUdp => "moq_udp",
                ListenerProtocol::MoqObjectRelayUdp => "moq_object_relay_udp",
                ListenerProtocol::SrtUdp => "srt_udp",
                ListenerProtocol::RistUdp => "rist_udp",
                ListenerProtocol::Gb28181Sip => "gb28181_sip",
            },
            port: listener.port.get(),
        })),
        capacity: capacity(&source.capacity),
        publications: Catalog {
            revision: source.publications.revision.0,
            items: Items(source.publications.value.iter().map(Publication::from)),
        },
        relays: source.relays.as_ref().map(|jobs| Catalog {
            revision: jobs.revision.0,
            items: Items(
                jobs.value
                    .iter()
                    .map(|NodeJob { job, state }| Relay::new(job, state.revision, &state.value)),
            ),
        }),
    }
}

#[derive(Serialize)]
#[serde(remote = "Capacity")]
struct Slots {
    limit: usize,
    available: usize,
}

pub(super) fn capacity(value: &StreamCapacity) -> impl Serialize + '_ {
    #[derive(Serialize)]
    struct Resources {
        #[serde(with = "Slots")]
        publications: Capacity,
        #[serde(with = "Slots")]
        subscriptions: Capacity,
        #[serde(with = "Slots")]
        cache_bytes: Capacity,
        #[serde(with = "Slots")]
        delivery_bytes: Capacity,
    }
    Resources {
        publications: value.publications,
        subscriptions: value.subscriptions,
        cache_bytes: value.cache_bytes,
        delivery_bytes: value.delivery_bytes,
    }
}

struct Id(PublicationId);

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

#[derive(Serialize)]
struct Key<'a> {
    app: &'a str,
    stream: &'a str,
    publication_id: Id,
}

impl<'a> From<&'a PublicationKey> for Key<'a> {
    fn from(key: &'a PublicationKey) -> Self {
        Self {
            app: key.stream_id.app(),
            stream: key.stream_id.stream_name(),
            publication_id: Id(key.id),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Track {
    Unknown,
    Absent,
    Present { codec: &'static str, revision: u64 },
}

fn track<C>(state: &TrackState<C>, name: fn(&C) -> &'static str) -> Track {
    match state {
        TrackState::Unknown => Track::Unknown,
        TrackState::Absent => Track::Absent,
        TrackState::Present { codec, revision } => Track::Present {
            codec: name(codec),
            revision: revision.0,
        },
    }
}

#[derive(Serialize)]
struct Tracks<'a> {
    primary_rid: Option<&'a str>,
    audio: Track,
    video: Track,
    audio_sample: Option<u64>,
    video_key: Option<u64>,
}

impl<'a> From<&'a PrimaryTracks> for Tracks<'a> {
    fn from(tracks: &'a PrimaryTracks) -> Self {
        Self {
            primary_rid: tracks.primary_rid.as_ref().map(|id| id.as_str()),
            audio: track(&tracks.audio, AudioCodecCommon::get_codec_name),
            video: track(&tracks.video, VideoCodecCommon::get_codec_name),
            audio_sample: tracks.audio_sample.map(|rev| rev.0),
            video_key: tracks.video_key.map(|rev| rev.0),
        }
    }
}

struct Layers<'a>(&'a VideoLayers);

impl Serialize for Layers<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .map(|(rid, state)| (rid, track(state, VideoCodecCommon::get_codec_name))),
        )
    }
}

#[derive(Serialize)]
#[serde(remote = "Publisher", tag = "kind", rename_all = "lowercase")]
enum Origin {
    Rtmp,
    Rtsp,
    WebRtc,
    Moq,
    #[serde(rename = "cmaf_ingest")]
    CmafIngest,
    Srt,
    Rist,
    Gb28181,
    #[serde(rename = "relay_pull")]
    RelayPull(#[serde(with = "Session")] relay::Session),
    Other,
}

#[derive(Serialize)]
#[serde(remote = "relay::Session")]
struct Session {
    #[serde(rename = "session_id")]
    id: Uuid,
    job_revision: Option<Uuid>,
    #[serde(serialize_with = "protocol")]
    protocol: relay::Protocol,
}

fn protocol<S: Serializer>(value: &relay::Protocol, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(value.as_str())
}

#[derive(Serialize)]
struct Publication<'a> {
    key: Key<'a>,
    #[serde(with = "Origin")]
    publisher: Publisher,
    started_at: String,
    phase: &'static str,
    source_revision: u64,
    subscriptions: usize,
    tracks: Tracks<'a>,
    layers: Layers<'a>,
    #[serde(with = "Slots")]
    subscription_slots: Capacity,
}

impl<'a> From<&'a PublicationInfo> for Publication<'a> {
    fn from(info: &'a PublicationInfo) -> Self {
        let source = &info.source.value;
        Self {
            key: (&info.key).into(),
            publisher: info.publisher,
            started_at: timestamp(info.started_at),
            phase: match info.phase {
                PublicationPhase::Active => "active",
                PublicationPhase::Closing => "closing",
            },
            source_revision: info.source.revision.0,
            subscriptions: source.subscriptions,
            tracks: (&source.tracks).into(),
            layers: Layers(&source.layers),
            subscription_slots: info.subscription_slots,
        }
    }
}

#[derive(Serialize)]
struct Job<'a> {
    id: &'a str,
    revision: Uuid,
    admitted_at: u64,
    app: &'a str,
    stream: &'a str,
    direction: &'static str,
    protocol: &'static str,
}

#[derive(Serialize)]
struct State {
    phase: &'static str,
    session_id: Option<Uuid>,
    publication_id: Option<Id>,
    last_error: Option<&'static str>,
}

#[derive(Serialize)]
struct Relay<'a> {
    job: Job<'a>,
    state_revision: u64,
    state: State,
}

impl<'a> Relay<'a> {
    fn new(job: &'a relay::Job, revision: StateRevision, state: &relay::State) -> Self {
        Self {
            job: Job {
                id: &job.id,
                revision: job.revision,
                admitted_at: job.admitted_at.0,
                app: job.local.app(),
                stream: job.local.stream_name(),
                direction: job.direction.as_str(),
                protocol: job.protocol.as_str(),
            },
            state_revision: revision.0,
            state: State {
                phase: state.phase.as_str(),
                session_id: state.session_id,
                publication_id: state.publication.map(Id),
                last_error: state.last_error,
            },
        }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Change<'a> {
    Published {
        catalog_revision: u64,
        key: Key<'a>,
        #[serde(with = "Origin")]
        publisher: Publisher,
        started_at: String,
        tracks: Tracks<'a>,
        layers: Layers<'a>,
    },
    Closing {
        catalog_revision: u64,
        key: Key<'a>,
    },
    Unpublished {
        catalog_revision: u64,
        key: Key<'a>,
        reason: &'static str,
    },
    Tracks {
        source_revision: u64,
        key: Key<'a>,
        tracks: Tracks<'a>,
        layers: Layers<'a>,
    },
    SubscriptionCount {
        source_revision: u64,
        key: Key<'a>,
        count: usize,
    },
    Relay(Relay<'a>),
    Removed {
        catalog_revision: u64,
        id: &'a str,
        revision: Uuid,
    },
    Server(Server),
}

pub(super) fn event(fact: &MediaEvent) -> (&'static str, impl Serialize + '_) {
    match fact {
        MediaEvent::Published {
            catalog_revision,
            key,
            publisher,
            started_at,
            tracks,
            layers,
        } => (
            "published",
            Change::Published {
                catalog_revision: catalog_revision.0,
                key: key.into(),
                publisher: *publisher,
                started_at: timestamp(*started_at),
                tracks: tracks.into(),
                layers: Layers(layers),
            },
        ),
        MediaEvent::Closing {
            catalog_revision,
            key,
        } => (
            "closing",
            Change::Closing {
                catalog_revision: catalog_revision.0,
                key: key.into(),
            },
        ),
        MediaEvent::Unpublished {
            catalog_revision,
            key,
            reason,
        } => (
            "unpublished",
            Change::Unpublished {
                catalog_revision: catalog_revision.0,
                key: key.into(),
                reason: match reason {
                    PublicationEnd::Unpublished => "unpublished",
                    PublicationEnd::SourceEnded => "source_ended",
                    PublicationEnd::SourceFailed => "source_failed",
                    PublicationEnd::Shutdown => "shutdown",
                },
            },
        ),
        MediaEvent::TracksChanged {
            state_revision,
            key,
            tracks,
            layers,
        } => (
            "tracks_changed",
            Change::Tracks {
                source_revision: state_revision.0,
                key: key.into(),
                tracks: tracks.into(),
                layers: Layers(layers),
            },
        ),
        MediaEvent::Subscribed {
            state_revision,
            key,
            count,
            ..
        }
        | MediaEvent::Unsubscribed {
            state_revision,
            key,
            count,
            ..
        } => (
            "subscription_count_changed",
            Change::SubscriptionCount {
                source_revision: state_revision.0,
                key: key.into(),
                count: *count,
            },
        ),
        MediaEvent::RelayChanged {
            state_revision,
            job,
            state,
        } => (
            "relay_changed",
            Change::Relay(Relay::new(job, *state_revision, state)),
        ),
        MediaEvent::RelayRemoved {
            catalog_revision,
            id,
            revision,
        } => (
            "relay_removed",
            Change::Removed {
                catalog_revision: catalog_revision.0,
                id,
                revision: *revision,
            },
        ),
        MediaEvent::Server(server) => ("server_changed", Change::Server((*server).into())),
    }
}
