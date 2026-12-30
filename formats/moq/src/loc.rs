use std::{borrow::Cow, num::NonZeroU64, str::FromStr};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::transport::params::TrackPropertySummary;

use crate::{
    codec_id::WebCodecsCodec,
    errors::{MoqFormatError, MoqFormatResult},
    transport::kvp::{
        RawKeyValuePair, RawParamValue, decode_loc_properties, encode_length_prefixed_kvps,
        encode_single_stream_kvps, length_prefixed,
    },
};

/// A microsecond media clock is explicit. An absent clock denotes Unix time.
pub const LOC_MICROSECOND_TIMESCALE: u64 = 1_000_000;

/// Video Frame Marking bitfield carried in LOC property `0x09`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(
    name = "video_frame_marking",
    spec = media_standards::RFC9626,
    syntax = "3.1",
    semantics = "3.1",
    reference(spec = media_standards::LOC_05, clause = "2.3.2.2", role = semantics),
)]
#[wire_transient(
    flags,
    domain = Bitmask,
    doc = "First octet containing S, E, I, D, B flags and 3-bit TID."
)]
pub struct VideoFrameMarking {
    /// `S` bit (`0x80`): Start of Frame.
    #[wire(domain = Flag)]
    pub start_of_frame: bool,
    /// `E` bit (`0x40`): End of Frame.
    #[wire(domain = Flag)]
    pub end_of_frame: bool,
    /// `I` bit (`0x20`): Independent (keyframe / IDR decodable without prior frames).
    #[wire(domain = Flag)]
    pub independent: bool,
    /// `D` bit (`0x10`): Discardable (non-reference frame safe for relay dropping).
    #[wire(domain = Flag)]
    pub discardable: bool,
    /// `B` bit (`0x08`): Base Layer Sync.
    #[wire(domain = Flag)]
    pub base_layer_sync: bool,
    /// `TID` (`0x07`): 3-bit temporal layer identifier (`0..=7`).
    #[wire(domain = Identifier, note = "3-bit value (0..=7).")]
    pub temporal_layer_id: u8,
    /// Optional 8-bit spatial or quality Layer ID (LID).
    #[wire(domain = Identifier)]
    pub spatial_layer_id: Option<u8>,
    /// Optional third byte `TL0PICIDX`.
    #[wire(
        domain = Numeric,
        note = "8-bit cyclic Temporal Layer 0 Picture Index; present only when LID is present."
    )]
    pub tl0_pic_idx: Option<u8>,
}

impl VideoFrameMarking {
    pub const fn keyframe() -> Self {
        Self {
            start_of_frame: true,
            end_of_frame: true,
            independent: true,
            discardable: false,
            base_layer_sync: true,
            temporal_layer_id: 0,
            spatial_layer_id: None,
            tl0_pic_idx: None,
        }
    }

    pub const fn delta_frame(discardable: bool) -> Self {
        Self {
            start_of_frame: true,
            end_of_frame: true,
            independent: false,
            discardable,
            base_layer_sync: false,
            temporal_layer_id: 0,
            spatial_layer_id: None,
            tl0_pic_idx: None,
        }
    }

    #[inline]
    pub fn to_bytes(self) -> MoqFormatResult<Bytes> {
        self.encode_to_bytes()
    }

    #[inline]
    pub fn from_bytes(raw: &[u8]) -> MoqFormatResult<Self> {
        Self::decode_exact(raw)
    }
}

impl WireInspect for VideoFrameMarking {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let len = cursor.remaining();
        if !(1..=3).contains(&len) {
            return Err(MoqFormatError::InvalidLocProperty {
                property_id: LocProperty::ID_VIDEO_FRAME_MARKING,
                reason: format!("expected 1..=3 bytes, got {len}"),
            });
        }
        let (
            start_of_frame,
            end_of_frame,
            independent,
            discardable,
            base_layer_sync,
            temporal_layer_id,
        ) = cursor.msb_fields::<1, _, _, MoqFormatError, _>(f.flags, |b| {
            Ok((
                b.bit(f.start_of_frame)?,
                b.bit(f.end_of_frame)?,
                b.bit(f.independent)?,
                b.bit(f.discardable)?,
                b.bit(f.base_layer_sync)?,
                b.bits(f.temporal_layer_id, 3)? as u8,
            ))
        })?;
        let spatial_layer_id = if cursor.has_remaining() {
            Some(cursor.u8(f.spatial_layer_id)?)
        } else {
            None
        };
        let tl0_pic_idx = if cursor.has_remaining() {
            Some(cursor.u8(f.tl0_pic_idx)?)
        } else {
            None
        };
        Ok(Self {
            start_of_frame,
            end_of_frame,
            independent,
            discardable,
            base_layer_sync,
            temporal_layer_id,
            spatial_layer_id,
            tl0_pic_idx,
        })
    }
}

impl WireDecode for VideoFrameMarking {
    type Error = MoqFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for VideoFrameMarking {
    type Error = MoqFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.temporal_layer_id > 7 {
            return Err(MoqFormatError::InvalidLocProperty {
                property_id: LocProperty::ID_VIDEO_FRAME_MARKING,
                reason: format!("temporal_layer_id {} > 7", self.temporal_layer_id),
            });
        }
        if self.tl0_pic_idx.is_some() && self.spatial_layer_id.is_none() {
            return Err(MoqFormatError::InvalidLocProperty {
                property_id: LocProperty::ID_VIDEO_FRAME_MARKING,
                reason: "tl0_pic_idx requires spatial_layer_id byte".to_owned(),
            });
        }
        let b0 = (u8::from(self.start_of_frame) << 7)
            | (u8::from(self.end_of_frame) << 6)
            | (u8::from(self.independent) << 5)
            | (u8::from(self.discardable) << 4)
            | (u8::from(self.base_layer_sync) << 3)
            | (self.temporal_layer_id & 0x07);
        writer.write_u8(b0);
        if let Some(lid) = self.spatial_layer_id {
            writer.write_u8(lid);
            if let Some(tl0) = self.tl0_pic_idx {
                writer.write_u8(tl0);
            }
        }
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        1 + usize::from(self.spatial_layer_id.is_some()) + usize::from(self.tl0_pic_idx.is_some())
    }
}

/// RFC 6464 client-to-mixer audio level carried in LOC property `0x0C`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioLevel {
    /// `V` bit (`0x80`): Voice activity indicator.
    pub voice_activity: bool,
    /// 7-bit magnitude in `-dBov` (`0..=127`, where `0` is 0 dBov digital full-scale, `127` is silence).
    pub magnitude_dbov: u8,
}

impl AudioLevel {
    pub fn new(voice_activity: bool, magnitude_dbov: u8) -> MoqFormatResult<Self> {
        if magnitude_dbov > 127 {
            return Err(MoqFormatError::InvalidLocProperty {
                property_id: LocProperty::ID_AUDIO_LEVEL,
                reason: format!("audio level magnitude {magnitude_dbov} > 127"),
            });
        }
        Ok(Self {
            voice_activity,
            magnitude_dbov,
        })
    }

    #[inline]
    pub const fn to_wire(self) -> u64 {
        ((self.voice_activity as u64) << 7) | ((self.magnitude_dbov & 0x7F) as u64)
    }

    pub fn from_wire(val: u64) -> MoqFormatResult<Self> {
        if val > 0xFF {
            return Err(MoqFormatError::InvalidLocProperty {
                property_id: LocProperty::ID_AUDIO_LEVEL,
                reason: format!("audio level varint {val:#x} exceeds 1-byte RFC 6464 layout"),
            });
        }
        Ok(Self {
            voice_activity: (val & 0x80) != 0,
            magnitude_dbov: (val & 0x7F) as u8,
        })
    }
}

/// draft-ietf-moq-loc-05 §2.3, §6. Track and Object Properties.
#[derive(Clone, PartialEq, Eq, wire_codec::InspectLabel)]
pub enum LocProperty {
    /// `0x08` (even): Timestamp units per second (`vi64`, must be non-zero).
    Timescale(NonZeroU64),
    /// `0x09` (odd): RFC 9626 Video Frame Marking bytes (`1..=3` bytes).
    VideoFrameMarking(VideoFrameMarking),
    /// `0x0C` (even): RFC 6464 Audio Level (`vi64`).
    AudioLevel(AudioLevel),
    /// `0x0D` (odd): Video codec decoder configuration extradata (`AvcDecoderConfigurationRecord`, etc.).
    VideoConfig(Bytes),
    /// `0x0F` (odd): Audio codec decoder configuration extradata (`AudioSpecificConfig`, `OpusHead`, etc.).
    AudioConfig(Bytes),
    /// `0x10` (even): Presentation timestamp in `Timescale` ticks (`vi64`).
    Timestamp(u64),
    /// `0x11` (odd): WebCodecs UTF-8 codec string (e.g. `avc1.64001f`, `opus`).
    CodecString(WebCodecsCodec),
    /// Unrecognized extension property preserved for relay/subscriber forward compatibility.
    Unknown(RawKeyValuePair),
}

impl std::fmt::Debug for LocProperty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VideoConfig(bytes) => f
                .debug_tuple("VideoConfigBytes")
                .field(&bytes.len())
                .finish(),
            Self::AudioConfig(bytes) => f
                .debug_tuple("AudioConfigBytes")
                .field(&bytes.len())
                .finish(),
            Self::CodecString(WebCodecsCodec::Custom(_)) => f.write_str("CodecString(Custom)"),
            Self::CodecString(codec) => f.debug_tuple("CodecString").field(codec).finish(),
            Self::Timescale(n) => f.debug_tuple("Timescale").field(n).finish(),
            Self::Timestamp(n) => f.debug_tuple("Timestamp").field(n).finish(),
            Self::AudioLevel(level) => f.debug_tuple("AudioLevel").field(level).finish(),
            Self::VideoFrameMarking(marking) => {
                f.debug_tuple("VideoFrameMarking").field(marking).finish()
            }
            Self::Unknown(raw) => f
                .debug_struct("Unknown")
                .field("key", &raw.key)
                .finish_non_exhaustive(),
        }
    }
}

impl LocProperty {
    pub const ID_TIMESCALE: u64 = 0x08;
    pub const ID_VIDEO_FRAME_MARKING: u64 = 0x09;
    pub const ID_AUDIO_LEVEL: u64 = 0x0C;
    pub const ID_VIDEO_CONFIG: u64 = 0x0D;
    pub const ID_AUDIO_CONFIG: u64 = 0x0F;
    pub const ID_TIMESTAMP: u64 = 0x10;
    pub const ID_CODEC_STRING: u64 = 0x11;

    pub const fn id(&self) -> u64 {
        match self {
            Self::Timescale(_) => Self::ID_TIMESCALE,
            Self::Timestamp(_) => Self::ID_TIMESTAMP,
            Self::VideoFrameMarking(_) => Self::ID_VIDEO_FRAME_MARKING,
            Self::AudioLevel(_) => Self::ID_AUDIO_LEVEL,
            Self::VideoConfig(_) => Self::ID_VIDEO_CONFIG,
            Self::AudioConfig(_) => Self::ID_AUDIO_CONFIG,
            Self::CodecString(_) => Self::ID_CODEC_STRING,
            Self::Unknown(raw) => raw.key,
        }
    }

    pub fn to_raw(&self) -> MoqFormatResult<RawKeyValuePair> {
        match self {
            Self::Timescale(ts) => RawKeyValuePair::even(Self::ID_TIMESCALE, ts.get()),
            Self::VideoFrameMarking(m) => {
                RawKeyValuePair::odd(Self::ID_VIDEO_FRAME_MARKING, m.to_bytes()?)
            }
            Self::AudioLevel(lvl) => RawKeyValuePair::even(Self::ID_AUDIO_LEVEL, lvl.to_wire()),
            Self::VideoConfig(cfg) => RawKeyValuePair::odd(Self::ID_VIDEO_CONFIG, cfg.clone()),
            Self::AudioConfig(cfg) => RawKeyValuePair::odd(Self::ID_AUDIO_CONFIG, cfg.clone()),
            Self::Timestamp(ts) => RawKeyValuePair::even(Self::ID_TIMESTAMP, *ts),
            Self::CodecString(codec) => RawKeyValuePair::odd(
                Self::ID_CODEC_STRING,
                Bytes::copy_from_slice(codec.to_string().as_bytes()),
            ),
            Self::Unknown(raw) => {
                raw.validate()?;
                Ok(raw.clone())
            }
        }
    }

    pub fn from_raw(raw: RawKeyValuePair) -> MoqFormatResult<Self> {
        match (raw.key, raw.value) {
            (Self::ID_TIMESCALE, RawParamValue::VarInt(v)) => {
                let nz = NonZeroU64::new(v).ok_or_else(|| MoqFormatError::InvalidLocProperty {
                    property_id: Self::ID_TIMESCALE,
                    reason: "timescale cannot be zero".to_owned(),
                })?;
                Ok(Self::Timescale(nz))
            }
            // LOC-05 allows four octets, but RFC 9626 defines fields only
            // through TL0PICIDX. Preserve a longer value without guessing its layout.
            (Self::ID_VIDEO_FRAME_MARKING, RawParamValue::Bytes(b)) if b.len() == 4 => Ok(
                Self::Unknown(RawKeyValuePair::odd(Self::ID_VIDEO_FRAME_MARKING, b)?),
            ),
            (Self::ID_VIDEO_FRAME_MARKING, RawParamValue::Bytes(b)) => {
                Ok(Self::VideoFrameMarking(VideoFrameMarking::from_bytes(&b)?))
            }
            (Self::ID_AUDIO_LEVEL, RawParamValue::VarInt(v)) => {
                Ok(Self::AudioLevel(AudioLevel::from_wire(v)?))
            }
            (Self::ID_VIDEO_CONFIG, RawParamValue::Bytes(b)) => Ok(Self::VideoConfig(b)),
            (Self::ID_AUDIO_CONFIG, RawParamValue::Bytes(b)) => Ok(Self::AudioConfig(b)),
            (Self::ID_TIMESTAMP, RawParamValue::VarInt(ts)) => Ok(Self::Timestamp(ts)),
            (Self::ID_CODEC_STRING, RawParamValue::Bytes(b)) => {
                let s = std::str::from_utf8(&b).map_err(|source| MoqFormatError::InvalidUtf8 {
                    field: "loc.codec_string",
                    source,
                })?;
                Ok(Self::CodecString(WebCodecsCodec::from_str(s).unwrap()))
            }
            (key, value) => Ok(Self::Unknown(RawKeyValuePair { key, value })),
        }
    }

    pub fn encode_object_properties(
        props: &[Self],
        writer: &mut ByteWriter<'_>,
    ) -> MoqFormatResult<()> {
        let mut raw = Vec::with_capacity(props.len());
        for p in props {
            raw.push(p.to_raw()?);
        }
        encode_length_prefixed_kvps(&raw, writer)
    }

    pub fn decode_object_properties<C: ByteCursor>(reader: &mut C) -> MoqFormatResult<Vec<Self>> {
        length_prefixed(reader, "loc_object_properties", decode_loc_properties)
    }

    /// Decode an already length-delimited LOC properties body.
    pub fn decode_object_properties_body<C: ByteCursor>(
        reader: &mut C,
    ) -> MoqFormatResult<Vec<Self>> {
        decode_loc_properties(reader)
    }
}

/// An already delimited Object Properties body, as retained by WireTap.
/// The length belongs to the enclosing MOQT record.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "loc_object_properties",
    spec = media_standards::LOC_05,
    semantics = "2.3",
    reference(spec = media_standards::MOQT_23, clause = "8.3", role = syntax),
    reference(spec = media_standards::MOQT_23, clause = "11.1.2", role = syntax)
)]
pub struct LocObjectProperties {
    /// Delta-coded property list carrying timing, decoder configuration and other metadata for one object.
    #[wire(domain = Structure)]
    pub properties: Vec<LocProperty>,
}

impl WireInspect for LocObjectProperties {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> MoqFormatResult<Self> {
        let properties = cursor.scope(
            Self::F.properties,
            LocProperty::decode_object_properties_body,
        )?;
        Ok(Self { properties })
    }
}

impl WireDecode for LocObjectProperties {
    type Error = MoqFormatError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for LocObjectProperties {
    type Error = MoqFormatError;
    fn encode(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let raw = self
            .properties
            .iter()
            .map(LocProperty::to_raw)
            .collect::<MoqFormatResult<Vec<_>>>()?;
        encode_single_stream_kvps(&raw, writer)
    }
}

/// Decode the endpoint's view of PUBLISH, SUBSCRIBE_OK, or REQUEST_OK
/// properties. The transport retains the original pairs for forwarding.
pub fn decode_track_properties(
    properties: &[RawKeyValuePair],
) -> MoqFormatResult<Vec<LocProperty>> {
    if TrackPropertySummary::parse(properties)?.malformed {
        return Err(MoqFormatError::KeyValueFormatting(
            "malformed track properties".into(),
        ));
    }
    let mut decoded = Vec::with_capacity(properties.len());
    for pair in properties {
        decoded.push(LocProperty::from_raw(pair.clone())?);
    }
    if let Cow::Owned(expanded) = resolved_properties(&decoded)? {
        decoded = expanded;
    }
    LocHeaderView::from_track_properties(&decoded)?;
    Ok(decoded)
}

/// MOQT-23 §10.7. Endpoints search both lists. Preserve the immutable
/// bytes on the transport object, using a temporary view only when present.
/// Never recurse on another IMMUTABLE_PROPERTIES key.
pub(crate) fn resolved_properties(
    props: &[LocProperty],
) -> MoqFormatResult<Cow<'_, [LocProperty]>> {
    let immutable = TrackPropertySummary::IMMUTABLE_PROPERTIES;
    let Some(index) = props.iter().position(|p| p.id() == immutable) else {
        return Ok(Cow::Borrowed(props));
    };
    let invalid = || MoqFormatError::InvalidLocProperty {
        property_id: immutable,
        reason: "malformed or nested immutable properties".into(),
    };
    let LocProperty::Unknown(RawKeyValuePair {
        value: RawParamValue::Bytes(bytes),
        ..
    }) = &props[index]
    else {
        return Err(invalid());
    };
    if props[index + 1..].iter().any(|p| p.id() == immutable) {
        return Err(invalid());
    }
    let nested = decode_loc_properties(&mut ByteReader::new(bytes.clone()))?;
    if nested.iter().any(|p| p.id() == immutable) {
        return Err(invalid());
    }
    let mut expanded = Vec::with_capacity(props.len() - 1 + nested.len());
    expanded.extend_from_slice(&props[..index]);
    expanded.extend(nested);
    expanded.extend_from_slice(&props[index + 1..]);
    Ok(Cow::Owned(expanded))
}

/// Structured view helper over a slice of [`LocProperty`] items.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct LocHeaderView {
    pub timescale: Option<NonZeroU64>,
    pub timestamp: Option<u64>,
    pub video_frame_marking: Option<VideoFrameMarking>,
    pub audio_level: Option<AudioLevel>,
    pub video_config: Option<Bytes>,
    pub audio_config: Option<Bytes>,
    pub codec_string: Option<WebCodecsCodec>,
}

/// LOC-05 §§2.3.1.1–2. Wall-clock and media timestamps may share a
/// numerical scale but do not share an epoch.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum LocTimestamp {
    UnixMicros(u64),
    Media { ticks: u64, timescale: NonZeroU64 },
}

impl LocTimestamp {
    /// Round once at the nanosecond boundary and reject out-of-range values.
    pub fn nanoseconds(self) -> Option<u64> {
        match self {
            Self::UnixMicros(us) => us.checked_mul(1_000),
            Self::Media { ticks, timescale } => {
                let scale = u128::from(timescale.get());
                u64::try_from((u128::from(ticks) * 1_000_000_000 + scale / 2) / scale).ok()
            }
        }
    }
}

impl std::fmt::Debug for LocHeaderView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocHeaderView")
            .field("timestamp", &self.timestamp)
            .field("timescale", &self.timescale)
            .field(
                "video_config_bytes",
                &self.video_config.as_ref().map(Bytes::len),
            )
            .field(
                "audio_config_bytes",
                &self.audio_config.as_ref().map(Bytes::len),
            )
            .finish_non_exhaustive()
    }
}

impl LocHeaderView {
    pub fn from_object_properties(props: &[LocProperty]) -> MoqFormatResult<Self> {
        Self::parse(props, false)
    }

    pub fn from_track_properties(props: &[LocProperty]) -> MoqFormatResult<Self> {
        Self::parse(props, true)
    }

    fn parse(props: &[LocProperty], on_track: bool) -> MoqFormatResult<Self> {
        let mut view = Self::default();
        let mut seen = 0u32;
        let props = resolved_properties(props)?;
        for p in props.iter() {
            let id = p.id();
            if !on_track
                && matches!(
                    id,
                    TrackPropertySummary::DEFAULT_PUBLISHER_PRIORITY
                        | TrackPropertySummary::DEFAULT_PUBLISHER_GROUP_ORDER
                        | TrackPropertySummary::DYNAMIC_GROUPS
                        | TrackPropertySummary::MAX_CACHE_DURATION
                )
            {
                return Err(MoqFormatError::InvalidLocProperty {
                    property_id: id,
                    reason: "track-only property on an object".into(),
                });
            }
            if on_track
                && matches!(
                    id,
                    LocProperty::ID_TIMESTAMP
                        | LocProperty::ID_AUDIO_LEVEL
                        | LocProperty::ID_VIDEO_FRAME_MARKING
                )
            {
                return Err(MoqFormatError::InvalidLocProperty {
                    property_id: id,
                    reason: "object-only property on a track".into(),
                });
            }
            // Unknown extension IDs can have their own repetition rules.
            if !matches!(p, LocProperty::Unknown(_)) || id == LocProperty::ID_VIDEO_FRAME_MARKING {
                let bit = 1u32 << id;
                if seen & bit != 0 {
                    return Err(MoqFormatError::InvalidLocProperty {
                        property_id: id,
                        reason: "duplicate LOC property".into(),
                    });
                }
                seen |= bit;
            }
            match p {
                LocProperty::Timescale(v) => view.timescale = Some(*v),
                LocProperty::Timestamp(v) => view.timestamp = Some(*v),
                LocProperty::VideoFrameMarking(v) => view.video_frame_marking = Some(*v),
                LocProperty::AudioLevel(v) => view.audio_level = Some(*v),
                LocProperty::VideoConfig(v) => view.video_config = Some(v.clone()),
                LocProperty::AudioConfig(v) => view.audio_config = Some(v.clone()),
                LocProperty::CodecString(v) => view.codec_string = Some(v.clone()),
                LocProperty::Unknown(_) => {}
            }
        }
        Ok(view)
    }

    pub fn presentation_time(&self, track_timescale: Option<NonZeroU64>) -> Option<LocTimestamp> {
        let ticks = self.timestamp?;
        Some(match self.timescale.or(track_timescale) {
            Some(timescale) => LocTimestamp::Media { ticks, timescale },
            None => LocTimestamp::UnixMicros(ticks),
        })
    }

    pub fn timestamp_ns(&self, track_timescale: Option<NonZeroU64>) -> Option<u64> {
        self.presentation_time(track_timescale)?.nanoseconds()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_string_uses_the_loc_registration_for_the_resolved_property_key() {
        use wire_codec::{BitHit, RefOrigin, RefRole, SyntaxValue, ValueKey};

        let raw = &[0x11, 3, b'v', b'p', b'8'][..];
        let report = LocObjectProperties::inspect_slice(raw);
        let body = LocObjectProperties::decode_exact(raw).unwrap();
        assert_eq!(report.parsed.unwrap(), body);
        assert_eq!(
            body.properties,
            [LocProperty::CodecString(WebCodecsCodec::Vp8)]
        );
        assert_eq!(body.encode_to_vec().unwrap(), raw);
        let delta = report.tree.find_by_path("properties.entry[0].key").unwrap();
        assert_eq!(delta.span.byte_range(), 0..1);
        assert_eq!(
            report.tree.node_at_bit(delta.span.start),
            BitHit::Node(delta.id)
        );
        assert!(delta.value_info().is_none());
        let key = report
            .tree
            .find_by_path("properties.entry[0].resolved_key")
            .unwrap();
        assert_eq!(key.span.wire_bits(), 0);
        assert_eq!(key.value, SyntaxValue::UInt(0x11));
        assert_eq!(key.meaning.as_deref(), Some("CODEC_STRING"));
        let row = key.value_info().unwrap();
        assert_eq!(row.key, ValueKey::Exact(0x11));
        assert_eq!(row.label, "CODEC_STRING");
        assert!(key.semantics().sources().any(|(origin, r)| {
            origin == RefOrigin::Value
                && r.spec == &media_standards::LOC_05
                && r.role == RefRole::ValueTable
                && r.clause == Some("6.1")
        }));
        assert!(
            !key.semantics()
                .refs()
                .any(|r| matches!(r.clause, Some("16.4" | "16.8" | "16.11")))
        );
        let table = key.desc.semantics.values.unwrap();
        for id in [0x08, 0x09, 0x0c, 0x0d, 0x0f, 0x10, 0x11] {
            let entry = table.lookup(id).unwrap();
            assert!(
                entry
                    .refs
                    .iter()
                    .any(|r| r.spec == &media_standards::LOC_05 && r.clause == Some("6.1"))
            );
        }
        assert!(
            !table
                .lookup(2)
                .unwrap()
                .refs
                .iter()
                .any(|r| r.spec == &media_standards::LOC_05)
        );
        let value = report
            .tree
            .find_by_path("properties.entry[0].value")
            .unwrap();
        assert_eq!(&raw[value.span.byte_range()], b"vp8");
        let truncated = &[0x80][..];
        let report = LocObjectProperties::inspect_slice(truncated);
        for err in [
            report.parsed.unwrap_err(),
            LocObjectProperties::decode_exact(truncated).unwrap_err(),
        ] {
            assert!(matches!(err, MoqFormatError::TruncatedDeltaKey { .. }));
        }
        assert!(
            report
                .tree
                .find_by_path("properties.entry[0].resolved_key")
                .is_none()
        );
    }

    #[test]
    fn object_body_inspects_each_delta_at_its_original_offset() {
        use wire_codec::{BitHit, NodeStatus};
        // Absolute IDs 8, 9, 16. Empty or complete record prefixes are also
        // valid property lists because the outer length belongs to MOQT.
        let raw = &[8, 30, 1, 1, 0xe0, 7, 9][..];
        let inspected = LocObjectProperties::inspect_slice(raw);
        let body = inspected.parsed.unwrap();
        assert_eq!(body, LocObjectProperties::decode_exact(raw).unwrap());
        assert_eq!(body.encode_to_vec().unwrap(), raw);
        assert_eq!(body.properties[2], LocProperty::Timestamp(9));
        for (i, range) in [(0, 0..2), (1, 2..5), (2, 5..7)] {
            let field = inspected
                .tree
                .find_by_path(&format!("properties.entry[{i}]"))
                .unwrap();
            assert_eq!(field.span.byte_range(), range);
            let key = inspected
                .tree
                .find_by_path(&format!("properties.entry[{i}].key"))
                .unwrap();
            assert_eq!(
                inspected.tree.node_at_bit(key.span.start),
                BitHit::Node(key.id)
            );
        }
        for n in 0..raw.len() {
            let plain = LocObjectProperties::decode_exact(&raw[..n]);
            let traced = LocObjectProperties::inspect_slice(&raw[..n]);
            assert_eq!(plain.is_ok(), traced.parsed.is_ok());
            assert_eq!(plain.is_ok(), matches!(n, 0 | 2 | 5));
        }
        let invalid = LocObjectProperties::inspect_slice(&[8, 0]);
        assert!(invalid.parsed.is_err());
        assert_eq!(
            invalid
                .tree
                .find_by_path("properties.entry[0].value")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
    }

    #[test]
    fn immutable_track_and_object_properties_resolve_once_without_rewriting_the_wrapper() {
        let wrap = |data: &'static [u8]| {
            RawKeyValuePair::odd(
                TrackPropertySummary::IMMUTABLE_PROPERTIES,
                Bytes::from_static(data),
            )
            .unwrap()
        };
        let scale = NonZeroU64::new(30).unwrap();
        let input = wrap(&[0x08, 30, 0x07, 2, 0x12, 0x10]);
        let props = decode_track_properties(std::slice::from_ref(&input)).unwrap();
        assert_eq!(
            props,
            [
                LocProperty::Timescale(scale),
                LocProperty::AudioConfig(Bytes::from_static(&[0x12, 0x10]))
            ]
        );
        assert!(
            decode_track_properties(&[
                input,
                RawKeyValuePair::even(LocProperty::ID_TIMESCALE, 1).unwrap()
            ])
            .is_err()
        );
        let nested = wrap(&[0x0b, 0]);
        assert!(decode_track_properties(std::slice::from_ref(&nested)).is_err());
        assert!(LocHeaderView::from_object_properties(&[LocProperty::Unknown(nested)]).is_err());
        assert!(decode_track_properties(&[wrap(&[0x0d, 3, 0])]).is_err());
        let timestamp = wrap(&[0x10, 9]);
        assert!(decode_track_properties(std::slice::from_ref(&timestamp)).is_err());
        let object = LocProperty::from_raw(timestamp.clone()).unwrap();
        let view = LocHeaderView::from_object_properties(std::slice::from_ref(&object)).unwrap();
        assert_eq!(view.timestamp, Some(9));
        assert_eq!(object.to_raw().unwrap(), timestamp);
        assert!(
            LocHeaderView::from_object_properties(&[object, LocProperty::Timestamp(10)]).is_err()
        );
        let priority =
            RawKeyValuePair::even(TrackPropertySummary::DEFAULT_PUBLISHER_PRIORITY, 10).unwrap();
        assert!(decode_track_properties(std::slice::from_ref(&priority)).is_ok());
        assert!(LocHeaderView::from_object_properties(&[LocProperty::Unknown(priority)]).is_err());
    }

    #[test]
    fn property_scope_and_clock_domain_survive_conversion() {
        let ts = LocProperty::Timestamp(2);
        let media_scale = NonZeroU64::new(3).unwrap();
        assert!(LocHeaderView::from_track_properties(std::slice::from_ref(&ts)).is_err());
        assert!(LocHeaderView::from_object_properties(&[ts.clone(), ts.clone()]).is_err());
        let view = LocHeaderView::from_object_properties(std::slice::from_ref(&ts)).unwrap();
        assert_eq!(
            view.presentation_time(None),
            Some(LocTimestamp::UnixMicros(2))
        );
        assert_eq!(view.timestamp_ns(None), Some(2_000));
        assert_eq!(view.timestamp_ns(Some(media_scale)), Some(666_666_667));
        let explicit =
            LocHeaderView::from_object_properties(&[ts, LocProperty::Timescale(media_scale)])
                .unwrap();
        assert_eq!(
            explicit.presentation_time(Some(NonZeroU64::MIN)),
            Some(LocTimestamp::Media {
                ticks: 2,
                timescale: media_scale
            })
        );
        assert_eq!(LocTimestamp::UnixMicros(u64::MAX).nanoseconds(), None);
    }
}
