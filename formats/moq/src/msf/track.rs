//! The MSF-02 track vocabulary. A delta patch can modify the same fields
//! as a snapshot but distinguishes omitted members from supplied values.

use std::{collections::BTreeMap, fmt};

use bytes::Bytes;
use iana_formats::media_types::MediaTypeInfo;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use wire_codec::{FieldSpec, TextCursor, WireSchema};

use super::{
    document::{self, number, private, uint},
    invalid,
};
use crate::{
    codec_id::WebCodecsCodec,
    errors::{MoqFormatError, MoqFormatResult},
    primitives::{FullTrackName, Location, TrackNamespace},
};

macro_rules! string_enum {
    ($type:ident, $table:tt, $clause:tt { $(#[doc = $summary:tt] $variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
        #[inspect(table = $table, spec = media_standards::MSF_02, clause = $clause)]
        pub enum $type {
            $(
                #[doc = $summary]
                #[inspect(value = $value, label = $value)]
                $variant,
            )+
            #[inspect(none)]
            Custom(String),
        }

        impl $type {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $value,)+
                    Self::Custom(value) => value,
                }
            }
        }

        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Ok(match value.as_str() {
                    $($value => Self::$variant,)+
                    _ => Self::Custom(value),
                })
            }
        }
    };
}

string_enum!(MsfPackaging, "msf.02.packaging", "5.2.4" {
    /// Low Overhead Container media objects.
    Loc => "loc",
    /// Time-to-location mappings for media.
    MediaTimeline => "mediatimeline",
    /// Timed application events.
    EventTimeline => "eventtimeline",
    /// MoQ log records.
    Log => "moqlog",
    /// MoQ metric samples.
    Metrics => "moqmetrics",
    /// Nested MSF catalog.
    Catalog => "catalog",
});

string_enum!(MsfTrackRole, "msf.02.track_role", "5.2.7" {
    /// Visual media.
    Video => "video",
    /// Audio media.
    Audio => "audio",
    /// Spoken descriptions of visual material.
    AudioDescription => "audiodescription",
    /// Timeline for locating media objects.
    MediaTimeline => "mediatimeline",
    /// Timeline for locating application events.
    EventTimeline => "eventtimeline",
    /// Text representation of audio content.
    Caption => "caption",
    /// Transcribed or translated dialogue.
    Subtitle => "subtitle",
    /// Sign language video.
    SignLanguage => "signlanguage",
    /// Logging information.
    Log => "log",
    /// Measurements published by the sender.
    Metrics => "metrics",
    /// Application-defined data.
    Data => "data",
});

// Only complete codec strings have literal keys. Parameterized strings such
// as avc1.PPCCLL retain the full identifier and their typed codec parameters.
wire_codec::value_table! {
    CodecString, "msf.codec", media_standards::WEBCODECS_REGISTRY, None,
    [
        (Text("alaw"), Assigned, "A-law", "A-law companded PCM audio."),
        (Text("flac"), Assigned, "FLAC", "Lossless FLAC audio."),
        (Text("mp3"), Assigned, "MP3", "MPEG audio layer III."),
        (Text("opus"), Assigned, "Opus", "Opus audio."),
        (Text("pcm"), Private, "PCM", "Unqualified PCM spelling accepted by this codec reader."),
        (Text("pcm-f32"), Assigned, "PCM F32", "32-bit floating-point PCM samples."),
        (Text("pcm-s16"), Assigned, "PCM S16", "Signed 16-bit PCM samples."),
        (Text("pcm-s24"), Assigned, "PCM S24", "Signed 24-bit PCM samples."),
        (Text("pcm-s32"), Assigned, "PCM S32", "Signed 32-bit PCM samples."),
        (Text("pcm-u8"), Assigned, "PCM U8", "Unsigned 8-bit PCM samples."),
        (Text("ulaw"), Assigned, "μ-law", "Mu-law companded PCM audio."),
        (Text("vorbis"), Assigned, "Vorbis", "Vorbis audio."),
        (Text("vp8"), Assigned, "VP8", "VP8 video."),
    ]
}

wire_codec::value_table! {
    EncryptionScheme, "msf.02.encryption_scheme", media_standards::MSF_02, "5.2.38",
    [
        (Text("moq-secure-objects"), Assigned, "moq-secure-objects", "Object protection using the Secure Objects for MoQ scheme."),
    ]
}

wire_codec::value_table! {
    CipherSuite, "msf.02.cipher_suite", media_standards::MSF_02, "5.2.39",
    [
        (Text("aes-128-ctr-hmac-sha256-80"), Assigned, "aes-128-ctr-hmac-sha256-80", "AES-128-CTR and HMAC-SHA256 with an 80-bit authentication tag."),
        (Text("aes-128-gcm-sha256"), Assigned, "aes-128-gcm-sha256", "AES-128-GCM with SHA-256 and a 128-bit authentication tag."),
        (Text("aes-256-gcm-sha512"), Assigned, "aes-256-gcm-sha512", "AES-256-GCM with SHA-512 and a 128-bit authentication tag."),
    ]
}

wire_codec::value_table! {
    AccessibilityScheme, "msf.02.accessibility_scheme", media_standards::MSF_02, "5.2.44",
    [
        (Text("urn:scte:dash:cc:cea-608:2015"), Assigned, "CEA-608", "CEA-608 closed caption services."),
        (Text("urn:scte:dash:cc:cea-708:2015"), Assigned, "CEA-708", "CEA-708 closed caption services."),
    ]
}

/// MSF-02 §4.1.1 maps objects to subgroups independently of GOP boundaries.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum MsfStreamMapping {
    #[default]
    Group,
    Object,
}

impl MsfStreamMapping {
    pub const fn metadata(self) -> &'static str {
        match self {
            Self::Group => "streamMapping=group",
            Self::Object => "streamMapping=object",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, WireSchema)]
#[wire(name = "msf_buffers", spec = media_standards::MSF_02, syntax = "5.2.10")]
pub struct MsfBuffers {
    /// Preferred duration of media buffered before decoding, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[wire(domain = Numeric)]
    pub target: Option<u64>,
    /// Recommended lower bound on the decoding buffer, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[wire(domain = Numeric)]
    pub min: Option<u64>,
    /// Recommended upper bound on the decoding buffer, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[wire(domain = Numeric)]
    pub max: Option<u64>,
}

/// MSF draft-02 §§5.2.12–13 define integer render and alternate group IDs.
/// Use the exact interoperable JSON integer interval (RFC 8259 §6) shared
/// with the Studio receiver. Each group kind has its own namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct MsfGroupId(i64);

impl MsfGroupId {
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl From<i32> for MsfGroupId {
    fn from(value: i32) -> Self {
        Self(i64::from(value))
    }
}

impl From<u32> for MsfGroupId {
    fn from(value: u32) -> Self {
        Self(i64::from(value))
    }
}

impl TryFrom<i64> for MsfGroupId {
    type Error = MoqFormatError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        const MAX_SAFE_INTEGER: i64 = (1_i64 << f64::MANTISSA_DIGITS) - 1;
        if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
            return Err(invalid("MSF group ID exceeds the JSON safe integer range"));
        }
        Ok(Self(value))
    }
}

impl<'de> Deserialize<'de> for MsfGroupId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // As in Number.isSafeInteger, accept equivalent JSON spellings 1, 1.0 and 1e0.
        let number = f64::deserialize(deserializer)?;
        if number.fract() != 0.0 {
            return Err(serde::de::Error::custom("non-integer MSF group ID"));
        }
        Self::try_from(number as i64).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MsfDependency {
    Track(String),
    RenderGroup(MsfGroupId),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, WireSchema)]
#[wire(name = "msf_accessibility", spec = media_standards::MSF_02, syntax = "5.2.44")]
pub struct MsfAccessibility {
    /// Accessibility scheme that defines how to interpret the descriptor value.
    #[wire(values = AccessibilityScheme)]
    pub scheme: String,
    /// Accessible channels or features available under this scheme.
    #[wire(domain = Contextual)]
    pub value: String,
}

/// The six fields of a timeline template form a fixed-order JSON array.
/// Locations and their deltas are pairs of group and object values.
#[derive(Debug, Clone, Copy, PartialEq, WireSchema)]
#[wire(name = "msf_timeline_template", spec = media_standards::MSF_02, syntax = "7.4.1")]
pub struct MsfTimelineTemplate {
    /// Presentation timestamp of the first media timeline entry.
    #[wire(domain = Numeric, rename = "startMediaTime", unit = "ms")]
    pub start_media_time: f64,
    /// Constant presentation time interval between successive entries.
    #[wire(domain = Numeric, rename = "deltaMediaTime", unit = "ms")]
    pub delta_media_time: f64,
    /// Group ID and Object ID of the first timeline entry.
    #[wire(domain = Structure, rename = "startLocation")]
    pub start_location: Location,
    /// Group ID and Object ID increments applied at each timeline step.
    #[wire(domain = Structure, rename = "deltaLocation")]
    pub delta_location: Location,
    /// Wallclock time of the first entry, normally zero for on-demand or unknown times.
    #[wire(domain = Numeric, rename = "startWallclock", unit = "ms")]
    pub start_wallclock: f64,
    /// Constant wallclock interval between successive entries.
    #[wire(domain = Numeric, rename = "deltaWallclock", unit = "ms")]
    pub delta_wallclock: f64,
}

impl Serialize for MsfTimelineTemplate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let pair = |location: Location| [location.group.0, location.object.0];
        (
            self.start_media_time,
            self.delta_media_time,
            pair(self.start_location),
            pair(self.delta_location),
            self.start_wallclock,
            self.delta_wallclock,
        )
            .serialize(serializer)
    }
}

/// JSON references the unmodified UTF-8 spelling after decoding escapes (§11.2).
pub(super) fn valid_name(name: &str) -> MoqFormatResult<()> {
    if name.is_empty() || name.contains('\0') {
        return Err(invalid("empty or NUL-containing track name"));
    }
    Ok(())
}

pub(super) fn parse_namespace(raw: &str) -> MoqFormatResult<Vec<String>> {
    let mut segments = Vec::new();
    for field in raw.split('/') {
        if field.is_empty() || field.contains('\0') || segments.len() == TrackNamespace::MAX_TUPLES
        {
            return Err(invalid("invalid namespace field or count"));
        }
        segments.push(field.to_owned());
    }
    Ok(segments)
}

pub(super) fn namespace_json<S: Serializer>(
    value: &Option<Vec<String>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(parts) => serializer.serialize_str(&parts.join("/")),
        None => serializer.serialize_none(),
    }
}

pub(super) fn full_name(ns: Option<&[String]>, name: &str, base: &TrackNamespace) -> FullTrackName {
    let namespace = match ns {
        Some(parts) => TrackNamespace(
            parts
                .iter()
                .map(|s| Bytes::copy_from_slice(s.as_bytes()))
                .collect(),
        ),
        None => base.clone(),
    };
    FullTrackName::new(namespace, name)
}

pub(super) fn check_name(
    ns: Option<&[String]>,
    name: &str,
    base: &TrackNamespace,
) -> MoqFormatResult<()> {
    valid_name(name)?;
    if let Some(parts) = ns
        && (parts.is_empty()
            || parts.len() > TrackNamespace::MAX_TUPLES
            || parts
                .iter()
                .any(|s| s.is_empty() || s.contains(['/', '\0'])))
    {
        return Err(invalid("invalid track namespace"));
    }
    let full = full_name(ns, name, base);
    let length = full
        .namespace
        .0
        .iter()
        .map(Bytes::len)
        .sum::<usize>()
        .saturating_add(name.len());
    if length as u64 > TrackNamespace::MAX_NAME_BYTES {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "MSF full track name",
            length: length as u64,
            max: TrackNamespace::MAX_NAME_BYTES,
        });
    }
    Ok(())
}

// Generate both snapshot and partial-update members from one definition.
// Both contexts share the same key, type, inspector, description and clause.
macro_rules! track_fields {
    ($(#[doc = $summary:tt] $field:ident: $ty:ty => $key:tt, $clause:tt, $reader:ident, $kind:ident = $meaning:ident;)+) => {
        #[derive(Clone, PartialEq, Serialize, WireSchema)]
        #[wire(name = "msf_track", spec = media_standards::MSF_02, syntax = "5.2")]
        pub struct MsfTrack {
            /// Track namespace, defaulting to the namespace of the catalog.
            #[serde(skip_serializing_if = "Option::is_none", serialize_with = "namespace_json")]
            #[wire(semantics = "5.2.2", domain = Identifier)]
            pub namespace: Option<Vec<String>>,
            /// Name identifying the track within its namespace.
            #[wire(semantics = "5.2.3", domain = Identifier)]
            pub name: String,
            /// Format used to package content into MOQT objects.
            #[wire(semantics = "5.2.4", values = MsfPackaging)]
            pub packaging: MsfPackaging,
            /// Whether the publisher will add more objects to this track.
            #[serde(rename = "isLive")]
            #[wire(rename = "isLive", semantics = "5.2.8", domain = Flag)]
            pub is_live: bool,
            /// Track names or render group identifiers required by this track.
            #[serde(skip_serializing_if = "Vec::is_empty")]
            #[wire(semantics = "5.2.15", domain = Structure)]
            pub depends: Vec<MsfDependency>,
            $(
                #[doc = $summary]
                #[serde(rename = $key, skip_serializing_if = "Option::is_none")]
                #[wire(rename = $key, semantics = $clause, $kind = $meaning)]
                pub $field: Option<$ty>,
            )+
        }

        impl MsfTrack {
            pub fn new(name: impl Into<String>, packaging: MsfPackaging, is_live: bool) -> Self {
                Self {
                    name: name.into(),
                    packaging,
                    is_live,
                    namespace: None,
                    depends: Vec::new(),
                    $($field: None,)+
                }
            }
        }

        /// An ordered clone or update operation. Omitted values inherit the
        /// previously committed declaration, including its track namespace.
        #[derive(Clone, Default, PartialEq, Serialize, WireSchema)]
        #[wire(name = "msf_track_patch", spec = media_standards::MSF_02, syntax = "5.1.6")]
        pub struct MsfTrackPatch {
            /// Name of the source track to clone or update.
            #[serde(rename = "parentName", skip_serializing_if = "Option::is_none")]
            #[wire(rename = "parentName", semantics = "5.2.34", domain = Identifier)]
            pub parent_name: Option<String>,
            /// Namespace identifying the source track to clone or update.
            #[serde(
                rename = "parentNamespace",
                skip_serializing_if = "Option::is_none",
                serialize_with = "namespace_json"
            )]
            #[wire(rename = "parentNamespace", semantics = "5.2.35", domain = Identifier)]
            pub parent_namespace: Option<Vec<String>>,
            /// Namespace of the resulting track when explicitly supplied.
            #[serde(skip_serializing_if = "Option::is_none", serialize_with = "namespace_json")]
            #[wire(semantics = "5.2.2", domain = Identifier)]
            pub namespace: Option<Vec<String>>,
            /// Name of the resulting track within its namespace.
            #[serde(skip_serializing_if = "Option::is_none")]
            #[wire(semantics = "5.2.3", domain = Identifier)]
            pub name: Option<String>,
            /// Replacement format for packaging content into MOQT objects.
            #[serde(skip_serializing_if = "Option::is_none")]
            #[wire(semantics = "5.2.4", values = MsfPackaging)]
            pub packaging: Option<MsfPackaging>,
            /// Whether the publisher will add more objects to the resulting track.
            #[serde(rename = "isLive", skip_serializing_if = "Option::is_none")]
            #[wire(rename = "isLive", semantics = "5.2.8", domain = Flag)]
            pub is_live: Option<bool>,
            /// Replacement list of required track names or render group identifiers.
            #[serde(skip_serializing_if = "Option::is_none")]
            #[wire(semantics = "5.2.15", domain = Structure)]
            pub depends: Option<Vec<MsfDependency>>,
            $(
                #[doc = $summary]
                #[serde(rename = $key, skip_serializing_if = "Option::is_none")]
                #[wire(rename = $key, semantics = $clause, $kind = $meaning)]
                pub $field: Option<$ty>,
            )+
        }

        impl MsfTrackPatch {
            // The wire vocabulary is shared. After dispatch, patch members
            // belong to the declaration that expresses inheritance.
            pub(super) const TRACK_FIELDS: &'static [(FieldSpec, FieldSpec)] = &[
                (MsfTrack::F.namespace, Self::F.namespace),
                (MsfTrack::F.name, Self::F.name),
                (MsfTrack::F.packaging, Self::F.packaging),
                (MsfTrack::F.is_live, Self::F.is_live),
                (MsfTrack::F.depends, Self::F.depends),
                $((MsfTrack::F.$field, Self::F.$field),)+
            ];

            pub(super) fn read<'a, C: TextCursor<'a>>(
                c: &mut C,
                raw: &'a str,
            ) -> MoqFormatResult<(Self, bool)> {
                let mut fields = Self::default();
                let mut unknown = false;
                let f = MsfTrack::F;
                document::object(c, raw, |c, index, key, value| {
                    match key {
                        "name" => fields.name = Some(document::name(c, f.name, value)?),
                        "namespace" => fields.namespace = Some(document::namespace(c, f.namespace, value)?),
                        "parentName" => {
                            fields.parent_name = Some(document::name(c, Self::F.parent_name, value)?);
                        }
                        "parentNamespace" => {
                            fields.parent_namespace = Some(document::namespace(c, Self::F.parent_namespace, value)?);
                        }
                        "isLive" => fields.is_live = Some(document::token(c, f.is_live, value)?),
                        "packaging" => fields.packaging = Some(private(c, f.packaging, value)?),
                        "depends" => fields.depends = Some(document::dependencies(c, f.depends, value)?),
                        $($key => fields.$field = Some($reader(c, f.$field, value)?),)+
                        _ => {
                            unknown = true;
                            document::extension(c, index, value)?;
                        }
                    }
                    Ok(())
                })?;
                Ok((fields, unknown))
            }

            pub(super) fn into_track(self) -> MoqFormatResult<MsfTrack> {
                if self.parent_name.is_some() || self.parent_namespace.is_some() {
                    return Err(invalid("parent fields require clone or update"));
                }
                let track = MsfTrack {
                    namespace: self.namespace,
                    name: document::required(self.name, "name")?,
                    packaging: document::required(self.packaging, "packaging")?,
                    is_live: document::required(self.is_live, "isLive")?,
                    depends: self.depends.unwrap_or_default(),
                    $($field: self.$field,)+
                };
                track.validate()?;
                Ok(track)
            }

            pub(super) fn apply(&self, track: &mut MsfTrack) {
                if let Some(value) = &self.namespace { track.namespace = Some(value.clone()); }
                if let Some(value) = &self.name { track.name.clone_from(value); }
                if let Some(value) = &self.packaging { track.packaging.clone_from(value); }
                if let Some(value) = self.is_live { track.is_live = value; }
                if let Some(value) = &self.depends { track.depends.clone_from(value); }
                $(if self.$field.is_some() { track.$field.clone_from(&self.$field); })+
            }
        }
    };
}

use document::{accessibility, auth_info, buffers, group_id, template};

track_fields! {
    /// Function of the track within the presentation.
    role: MsfTrackRole => "role", "5.2.7", private, values = MsfTrackRole;
    /// Packaging-specific parameters such as the LOC stream mapping.
    packaging_metadata: String => "packagingMetadata", "5.2.5", private, domain = Contextual;
    /// Application-defined type and structure of event timeline data.
    event_type: String => "eventType", "5.2.6", private, domain = Text;
    /// Target delay from encoder input to live display, in milliseconds.
    target_latency: u64 => "targetLatency", "5.2.9", uint, domain = Numeric;
    /// Target and bounds for the amount of live media buffered before decoding.
    buffers: MsfBuffers => "buffers", "5.2.10", buffers, domain = Structure;
    /// Human-readable label for the track.
    label: String => "label", "5.2.11", private, domain = Text;
    /// Identifier shared by tracks intended to be rendered together.
    render_group: MsfGroupId => "renderGroup", "5.2.12", group_id, domain = Identifier;
    /// Identifier shared by alternate renditions with matching media timelines.
    alt_group: MsfGroupId => "altGroup", "5.2.13", group_id, domain = Identifier;
    /// Identifier of the initialization source in the catalog's initDataList.
    init_ref: String => "initRef", "5.2.14", private, domain = Identifier;
    /// Fixed-interval mapping between media time, MOQT locations and wallclock time.
    template: MsfTimelineTemplate => "template", "5.2.16", template, domain = Structure;
    /// Temporal scalability layer identifier, starting at zero for the base layer.
    temporal_id: u32 => "temporalId", "5.2.17", uint, domain = Identifier;
    /// Spatial scalability layer identifier, starting at zero for the base layer.
    spatial_id: u32 => "spatialId", "5.2.18", uint, domain = Identifier;
    /// Codec identifier for the packaged content, using the WebCodecs registry for LOC.
    codec: WebCodecsCodec => "codec", "5.2.19", private, values = CodecString;
    /// MIME media type of the packaged content.
    mime_type: String => "mimeType", "5.2.20", private, values = MediaTypeInfo;
    /// Number of frames per second.
    framerate: f64 => "framerate", "5.2.21", number, domain = Numeric;
    /// Number of timestamp ticks per second.
    timescale: u64 => "timescale", "5.2.22", uint, domain = Numeric;
    /// Maximum track bitrate in bits per second.
    bitrate: u64 => "bitrate", "5.2.23", uint, domain = Numeric;
    /// Average bitrate over the lifetime of the track, in bits per second.
    avg_bitrate: u64 => "avgBitrate", "5.2.24", uint, domain = Numeric;
    /// Maximum interval between successive random access points, in milliseconds.
    max_gop_duration: u64 => "maxGopDuration", "5.2.25", uint, domain = Numeric;
    /// Maximum duration of any MOQT group in the track, in milliseconds.
    max_group_duration: u64 => "maxGroupDuration", "5.2.26", uint, domain = Numeric;
    /// Maximum encoded frame width in pixels.
    width: u32 => "width", "5.2.27", uint, domain = Numeric;
    /// Maximum encoded frame height in pixels.
    height: u32 => "height", "5.2.28", uint, domain = Numeric;
    /// Audio sampling rate in samples per second.
    samplerate: u32 => "samplerate", "5.2.29", uint, domain = Numeric;
    /// Channel arrangement of the audio track.
    channel_config: String => "channelConfig", "5.2.30", private, domain = Text;
    /// Intended display width in pixels.
    display_width: u32 => "displayWidth", "5.2.31", uint, domain = Numeric;
    /// Intended display height in pixels.
    display_height: u32 => "displayHeight", "5.2.32", uint, domain = Numeric;
    /// Language tag for the dominant language of the track.
    lang: String => "lang", "5.2.33", private, domain = Text;
    /// Duration of a non-live track in milliseconds.
    track_duration: u64 => "trackDuration", "5.2.36", uint, domain = Numeric;
    /// MOQT endpoint for a separate connection to publish this reverse-direction track.
    connection_uri: String => "connectionURI", "5.2.37", private, domain = Text;
    /// Encryption scheme protecting the track's objects.
    encryption_scheme: String => "encryptionScheme", "5.2.38", private, values = EncryptionScheme;
    /// AEAD cipher suite used to encrypt the track.
    cipher_suite: String => "cipherSuite", "5.2.39", private, values = CipherSuite;
    /// Identifier of the key material signaled in encrypted objects.
    key_id: String => "keyId", "5.2.40", private, domain = Identifier;
    /// Base64-encoded secret used to derive the track encryption keys.
    track_base_key: String => "trackBaseKey", "5.2.41", private, domain = Bytes;
    /// Scheme-specific information for authorizing access to the track.
    auth_info: BTreeMap<String, serde_json::Value> => "authInfo", "5.2.42", auth_info, domain = Structure;
    /// Descriptors of accessibility features embedded in the track.
    accessibility: Vec<MsfAccessibility> => "accessibility", "5.2.44", accessibility, domain = Structure;
    /// Duration of the accessible window behind the live edge, in wallclock milliseconds.
    accessible_window_time: u64 => "accessibleWindowTime", "5.2.45", uint, domain = Numeric;
    /// Number of objects in a keyframe interval, including the keyframe.
    keyframe_spacing: u64 => "keyframeSpacing", "5.2.46", uint, domain = Numeric;
}

impl MsfTrack {
    pub fn full_track_name(&self, catalog_namespace: &TrackNamespace) -> FullTrackName {
        full_name(self.namespace.as_deref(), &self.name, catalog_namespace)
    }

    /// Select only LOC media YAMS can decode. Ignore unrelated metadata,
    /// publishing tracks, encrypted payloads, and nested catalogs.
    pub fn media_role(&self) -> Option<MsfTrackRole> {
        if self.packaging != MsfPackaging::Loc || self.encryption_scheme.is_some() {
            return None;
        }
        match &self.role {
            Some(MsfTrackRole::Video | MsfTrackRole::Audio) => self.role.clone(),
            Some(_) => None,
            None => match self.codec.as_ref()? {
                codec if codec.is_video() => Some(MsfTrackRole::Video),
                codec if codec.is_audio() => Some(MsfTrackRole::Audio),
                _ => None,
            },
        }
    }

    /// §5.2.5 allows repeated keys, with the first value taking precedence.
    pub fn stream_mapping(&self) -> MoqFormatResult<MsfStreamMapping> {
        let Some(metadata) = &self.packaging_metadata else {
            return Ok(MsfStreamMapping::Group);
        };
        let mut mapping = None;
        for pair in metadata.split(';') {
            let Some((key, value)) = pair.split_once('=') else {
                return Err(invalid("expected a packagingMetadata key=value pair"));
            };
            if key.is_empty()
                || value.is_empty()
                || value.contains('=')
                || pair.contains(char::is_whitespace)
            {
                return Err(invalid("invalid packagingMetadata key or value"));
            }
            if key == "streamMapping" && self.packaging == MsfPackaging::Loc && mapping.is_none() {
                mapping = Some(match value {
                    "group" => MsfStreamMapping::Group,
                    "object" => MsfStreamMapping::Object,
                    _ => return Err(invalid("invalid LOC streamMapping")),
                });
            }
        }
        Ok(mapping.unwrap_or_default())
    }

    pub(super) fn validate(&self) -> MoqFormatResult<()> {
        check_name(
            self.namespace.as_deref(),
            &self.name,
            &TrackNamespace(Vec::new()),
        )?;
        if matches!(&self.packaging, MsfPackaging::Custom(name) if name == "cmaf") {
            return Err(invalid("CMAF uses a different catalog profile"));
        }
        self.stream_mapping()?;
        if (self.packaging == MsfPackaging::EventTimeline) != self.event_type.is_some() {
            return Err(invalid(
                "eventType must appear exactly on eventtimeline tracks",
            ));
        }
        if self.packaging == MsfPackaging::MediaTimeline && self.depends.is_empty() {
            return Err(invalid("media timeline without dependencies"));
        }
        if let Some(template) = self.template
            && ![
                template.start_media_time,
                template.delta_media_time,
                template.start_wallclock,
                template.delta_wallclock,
            ]
            .into_iter()
            .all(f64::is_finite)
        {
            return Err(invalid("invalid media timeline template"));
        }
        if self.is_live && self.track_duration.is_some() {
            return Err(invalid("trackDuration on a live track"));
        }
        if self.target_latency.is_some() && self.buffers.is_some() {
            return Err(invalid("buffers conflicts with targetLatency"));
        }
        if self.timescale == Some(0)
            || self
                .framerate
                .is_some_and(|fps| !fps.is_finite() || fps <= 0.)
        {
            return Err(invalid("invalid timescale or framerate"));
        }
        if self.encryption_scheme.as_deref() == Some("moq-secure-objects")
            && (!matches!(
                self.cipher_suite.as_deref(),
                Some("aes-128-gcm-sha256" | "aes-256-gcm-sha512" | "aes-128-ctr-hmac-sha256-80")
            ) || self.key_id.as_ref().is_none_or(String::is_empty)
                || self.track_base_key.as_ref().is_none_or(String::is_empty))
        {
            return Err(invalid("invalid secure object signaling"));
        }
        if let Some(value) = &self.track_base_key {
            use base64::Engine as _;
            super::BASE64.decode(value)?;
        }
        let audio = matches!(
            self.role,
            Some(MsfTrackRole::Audio | MsfTrackRole::AudioDescription)
        );
        let video = matches!(
            self.role,
            Some(MsfTrackRole::Video | MsfTrackRole::SignLanguage)
        );
        if self.packaging == MsfPackaging::Loc {
            if (audio || video) && self.codec.is_none() {
                return Err(invalid("missing LOC codec"));
            }
            if video && self.framerate.is_none() {
                return Err(invalid("missing LOC video framerate"));
            }
            if matches!(self.role, Some(MsfTrackRole::AudioDescription)) && self.lang.is_none() {
                return Err(invalid("missing LOC audio description language"));
            }
        }
        if (matches!(self.role, Some(MsfTrackRole::Video | MsfTrackRole::Audio))
            || self
                .codec
                .as_ref()
                .is_some_and(|codec| codec.is_audio() || codec.is_video()))
            && self.bitrate.is_none()
        {
            return Err(invalid("missing audio or video bitrate"));
        }
        if (audio || self.codec.as_ref().is_some_and(WebCodecsCodec::is_audio))
            && (self.samplerate.is_none_or(|rate| rate == 0)
                || self.channel_config.as_ref().is_none_or(String::is_empty))
        {
            return Err(invalid("missing audio samplerate or channelConfig"));
        }
        Ok(())
    }
}

impl fmt::Debug for MsfTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MsfTrack")
            .field("is_live", &self.is_live)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("has_init_ref", &self.init_ref.is_some())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for MsfTrackPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MsfTrackPatch").finish_non_exhaustive()
    }
}
