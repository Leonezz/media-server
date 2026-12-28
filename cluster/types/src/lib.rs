//! Runtime-free HTTP values shared by the node discovery API and the scheduling PoC.
//! A report replaces one server instance's complete scheduling view. Media never
//! flows through this interface, and the reporter cannot supply a destination IP.
use std::{num::NonZeroU16, time::Duration};

use serde::{Deserialize, Serialize, Serializer};
use stream_types::{InvalidStreamValue, MAX_STREAM_SEGMENT_BYTES, PublicationId, StreamIdentifier};
use uuid::Uuid;

pub mod node;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
pub const NODE_TTL: Duration = Duration::from_secs(15);
pub const REPORT_LIMIT: usize = 4 * 1024 * 1024;
/// Upper bound for the entire directory and therefore for any one node.
pub const MAX_STREAMS: usize = 8192;

/// Only the two tested media directions are part of this scheduling contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Rtmp,
    HttpFlv,
}

/// Never dial a configured port when its listener was disabled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "ReportedPort", into = "node::ProtocolEndpointInfo")]
pub struct Endpoint(Option<NonZeroU16>);

impl Endpoint {
    pub const fn new(port: Option<NonZeroU16>) -> Self {
        Self(port)
    }

    pub fn port(&self) -> Option<u16> {
        self.0.map(NonZeroU16::get)
    }
}

// Discovery tolerates extensions. An agent report is a closed input, in
// particular it must not be able to advertise a different host.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportedPort {
    enabled: bool,
    port: u16,
}

impl TryFrom<ReportedPort> for Endpoint {
    type Error = &'static str;

    fn try_from(info: ReportedPort) -> Result<Self, Self::Error> {
        if !info.enabled {
            return Ok(Self::default());
        }
        Ok(Self(Some(
            NonZeroU16::new(info.port).ok_or("enabled listener has port zero")?,
        )))
    }
}

impl From<Endpoint> for node::ProtocolEndpointInfo {
    fn from(endpoint: Endpoint) -> Self {
        Self {
            enabled: endpoint.0.is_some(),
            port: endpoint.port().unwrap_or_default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Protocols {
    pub rtmp: Endpoint,
    pub http: Endpoint,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HttpMedia {
    pub playback: Vec<Protocol>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum NodeReport {
    Ready {
        protocols: Protocols,
        http_media: HttpMedia,
        streams: Vec<Stream>,
    },
    Unavailable {},
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "StreamFields")]
pub struct Stream {
    #[serde(flatten, serialize_with = "serialize_key")]
    pub key: StreamIdentifier,
    #[serde(serialize_with = "serialize_publication_id")]
    pub publication_id: PublicationId,
    /// False also covers a closing publication. It still occupies its name.
    pub ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "ResolveFields")]
pub struct ResolveRequest {
    #[serde(flatten, serialize_with = "serialize_key")]
    pub key: StreamIdentifier,
    pub protocol: Protocol,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resolution {
    pub url: String,
}

fn serialize_publication_id<S: Serializer>(
    id: &PublicationId,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(id)
}

fn serialize_key<S: Serializer>(key: &StreamIdentifier, serializer: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;

    let mut map = serializer.serialize_map(Some(2))?;
    map.serialize_entry("app", key.app())?;
    map.serialize_entry("stream", key.stream_name())?;
    map.end()
}

/// Apply the center's byte budget as well as the stream path syntax at ingress.
pub(crate) fn stream_key(
    app: String,
    stream: String,
) -> Result<StreamIdentifier, InvalidStreamValue> {
    if app.len() > MAX_STREAM_SEGMENT_BYTES || stream.len() > MAX_STREAM_SEGMENT_BYTES {
        return Err(InvalidStreamValue::Target);
    }
    StreamIdentifier::new(app, stream)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamFields {
    app: String,
    stream: String,
    publication_id: Uuid,
    ready: bool,
}

impl TryFrom<StreamFields> for Stream {
    type Error = InvalidStreamValue;

    fn try_from(fields: StreamFields) -> Result<Self, Self::Error> {
        Ok(Self {
            key: stream_key(fields.app, fields.stream)?,
            publication_id: fields.publication_id.into(),
            ready: fields.ready,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveFields {
    app: String,
    stream: String,
    protocol: Protocol,
}

impl TryFrom<ResolveFields> for ResolveRequest {
    type Error = InvalidStreamValue;

    fn try_from(fields: ResolveFields) -> Result<Self, Self::Error> {
        Ok(Self {
            key: stream_key(fields.app, fields.stream)?,
            protocol: fields.protocol,
        })
    }
}

#[cfg(test)]
mod tests;
