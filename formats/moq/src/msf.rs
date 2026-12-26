use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{
    codec_id::WebCodecsCodec,
    errors::{MoqFormatError, MoqFormatResult},
};

/// Default MSF catalog version (`version: 1`).
pub const MSF_CATALOG_VERSION: u32 = 1;

/// Strongly-typed MSF `packaging` attribute (`draft-ietf-moq-msf` main branch).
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

/// Strongly-typed MSF `role` attribute (`draft-ietf-moq-msf` main branch).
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsfSFrameConfig {
    pub cipher_suite: u16,
    pub key_id: u64,
}

impl MsfSFrameConfig {
    pub fn validate(&self) -> MoqFormatResult<()> {
        if !(0x0001..=0x0005).contains(&self.cipher_suite) {
            return Err(MoqFormatError::UnsupportedSFrameCipherSuite(
                self.cipher_suite,
            ));
        }
        Ok(())
    }
}

/// Strongly-typed MSF Track descriptor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsfTrack {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<Vec<String>>,
    pub name: String,
    pub packaging: MsfPackaging,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<MsfTrackRole>,
    pub is_live: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_mapping: Option<MsfStreamMapping>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<WebCodecsCodec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framerate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timescale: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samplerate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_config: Option<String>,
    /// Base64-encoded codec initialization extradata (`AvcDecoderConfigurationRecord`, `AudioSpecificConfig`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sframe: Option<MsfSFrameConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt_group: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsfCatalog {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_complete: Option<bool>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsfTrackRemoveRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<Vec<String>>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsfTrackClone {
    pub parent_name: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<WebCodecsCodec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framerate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_data: Option<String>,
}

/// Incremental `deltaUpdate` patch published on subsequent Objects within a Catalog Group.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MsfCatalogDelta {
    pub delta_update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_tracks: Vec<MsfTrack>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_tracks: Vec<MsfTrackRemoveRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clone_tracks: Vec<MsfTrackClone>,
}

/// Strongly-typed MSF Catalog wire document (either full `Snapshot` or incremental `Delta`).
#[derive(Debug, Clone, PartialEq)]
pub enum MsfCatalogDocument {
    Snapshot(MsfCatalog),
    Delta(MsfCatalogDelta),
}

impl MsfCatalogDocument {
    pub fn from_json_slice(bytes: &[u8]) -> MoqFormatResult<Self> {
        let raw_val: serde_json::Value = serde_json::from_slice(bytes)?;
        if raw_val
            .get("deltaUpdate")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
        {
            let delta: MsfCatalogDelta = serde_json::from_value(raw_val)?;
            for track in &delta.add_tracks {
                if let Some(sframe) = &track.sframe {
                    sframe.validate()?;
                }
            }
            Ok(Self::Delta(delta))
        } else {
            let snap: MsfCatalog = serde_json::from_value(raw_val)?;
            if snap.version != MSF_CATALOG_VERSION {
                return Err(MoqFormatError::CatalogVersion(snap.version));
            }
            for track in &snap.tracks {
                if let Some(sframe) = &track.sframe {
                    sframe.validate()?;
                }
            }
            Ok(Self::Snapshot(snap))
        }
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
