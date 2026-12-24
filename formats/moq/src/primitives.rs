use std::fmt;

use bytes::{Buf, Bytes};
use serde::{Deserialize, Serialize};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::{QUIC_VARINT_MAX, read_varint_u64_cursor, write_varint_u64},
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
#[wire(name = "location", spec = media_standards::MOQT_14, syntax = "1.4.1",
    reference(spec = media_standards::MOQT_16, clause = "1.4.1", role = syntax))]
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
        wire_codec::quic_varint_len(self.group.0) + wire_codec::quic_varint_len(self.object.0)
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

/// Ordered tuple of up to 32 nonempty opaque namespace fields identifying a broadcast scope.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, WireSchema,
)]
#[wire(
    name = "track_namespace",
    spec = media_standards::MOQT_23,
    syntax = "8.7",
    semantics = "2.4",
)]
#[wire_transient(
    count,
    doc = "Number of fields in the namespace tuple, from zero through 32.",
    constraint = "8.7"
)]
#[wire_transient(
    segment_len,
    unit = "bytes",
    doc = "Byte length of the following nonempty namespace field. All field values together occupy at most 4,096 bytes."
)]
pub struct TrackNamespace(
    #[wire(name = "segment", doc = "Opaque bytes of one namespace field.")] pub Vec<Bytes>,
);

impl TrackNamespace {
    pub const MAX_NAME_BYTES: u64 = 4096;
    pub const MAX_TUPLES: usize = 32;
    pub const YAMS_PREFIX: &'static str = "yams";

    pub fn new(segments: Vec<Bytes>) -> MoqFormatResult<Self> {
        let namespace = Self(segments);
        namespace.checked_len()?;
        Ok(namespace)
    }

    fn check_count(count: u64) -> MoqFormatResult<usize> {
        if count > Self::MAX_TUPLES as u64 {
            return Err(MoqFormatError::InvalidNamespaceLength(count));
        }
        Ok(count as usize)
    }

    fn check_field(total: u64, length: u64, index: Option<usize>) -> MoqFormatResult<usize> {
        if length == 0 {
            return Err(match index {
                Some(i) => MoqFormatError::EmptyNamespaceField(i),
                None => MoqFormatError::ProtocolViolation("empty track name".to_owned()),
            });
        }
        let total = total.saturating_add(length);
        if total > Self::MAX_NAME_BYTES {
            return Err(MoqFormatError::FieldLengthExceeded {
                field: "full_track_name",
                length: total,
                max: Self::MAX_NAME_BYTES,
            });
        }
        Ok(length as usize)
    }

    fn checked_len(&self) -> MoqFormatResult<u64> {
        Self::check_count(self.0.len() as u64)?;
        let mut total = 0;
        for (i, seg) in self.0.iter().enumerate() {
            total += Self::check_field(total, seg.len() as u64, Some(i))? as u64;
        }
        Ok(total)
    }

    fn write_fields(&self, writer: &mut ByteWriter<'_>) {
        writer.write_vi64(self.0.len() as u64);
        for field in &self.0 {
            writer.write_vi64(field.len() as u64);
            writer.write_slice(field);
        }
    }

    /// Build the canonical YAMS namespace `["yams", app, stream_name]`.
    pub fn from_yams_stream(app: &str, stream_name: &str) -> Self {
        Self(vec![
            Bytes::from_static(Self::YAMS_PREFIX.as_bytes()),
            Bytes::copy_from_slice(app.as_bytes()),
            Bytes::copy_from_slice(stream_name.as_bytes()),
        ])
    }

    /// Extract `(app, stream_name)` from either `["yams", app, stream]` or `[app, stream]`.
    pub fn to_yams_stream(&self) -> Option<(&str, &str)> {
        match self.0.as_slice() {
            [prefix, app, stream] if prefix == Self::YAMS_PREFIX => Some((
                std::str::from_utf8(app).ok()?,
                std::str::from_utf8(stream).ok()?,
            )),
            [app, stream] => Some((
                std::str::from_utf8(app).ok()?,
                std::str::from_utf8(stream).ok()?,
            )),
            [single] => std::str::from_utf8(single).ok()?.split_once('/'),
            _ => None,
        }
    }

    pub fn starts_with_prefix(&self, prefix: &TrackNamespace) -> bool {
        self.0.len() >= prefix.0.len() && self.0[..prefix.0.len()] == prefix.0[..]
    }

    pub fn encoded_len(&self) -> usize {
        wire_codec::vi64_len(self.0.len() as u64)
            + self
                .0
                .iter()
                .map(|s| wire_codec::vi64_len(s.len() as u64) + s.len())
                .sum::<usize>()
    }
}

impl WireInspect for TrackNamespace {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let count = cursor.try_map_vi64(f.count, Self::check_count)?;
        let mut segments = Vec::with_capacity(count);
        let mut total = 0;
        for i in 0..count {
            let len = cursor.try_map_vi64(f.segment_len, |length| {
                Self::check_field(total, length, Some(i))
            })?;
            total += len as u64;
            segments.push(
                cursor
                    .bytes_indexed(f.segment, i as u32, len)
                    .map_err(|e| MoqFormatError::wire_field("track_namespace.segment", e))?,
            );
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
        self.checked_len()?;
        self.write_fields(writer);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

fn display_field(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match std::str::from_utf8(bytes) {
        Ok(text) => f.write_str(text),
        Err(_) => write!(f, "{}", bytes.escape_ascii()),
    }
}

impl fmt::Display for TrackNamespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, field) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("/")?;
            }
            display_field(field, f)?;
        }
        Ok(())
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
)]
#[wire_transient(name_len, unit = "bytes", doc = "Byte length of the track name.")]
pub struct FullTrackName {
    /// Hierarchical track namespace prefix.
    #[wire(syntax = "8.7")]
    pub namespace: TrackNamespace,
    /// Nonempty opaque byte sequence identifying a single track within the namespace.
    pub name: Bytes,
}

impl FullTrackName {
    pub const CATALOG_TRACK_NAME: &'static str = "catalog";
    pub const VIDEO_TRACK_NAME: &'static str = "video";
    pub const AUDIO_TRACK_NAME: &'static str = "audio";

    pub fn new(namespace: TrackNamespace, name: impl AsRef<[u8]>) -> Self {
        Self {
            namespace,
            name: Bytes::copy_from_slice(name.as_ref()),
        }
    }

    /// Text profiles such as MSF interpret the opaque name at the profile boundary.
    pub fn name_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.name).ok()
    }

    pub fn encoded_len(&self) -> usize {
        self.namespace.encoded_len()
            + wire_codec::vi64_len(self.name.len() as u64)
            + self.name.len()
    }
}

impl WireInspect for FullTrackName {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let namespace = cursor.scope(f.namespace, TrackNamespace::decode_wire)?;
        let namespace_len = namespace.0.iter().map(|s| s.len() as u64).sum();
        let len = cursor.try_map_vi64(f.name_len, |length| {
            TrackNamespace::check_field(namespace_len, length, None)
        })?;
        let name = cursor
            .bytes(f.name, len)
            .map_err(|e| MoqFormatError::wire_field("full_track_name.name", e))?;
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
        TrackNamespace::check_field(self.namespace.checked_len()?, self.name.len() as u64, None)?;
        self.namespace.write_fields(writer);
        writer.write_vi64(self.name.len() as u64);
        writer.write_slice(&self.name);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl fmt::Display for FullTrackName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}::", self.namespace)?;
        display_field(&self.name, f)
    }
}
