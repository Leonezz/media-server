//! Scheduling projection of /rest/v1/server-info and /rest/v1/node/watch.
//! HTTP serializes borrowed rows. Readers own only the fields needed for
//! discovery and scheduling, skipping diagnostics, private metadata and Relay.

use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};
use stream_types::{InvalidStreamValue, PublicationId, StreamIdentifier};
use uuid::Uuid;

/// Includes the SSE framing of the initial snapshot.
pub const SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct ProtocolEndpointInfo {
    pub enabled: bool,
    pub port: u16,
}

impl ProtocolEndpointInfo {
    fn active_port(self) -> Option<NonZeroU16> {
        NonZeroU16::new(self.port).filter(|_| self.enabled)
    }
}

/// Available HTTP routes, independent of the client's grants.
#[derive(Default, Serialize, Deserialize)]
pub struct HttpMediaCapabilities<S = String> {
    pub playback: Vec<S>,
    pub publish: Vec<S>,
}

#[derive(Deserialize)]
pub struct ServerInfo {
    rtmp: ProtocolEndpointInfo,
    http: ProtocolEndpointInfo,
    http_media: HttpMediaCapabilities,
}

impl ServerInfo {
    pub fn rtmp_port(&self) -> Option<NonZeroU16> {
        self.rtmp.active_port()
    }

    pub fn httpflv_port(&self) -> Option<NonZeroU16> {
        self.http
            .active_port()
            .filter(|_| self.http_media.playback.iter().any(|p| p == "httpflv"))
    }
}

#[derive(Serialize, Deserialize)]
pub struct Catalog<T> {
    pub revision: u64,
    pub items: T,
}

#[derive(Serialize, Deserialize)]
pub struct Listener<S = String> {
    pub protocol: S,
    pub port: NonZeroU16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    Starting,
    Ready,
    Draining,
    Stopped,
    Failed,
}

#[derive(Serialize, Deserialize)]
pub struct Server {
    pub server_revision: u64,
    pub state: ServerState,
}

#[derive(Deserialize)]
pub struct Snapshot {
    pub instance_id: Uuid,
    pub server_revision: u64,
    pub state: ServerState,
    pub listeners: Vec<Listener>,
    pub publications: Catalog<Vec<Publication>>,
}

impl Snapshot {
    /// A restart between discovery and watch may have changed bound ports.
    pub fn matches(&self, info: &ServerInfo) -> bool {
        [("http", info.http), ("rtmp", info.rtmp)]
            .into_iter()
            .all(|(name, endpoint)| {
                let mut bound = self.listeners.iter().filter(|l| l.protocol == name);
                let port = bound.next().map(|l| l.port);
                bound.next().is_none()
                    && port.is_some() == endpoint.enabled
                    && port == endpoint.active_port()
            })
    }
}

#[derive(Serialize, Deserialize)]
pub struct KeyFields<S, I> {
    pub app: S,
    pub stream: S,
    pub publication_id: I,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "KeyFields<String, Uuid>")]
pub struct Key {
    pub stream_id: StreamIdentifier,
    pub publication_id: PublicationId,
}

impl TryFrom<KeyFields<String, Uuid>> for Key {
    type Error = InvalidStreamValue;

    fn try_from(key: KeyFields<String, Uuid>) -> Result<Self, Self::Error> {
        Ok(Self {
            stream_id: crate::stream_key(key.app, key.stream)?,
            publication_id: key.publication_id.into(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Active,
    Closing,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Track<S> {
    Unknown,
    Absent,
    Present { codec: S, revision: u64 },
}

#[derive(Serialize, Deserialize)]
pub struct Tracks<S = String> {
    pub primary_rid: Option<S>,
    pub audio: Track<S>,
    pub video: Track<S>,
    pub audio_sample: Option<u64>,
    pub video_key: Option<u64>,
}

impl<S> Tracks<S> {
    /// Auto selection can begin on either primary track. An announcement
    /// alone or a sample from a previous decoder configuration is insufficient.
    pub fn ready(&self) -> bool {
        matches!(&self.audio, Track::Present { revision, .. } if self.audio_sample == Some(*revision))
            || matches!(&self.video, Track::Present { revision, .. } if self.video_key == Some(*revision))
    }
}

#[derive(Deserialize)]
pub struct Publication {
    pub key: Key,
    pub phase: Phase,
    pub source_revision: u64,
    pub tracks: Tracks,
}

#[derive(Serialize, Deserialize)]
pub struct Published<K = Key, T = Tracks> {
    pub catalog_revision: u64,
    pub key: K,
    pub tracks: T,
}

#[derive(Serialize, Deserialize)]
pub struct Membership<K = Key> {
    pub catalog_revision: u64,
    pub key: K,
}

#[derive(Serialize, Deserialize)]
pub struct TracksChanged<K = Key, T = Tracks> {
    pub source_revision: u64,
    pub key: K,
    pub tracks: T,
}

pub enum Event {
    Snapshot(Snapshot),
    Synced,
    Published(Published),
    Closing(Membership),
    Unpublished(Membership),
    TracksChanged(TracksChanged),
    ServerChanged(Server),
}

impl Event {
    pub const SNAPSHOT: &str = "snapshot";
    pub const SYNCED: &str = "synced";
    pub const PUBLISHED: &str = "published";
    pub const CLOSING: &str = "closing";
    pub const UNPUBLISHED: &str = "unpublished";
    pub const TRACKS_CHANGED: &str = "tracks_changed";
    pub const SERVER_CHANGED: &str = "server_changed";

    /// Process a complete SSE record. Unrelated event types (including
    /// subscription counts and capacity samples) do not change this projection.
    pub fn decode(name: &str, data: &[u8]) -> serde_json::Result<Option<Self>> {
        use serde_json::from_slice;
        Ok(Some(match name {
            Self::SNAPSHOT => Self::Snapshot(from_slice(data)?),
            Self::SYNCED => {
                #[derive(Deserialize)]
                struct Synced {}
                let _: Synced = from_slice(data)?;
                Self::Synced
            }
            Self::PUBLISHED => Self::Published(from_slice(data)?),
            Self::CLOSING => Self::Closing(from_slice(data)?),
            Self::UNPUBLISHED => Self::Unpublished(from_slice(data)?),
            Self::TRACKS_CHANGED => Self::TracksChanged(from_slice(data)?),
            Self::SERVER_CHANGED => Self::ServerChanged(from_slice(data)?),
            _ => return Ok(None),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn discovery_requires_enabled_matching_listeners_and_compatible_routes() {
        let mut info: ServerInfo = from_value(json!({
            "http": {"enabled":true,"port":8080},
            "rtmp": {"enabled":false,"port":1935},
            "http_media": {"playback":["hls","future"], "publish":["cmaf"]},
            "monitoring": {"other":"ignored"}
        }))
        .unwrap();
        let snapshot: Snapshot = from_value(json!({
            "instance_id":Uuid::from_u128(1), "server_revision":1, "state":"ready",
            "listeners":[{"protocol":"http","port":8080},{"protocol":"future","port":98}],
            "publications":{"revision":0,"items":[]}
        }))
        .unwrap();
        assert!(snapshot.matches(&info));
        assert_eq!(info.rtmp_port(), None);
        assert_eq!(info.httpflv_port(), None);
        info.http_media.playback.push("httpflv".into());
        assert_eq!(info.httpflv_port(), NonZeroU16::new(8080));
        info.http.port = 8081;
        assert!(!snapshot.matches(&info));
        info.http.port = 8080;
        info.rtmp.enabled = true;
        assert!(!snapshot.matches(&info));
    }

    #[test]
    fn primary_tracks_require_a_sample_for_the_current_revision() {
        let mut tracks = Tracks {
            primary_rid: None,
            audio: Track::Present {
                codec: "AAC",
                revision: 0,
            },
            video: Track::Present {
                codec: "AVC",
                revision: 2,
            },
            audio_sample: None,
            video_key: Some(1),
        };
        assert!(!tracks.ready());
        tracks.audio_sample = Some(0);
        assert!(tracks.ready());
        tracks.audio = Track::Absent;
        assert!(!tracks.ready());
        tracks.video_key = Some(2);
        assert!(tracks.ready());
    }

    #[test]
    fn malformed_keys_cannot_enter_a_watch_view() {
        let invalid = json!({
            "catalog_revision":7,
            "key":{"app":"live","stream":"../input","publication_id":Uuid::from_u128(2)}
        });
        assert!(Event::decode("closing", &serde_json::to_vec(&invalid).unwrap()).is_err());
        assert!(Event::decode("synced", b"null").is_err());
        assert!(Event::decode("relay_changed", b"{}").unwrap().is_none());
    }
}
