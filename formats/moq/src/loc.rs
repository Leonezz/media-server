use std::{num::NonZeroU64, str::FromStr};

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    codec_id::WebCodecsCodec,
    errors::{MoqFormatError, MoqFormatResult},
    transport::kvp::{
        RawKeyValuePair, RawParamValue, decode_length_prefixed_kvps, decode_single_stream_kvps,
        encode_length_prefixed_kvps,
    },
};

/// Default LOC timescale: microseconds (`1_000_000` ticks/sec), matching WebCodecs `timestamp`.
pub const LOC_MICROSECOND_TIMESCALE: u64 = 1_000_000;

/// Video Frame Marking bitfield carried in LOC property `0x09`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(
    name = "video_frame_marking",
    spec = media_standards::RFC9626,
    syntax = "3.1",
    semantics = "3.1",
    reference(spec = media_standards::LOC_05, clause = "2.3.2.2", role = semantics),
    note = "Parser accepts 1..=3 bytes; LOC draft-05 allows 1..=4 bytes."
)]
#[wire_transient(
    flags,
    doc = "First octet containing S, E, I, D, B flags and 3-bit TID."
)]
pub struct VideoFrameMarking {
    /// `S` bit (`0x80`): Start of Frame.
    pub start_of_frame: bool,
    /// `E` bit (`0x40`): End of Frame.
    pub end_of_frame: bool,
    /// `I` bit (`0x20`): Independent (keyframe / IDR decodable without prior frames).
    pub independent: bool,
    /// `D` bit (`0x10`): Discardable (non-reference frame safe for relay dropping).
    pub discardable: bool,
    /// `B` bit (`0x08`): Base Layer Sync.
    pub base_layer_sync: bool,
    /// `TID` (`0x07`): 3-bit temporal layer identifier (`0..=7`).
    #[wire(note = "3-bit value (0..=7).")]
    pub temporal_layer_id: u8,
    /// Optional second byte `LID` (`0..=63` spatial/quality layer ID).
    #[wire(
        note = "Implementation stores 6-bit LID in the upper 6 bits (byte >> 2); RFC 9626 defines LID as an 8-bit field."
    )]
    pub spatial_layer_id: Option<u8>,
    /// Optional third byte `TL0PICIDX`.
    #[wire(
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
            Some(cursor.u8(f.spatial_layer_id)? >> 2)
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
            if lid > 63 {
                return Err(MoqFormatError::InvalidLocProperty {
                    property_id: LocProperty::ID_VIDEO_FRAME_MARKING,
                    reason: format!("spatial_layer_id {lid} > 63"),
                });
            }
            writer.write_u8(lid << 2);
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

/// Normative `draft-ietf-moq-loc` (main branch) Track and Object Properties.
#[derive(Debug, Clone, PartialEq, Eq)]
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

impl LocProperty {
    pub const ID_TIMESCALE: u64 = 0x08;
    pub const ID_VIDEO_FRAME_MARKING: u64 = 0x09;
    pub const ID_AUDIO_LEVEL: u64 = 0x0C;
    pub const ID_VIDEO_CONFIG: u64 = 0x0D;
    pub const ID_AUDIO_CONFIG: u64 = 0x0F;
    pub const ID_TIMESTAMP: u64 = 0x10;
    pub const ID_CODEC_STRING: u64 = 0x11;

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
                let s = String::from_utf8(b.to_vec()).map_err(|source| {
                    MoqFormatError::InvalidUtf8 {
                        field: "loc.codec_string",
                        source: source.utf8_error(),
                    }
                })?;
                Ok(Self::CodecString(WebCodecsCodec::from_str(&s).unwrap()))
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

    pub fn decode_object_properties<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
    ) -> MoqFormatResult<Vec<Self>> {
        let raw = decode_length_prefixed_kvps(reader, "loc_object_properties")?;
        raw.into_iter().map(Self::from_raw).collect()
    }

    /// Decode an already length-delimited LOC properties body without re-encoding a length prefix.
    pub fn decode_object_properties_body<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
    ) -> MoqFormatResult<Vec<Self>> {
        let raw = decode_single_stream_kvps(reader, "loc_object_properties")?;
        raw.into_iter().map(Self::from_raw).collect()
    }
}

/// Structured view helper over a slice of [`LocProperty`] items.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LocHeaderView {
    pub timescale: Option<NonZeroU64>,
    pub timestamp: Option<u64>,
    pub video_frame_marking: Option<VideoFrameMarking>,
    pub audio_level: Option<AudioLevel>,
    pub video_config: Option<Bytes>,
    pub audio_config: Option<Bytes>,
    pub codec_string: Option<WebCodecsCodec>,
}

impl LocHeaderView {
    pub fn from_properties(props: &[LocProperty]) -> Self {
        let mut view = Self::default();
        for p in props {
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
        view
    }

    /// Convert LOC timestamp + timescale (defaulting to microseconds) into nanoseconds.
    pub fn timestamp_ns(&self, track_default_timescale: Option<NonZeroU64>) -> Option<u64> {
        let ticks = self.timestamp?;
        let scale = self
            .timescale
            .or(track_default_timescale)
            .map_or(LOC_MICROSECOND_TIMESCALE, NonZeroU64::get);
        let ns = (u128::from(ticks) * 1_000_000_000u128) / u128::from(scale);
        u64::try_from(ns).ok()
    }
}
