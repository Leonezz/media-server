use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use wire_codec::{TextInspect, WireSchema};

mod document;

use crate::{
    codec_id::WebCodecsCodec,
    errors::{MoqFormatError, MoqFormatResult},
};

/// Default MSF catalog version (`version: 1`).
pub const MSF_CATALOG_VERSION: u32 = 1;

/// Strongly-typed MSF `packaging` attribute (`draft-ietf-moq-msf-00`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MsfPackaging {
    /// `"loc"` — Low Overhead Media Container (`draft-ietf-moq-loc`).
    Loc,
    /// `"cmaf"` — Common Media Application Format (`draft-ietf-moq-cmsf`).
    Cmaf,
    /// `"mediatimeline"` — MSF media timeline metadata track.
    MediaTimeline,
    /// `"eventtimeline"` — MSF event timeline metadata track.
    EventTimeline,
    Custom(String),
}

impl MsfPackaging {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Loc => "loc",
            Self::Cmaf => "cmaf",
            Self::MediaTimeline => "mediatimeline",
            Self::EventTimeline => "eventtimeline",
            Self::Custom(s) => s.as_str(),
        }
    }
}

impl Serialize for MsfPackaging {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MsfPackaging {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            "loc" => Self::Loc,
            "cmaf" => Self::Cmaf,
            "mediatimeline" => Self::MediaTimeline,
            "eventtimeline" => Self::EventTimeline,
            _ => Self::Custom(s),
        })
    }
}

/// Strongly-typed MSF `role` attribute (`draft-ietf-moq-msf-00`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MsfTrackRole {
    Video,
    Audio,
    AudioDescription,
    Caption,
    Subtitle,
    Sign,
    Metadata,
    Custom(String),
}

impl MsfTrackRole {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::AudioDescription => "audiodescription",
            Self::Caption => "caption",
            Self::Subtitle => "subtitle",
            Self::Sign => "sign",
            Self::Metadata => "metadata",
            Self::Custom(s) => s.as_str(),
        }
    }
}

impl Serialize for MsfTrackRole {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MsfTrackRole {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            "video" => Self::Video,
            "audio" => Self::Audio,
            "audiodescription" => Self::AudioDescription,
            "caption" => Self::Caption,
            "subtitle" => Self::Subtitle,
            "sign" => Self::Sign,
            "metadata" => Self::Metadata,
            _ => Self::Custom(s),
        })
    }
}

/// Strongly-typed MSF `streamMapping` mode for LOC tracks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MsfStreamMapping {
    Group,
    Object,
    Datagram,
    Custom(String),
}

impl Serialize for MsfStreamMapping {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let s = match self {
            Self::Group => "group",
            Self::Object => "object",
            Self::Datagram => "datagram",
            Self::Custom(c) => c.as_str(),
        };
        serializer.serialize_str(s)
    }
}

impl<'de> Deserialize<'de> for MsfStreamMapping {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(match s.as_str() {
            "group" => Self::Group,
            "object" => Self::Object,
            "datagram" => Self::Datagram,
            _ => Self::Custom(s),
        })
    }
}

/// RFC 9605 SFrame end-to-end encryption metadata advertised on an MSF track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(
    name = "msf_sframe_config",
    local,
    doc = "SFrame metadata carried by the YAMS JSON extension."
)]
pub struct MsfSFrameConfig {
    #[wire(rename = "cipherSuite", local, doc = "SFrame cipher suite identifier.")]
    pub cipher_suite: u16,
    #[wire(rename = "keyId", local, doc = "SFrame key identifier.")]
    pub key_id: u64,
}

impl MsfSFrameConfig {
    fn validate_suite(suite: u16) -> MoqFormatResult<u16> {
        const SUPPORTED: std::ops::RangeInclusive<u16> = 0x0001..=0x0005;
        if !SUPPORTED.contains(&suite) {
            return Err(MoqFormatError::UnsupportedSFrameCipherSuite(suite));
        }
        Ok(suite)
    }

    pub fn validate(&self) -> MoqFormatResult<()> {
        Self::validate_suite(self.cipher_suite)?;
        Ok(())
    }
}

/// Strongly-typed MSF Track descriptor.
#[derive(Clone, PartialEq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(name="msf_track",spec=media_standards::MSF_00,syntax="5.1")]
pub struct MsfTrack {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        semantics = "5.1.10",
        doc = "Ordered components of the track namespace."
    )]
    pub namespace: Option<Vec<String>>,
    #[wire(semantics = "5.1.11", doc = "Track name within its namespace.")]
    pub name: String,
    #[wire(semantics = "5.1.12", doc = "Media packaging used for the track.")]
    pub packaging: MsfPackaging,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.14", doc = "Presentation role of the track.")]
    pub role: Option<MsfTrackRole>,
    #[wire(
        rename = "isLive",
        semantics = "5.1.15",
        doc = "Whether the track is delivered live."
    )]
    pub is_live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "streamMapping",
        local,
        doc = "LOC object-to-stream mapping extension."
    )]
    pub stream_mapping: Option<MsfStreamMapping>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.24", doc = "Codec registration string.")]
    pub codec: Option<WebCodecsCodec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.29", doc = "Coded video width in pixels.")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.30", doc = "Coded video height in pixels.")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.26", doc = "Frames per second.")]
    pub framerate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.28", doc = "Track bit rate in bits per second.")]
    pub bitrate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.27", doc = "Number of clock ticks per second.")]
    pub timescale: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.31", doc = "Audio sampling frequency in hertz.")]
    pub samplerate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "channelConfig",
        semantics = "5.1.32",
        doc = "Audio channel configuration."
    )]
    pub channel_config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "initData",
        semantics = "5.1.20",
        doc = "Base64-encoded codec initialization data."
    )]
    pub init_data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(local, doc = "SFrame encryption metadata extension.")]
    pub sframe: Option<MsfSFrameConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "renderGroup",
        semantics = "5.1.18",
        doc = "Group of tracks presented together."
    )]
    pub render_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "altGroup",
        semantics = "5.1.19",
        doc = "Group of alternative tracks."
    )]
    pub alt_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[wire(semantics = "5.1.21", doc = "Names of tracks required for decoding.")]
    pub depends: Vec<String>,
}

impl MsfTrack {
    pub fn decoded_init_data(&self) -> MoqFormatResult<Option<Vec<u8>>> {
        match &self.init_data {
            Some(b64) if !b64.is_empty() => Ok(Some(BASE64_STANDARD.decode(b64.trim())?)),
            _ => Ok(None),
        }
    }

    pub fn with_init_data_bytes(mut self, bytes: &[u8]) -> Self {
        self.init_data = Some(BASE64_STANDARD.encode(bytes));
        self
    }
}

/// Complete independent MSF Catalog snapshot published at Object 0 of a Catalog Group.
#[derive(Debug, Clone, PartialEq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(name="msf_snapshot",spec=media_standards::MSF_00,syntax="5.1")]
pub struct MsfCatalog {
    #[wire(semantics = "5.1.1", doc = "Catalog format version.")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "generatedAt",
        semantics = "5.1.6",
        doc = "Generation time of this catalog object."
    )]
    pub generated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "isComplete",
        semantics = "5.1.7",
        doc = "Whether the catalog is complete."
    )]
    pub is_complete: Option<bool>,
    #[wire(semantics = "5.1.8", doc = "Track descriptions in the snapshot.")]
    pub tracks: Vec<MsfTrack>,
}

impl Default for MsfCatalog {
    fn default() -> Self {
        Self {
            version: MSF_CATALOG_VERSION,
            generated_at: None,
            is_complete: None,
            tracks: Vec::new(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(name="msf_remove",spec=media_standards::MSF_00,syntax="5.1")]
pub struct MsfTrackRemoveRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        semantics = "5.1.10",
        doc = "Ordered components of the track namespace."
    )]
    pub namespace: Option<Vec<String>>,
    #[wire(semantics = "5.1.11", doc = "Track name within its namespace.")]
    pub name: String,
}

#[derive(Clone, PartialEq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(name="msf_clone",spec=media_standards::MSF_00,syntax="5.1")]
pub struct MsfTrackClone {
    #[wire(
        rename = "parentName",
        semantics = "5.1.36",
        doc = "Existing track from which the clone inherits parameters."
    )]
    pub parent_name: String,
    #[wire(semantics = "5.1.11", doc = "Track name within its namespace.")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.24", doc = "Codec registration string.")]
    pub codec: Option<WebCodecsCodec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.29", doc = "Coded video width in pixels.")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.30", doc = "Coded video height in pixels.")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.26", doc = "Frames per second.")]
    pub framerate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(semantics = "5.1.28", doc = "Track bit rate in bits per second.")]
    pub bitrate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "initData",
        semantics = "5.1.20",
        doc = "Base64-encoded codec initialization data."
    )]
    pub init_data: Option<String>,
}

/// Incremental `deltaUpdate` patch published on subsequent Objects within a Catalog Group.
#[derive(Debug, Clone, PartialEq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(name="msf_delta",spec=media_standards::MSF_00,syntax="5.1")]
pub struct MsfCatalogDelta {
    #[wire(
        rename = "deltaUpdate",
        semantics = "5.1.2",
        doc = "Boolean indicating an incremental catalog update."
    )]
    pub delta_update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[wire(
        rename = "generatedAt",
        semantics = "5.1.6",
        doc = "Generation time of this catalog object."
    )]
    pub generated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[wire(
        rename = "addTracks",
        semantics = "5.1.3",
        doc = "Tracks to add or replace."
    )]
    pub add_tracks: Vec<MsfTrack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[wire(
        rename = "removeTracks",
        semantics = "5.1.4",
        doc = "Tracks to remove by namespace and name."
    )]
    pub remove_tracks: Vec<MsfTrackRemoveRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[wire(
        rename = "cloneTracks",
        semantics = "5.1.5",
        doc = "Tracks derived from existing entries."
    )]
    pub clone_tracks: Vec<MsfTrackClone>,
}

/// Strongly-typed MSF Catalog wire document (either full `Snapshot` or incremental `Delta`).
#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name="msf_catalog",spec=media_standards::MSF_00,syntax="5.1")]
#[wire_transient(
    member_name,
    doc = "Member name indexed by its position in the containing JSON object."
)]
#[wire_scope(item, doc = "One array element in source order.")]
#[wire_opaque(
    extension,
    doc = "Additional JSON member value with the same object index as its name."
)]
#[wire_opaque(invalid_json, doc = "Malformed or incomplete JSON syntax.")]
pub enum MsfCatalogDocument {
    Snapshot(MsfCatalog),
    Delta(MsfCatalogDelta),
}

impl MsfCatalogDocument {
    pub fn from_json_slice(bytes: &[u8]) -> MoqFormatResult<Self> {
        let text = std::str::from_utf8(bytes).map_err(|source| MoqFormatError::InvalidUtf8 {
            field: "MSF catalog",
            source,
        })?;
        Self::parse_text(text)
    }

    pub fn to_json_vec(&self) -> MoqFormatResult<Vec<u8>> {
        match self {
            Self::Snapshot(snap) => Ok(serde_json::to_vec(snap)?),
            Self::Delta(delta) => Ok(serde_json::to_vec(delta)?),
        }
    }
}

impl MsfCatalog {
    /// Deterministically apply an [`MsfCatalogDelta`] to this snapshot in place.
    pub fn apply_delta(&mut self, delta: &MsfCatalogDelta) -> MoqFormatResult<()> {
        if !delta.delta_update {
            return Err(MoqFormatError::NotDelta);
        }
        for (index, rem) in delta.remove_tracks.iter().enumerate() {
            let before = self.tracks.len();
            self.tracks
                .retain(|t| !(t.name == rem.name && t.namespace == rem.namespace));
            if self.tracks.len() == before {
                return Err(MoqFormatError::MissingTrack {
                    action: "remove",
                    index,
                });
            }
        }
        for add in &delta.add_tracks {
            if let Some(existing) = self
                .tracks
                .iter_mut()
                .find(|t| t.name == add.name && t.namespace == add.namespace)
            {
                *existing = add.clone();
            } else {
                self.tracks.push(add.clone());
            }
        }
        for (index, cl) in delta.clone_tracks.iter().enumerate() {
            let parent = self
                .tracks
                .iter()
                .find(|t| t.name == cl.parent_name)
                .ok_or(MoqFormatError::MissingTrack {
                    action: "clone",
                    index,
                })?
                .clone();
            let mut derived = parent;
            derived.name = cl.name.clone();
            if let Some(c) = &cl.codec {
                derived.codec = Some(c.clone());
            }
            if let Some(w) = cl.width {
                derived.width = Some(w);
            }
            if let Some(h) = cl.height {
                derived.height = Some(h);
            }
            if let Some(fps) = cl.framerate {
                derived.framerate = Some(fps);
            }
            if let Some(br) = cl.bitrate {
                derived.bitrate = Some(br);
            }
            if let Some(init) = &cl.init_data {
                derived.init_data = Some(init.clone());
            }
            self.tracks.push(derived);
        }
        if let Some(ts) = delta.generated_at {
            self.generated_at = Some(ts);
        }
        Ok(())
    }
}

impl std::fmt::Debug for MsfTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MsfTrack")
            .field("is_live", &self.is_live)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("dependencies", &self.depends.len())
            .field("init_data_len", &self.init_data.as_ref().map(String::len))
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for MsfTrackClone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MsfTrackClone")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("init_data_len", &self.init_data.as_ref().map(String::len))
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for MsfTrackRemoveRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MsfTrackRemoveRef")
            .field("namespace_parts", &self.namespace.as_ref().map(Vec::len))
            .finish_non_exhaustive()
    }
}
