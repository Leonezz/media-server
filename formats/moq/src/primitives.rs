use std::fmt;

use serde::{Deserialize, Serialize};
use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{
        QUIC_VARINT_MAX, QuicVarInt, read_varint_string_cursor, read_varint_u64_cursor,
        varint_bytes_encoded_len, write_varint_str, write_varint_u64,
    },
};

/// Normative ALPN identifier for finalized IETF MOQT over raw QUIC.
pub const ALPN_MOQT: &[u8] = b"moqt";
/// Draft-specific ALPN identifier for MOQT draft-23 over raw QUIC.
pub const ALPN_MOQT_DRAFT23: &[u8] = b"moqt-23";
/// HTTP/3 ALPN identifier used for WebTransport over HTTP/3.
pub const ALPN_H3: &[u8] = b"h3";

/// Strongly-typed MOQT protocol version identifier (`draft-ietf-moq-transport` main branch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MoqtVersion {
    /// Finalized MOQT v1 (`0x00000001`).
    V1,
    /// IETF `draft-ietf-moq-transport-23` (`0xff000017`).
    Draft23,
    /// Other IETF draft revision (`0xff000000 | draft_number`).
    Draft(u8),
    /// Vendor or experimental version identifier.
    Custom(u64),
}

impl MoqtVersion {
    pub const DRAFT_PREFIX: u64 = 0xff00_0000;

    pub const fn to_wire(self) -> u64 {
        match self {
            Self::V1 => 0x0000_0001,
            Self::Draft23 => 0xff00_0017,
            Self::Draft(n) => Self::DRAFT_PREFIX | (n as u64),
            Self::Custom(v) => v,
        }
    }

    pub const fn from_wire(raw: u64) -> Self {
        match raw {
            0x0000_0001 => Self::V1,
            0xff00_0017 => Self::Draft23,
            v if (v & 0xffff_ff00) == Self::DRAFT_PREFIX => Self::Draft((v & 0xff) as u8),
            v => Self::Custom(v),
        }
    }

    pub const fn is_supported_default(self) -> bool {
        matches!(self, Self::V1 | Self::Draft23 | Self::Draft(20..=26))
    }
}

impl fmt::Display for MoqtVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V1 => write!(f, "moqt-v1"),
            Self::Draft23 => write!(f, "draft-ietf-moq-transport-23"),
            Self::Draft(n) => write!(f, "draft-ietf-moq-transport-{n:02}"),
            Self::Custom(v) => write!(f, "custom({v:#x})"),
        }
    }
}

/// Session-scoped request identifier.
/// Clients allocate even IDs (`0, 2, 4, ...`); servers allocate odd IDs (`1, 3, 5, ...`).
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct RequestId(pub u64);

impl RequestId {
    pub const CLIENT_INITIAL: Self = Self(0);
    pub const SERVER_INITIAL: Self = Self(1);

    #[inline]
    pub const fn is_client_initiated(self) -> bool {
        (self.0 & 1) == 0
    }

    #[inline]
    pub const fn is_server_initiated(self) -> bool {
        (self.0 & 1) == 1
    }

    #[inline]
    pub const fn next_id(self) -> Option<Self> {
        match self.0.checked_add(2) {
            Some(v) if v <= QUIC_VARINT_MAX => Some(Self(v)),
            _ => None,
        }
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct TrackAlias(pub u64);

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct GroupId(pub u64);

impl GroupId {
    #[inline]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct SubgroupId(pub u64);

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct ObjectId(pub u64);

impl ObjectId {
    #[inline]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Subscriber delivery priority (`0` highest urgency .. `255` lowest urgency, default `128`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SubscriberPriority(pub u8);

impl Default for SubscriberPriority {
    fn default() -> Self {
        Self(128)
    }
}

/// Publisher delivery priority (`0` highest urgency .. `255` lowest urgency, default `128`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PublisherPriority(pub u8);

impl Default for PublisherPriority {
    fn default() -> Self {
        Self(128)
    }
}

/// Two-dimensional object coordinate `(Group, Object)` within a track.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    WireSchema,
)]
#[wire(name = "location", spec = media_standards::MOQT_23, syntax = "8.2")]
pub struct Location {
    /// Group identifier within the track.
    pub group: GroupId,
    /// Object identifier within the group.
    pub object: ObjectId,
}

impl Location {
    pub const ZERO: Self = Self {
        group: GroupId(0),
        object: ObjectId(0),
    };

    pub const fn encoded_len(self) -> usize {
        QuicVarInt::encoded_len(self.group.0) + QuicVarInt::encoded_len(self.object.0)
    }
}

impl WireInspect for Location {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let group = GroupId(read_varint_u64_cursor(cursor, f.group, "location.group")?);
        let object = ObjectId(read_varint_u64_cursor(cursor, f.object, "location.object")?);
        Ok(Self { group, object })
    }
}

impl WireDecode for Location {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Location {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        write_varint_u64(writer, self.group.0)?;
        write_varint_u64(writer, self.object.0)?;
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

/// Ordered tuple of `1..=32` namespace segments identifying a broadcast scope.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, WireSchema,
)]
#[wire(
    name = "track_namespace",
    spec = media_standards::MOQT_23,
    syntax = "8.7",
    semantics = "2.4",
    note = "Implementation requires 1..=32 UTF-8 elements; MOQT draft-23 permits 0..=32 opaque byte fields."
)]
#[wire_transient(
    count,
    doc = "Number of namespace tuple elements.",
    constraint = "8.7",
    note = "Parser enforces 1..=32 elements; MOQT draft-23 permits 0..=32."
)]
#[wire_transient(
    segment_len,
    unit = "bytes",
    doc = "Byte length of the following namespace element."
)]
pub struct TrackNamespace(
    #[wire(name = "segment", doc = "Namespace tuple element decoded as UTF-8.")] pub Vec<String>,
);

impl TrackNamespace {
    pub const MIN_TUPLES: usize = 1;
    pub const MAX_TUPLES: usize = 32;
    pub const YAMS_PREFIX: &'static str = "yams";

    pub fn new(segments: Vec<String>) -> MoqFormatResult<Self> {
        if !(Self::MIN_TUPLES..=Self::MAX_TUPLES).contains(&segments.len()) {
            return Err(MoqFormatError::InvalidNamespaceLength(segments.len()));
        }
        Ok(Self(segments))
    }

    /// Build the canonical YAMS namespace `["yams", app, stream_name]`.
    pub fn from_yams_stream(app: &str, stream_name: &str) -> Self {
        Self(vec![
            Self::YAMS_PREFIX.to_owned(),
            app.to_owned(),
            stream_name.to_owned(),
        ])
    }

    /// Extract `(app, stream_name)` from either `["yams", app, stream]` or `[app, stream]`.
    pub fn to_yams_stream(&self) -> Option<(&str, &str)> {
        match self.0.as_slice() {
            [prefix, app, stream] if prefix == Self::YAMS_PREFIX => {
                Some((app.as_str(), stream.as_str()))
            }
            [app, stream] => Some((app.as_str(), stream.as_str())),
            [single] => single.split_once('/'),
            _ => None,
        }
    }

    pub fn starts_with_prefix(&self, prefix: &TrackNamespace) -> bool {
        self.0.len() >= prefix.0.len() && self.0[..prefix.0.len()] == prefix.0[..]
    }

    pub fn encoded_len(&self) -> usize {
        QuicVarInt::encoded_len(self.0.len() as u64)
            + self
                .0
                .iter()
                .map(|s| varint_bytes_encoded_len(s.as_bytes()))
                .sum::<usize>()
    }
}

impl WireInspect for TrackNamespace {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let count = read_varint_u64_cursor(cursor, f.count, "track_namespace.count")? as usize;
        if !(Self::MIN_TUPLES..=Self::MAX_TUPLES).contains(&count) {
            return Err(MoqFormatError::InvalidNamespaceLength(count));
        }
        let mut segments = Vec::with_capacity(count);
        for _ in 0..count {
            segments.push(read_varint_string_cursor(
                cursor,
                f.segment_len,
                f.segment,
                "track_namespace.segment",
            )?);
        }
        Ok(Self(segments))
    }
}

impl WireDecode for TrackNamespace {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackNamespace {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if !(Self::MIN_TUPLES..=Self::MAX_TUPLES).contains(&self.0.len()) {
            return Err(MoqFormatError::InvalidNamespaceLength(self.0.len()));
        }
        write_varint_u64(writer, self.0.len() as u64)?;
        for seg in &self.0 {
            write_varint_str(writer, seg)?;
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl fmt::Display for TrackNamespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.join("/"))
    }
}

/// Fully qualified MOQT track identity (`TrackNamespace` + `TrackName`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, WireSchema,
)]
#[wire(
    name = "full_track_name",
    spec = media_standards::MOQT_23,
    semantics = "2.4",
    note = "Track name is decoded as UTF-8; MOQT draft-23 defines it as a non-empty opaque byte sequence."
)]
#[wire_transient(name_len, unit = "bytes", doc = "Byte length of the track name.")]
pub struct FullTrackName {
    /// Hierarchical track namespace prefix.
    #[wire(syntax = "8.7")]
    pub namespace: TrackNamespace,
    /// Track name identifying a single track within the namespace.
    pub name: String,
}

impl FullTrackName {
    pub const CATALOG_TRACK_NAME: &'static str = "catalog";
    pub const VIDEO_TRACK_NAME: &'static str = "video";
    pub const AUDIO_TRACK_NAME: &'static str = "audio";

    pub fn new(namespace: TrackNamespace, name: impl Into<String>) -> Self {
        Self {
            namespace,
            name: name.into(),
        }
    }

    pub fn encoded_len(&self) -> usize {
        self.namespace.encoded_len() + varint_bytes_encoded_len(self.name.as_bytes())
    }
}

impl WireInspect for FullTrackName {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let namespace = cursor.scope(f.namespace, TrackNamespace::decode_wire)?;
        let name = read_varint_string_cursor(cursor, f.name_len, f.name, "full_track_name.name")?;
        Ok(Self { namespace, name })
    }
}

impl WireDecode for FullTrackName {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for FullTrackName {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.namespace.encode(writer)?;
        write_varint_str(writer, &self.name)?;
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl fmt::Display for FullTrackName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}::{}", self.namespace, self.name)
    }
}
