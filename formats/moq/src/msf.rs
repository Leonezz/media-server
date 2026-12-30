//! draft-ietf-moq-msf-02 §5. Snapshots, ordered updates and initialization
//! references share one field grammar for production and inspection.

mod document;
#[cfg(test)]
mod tests;
mod track;

use std::{
    collections::{HashMap, HashSet},
    fmt,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use serde::{Serialize, Serializer, ser::SerializeStruct};
use wire_codec::{TextInspect, WireSchema};

use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    loc::LocProperty,
    primitives::{FullTrackName, TrackNamespace},
};
pub use track::{
    MsfAccessibility, MsfBuffers, MsfDependency, MsfGroupId, MsfPackaging, MsfStreamMapping,
    MsfTimelineTemplate, MsfTrack, MsfTrackPatch, MsfTrackRole,
};

pub const MSF_CATALOG_VERSION: MsfVersion = MsfVersion::Draft02;
pub const MSF_COMPRESSION: u64 = 0x78;

/// §12.1. Absence is distinct from an explicit "none" when checking scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsfCompression {
    None,
    Gzip,
}

impl MsfCompression {
    pub fn from_properties(props: &[LocProperty]) -> MoqFormatResult<Option<Self>> {
        use crate::transport::kvp::RawParamValue;
        let mut found = None;
        let resolved = crate::loc::resolved_properties(props)?;
        for prop in resolved.iter() {
            if let LocProperty::Unknown(raw) = prop
                && raw.key == MSF_COMPRESSION
            {
                if found.is_some() {
                    return Err(invalid("duplicate MSF compression property"));
                }
                found = Some(match raw.value {
                    RawParamValue::VarInt(0) => Self::None,
                    RawParamValue::VarInt(1) => Self::Gzip,
                    _ => return Err(invalid("unsupported MSF compression")),
                });
            }
        }
        Ok(found)
    }
}

/// YAMS resource limits, not extensions of the MSF grammar.
pub const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_TRACKS: usize = 1024;
const MAX_DELTA_EDITS: usize = 1024;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, wire_codec::InspectLabel)]
#[inspect(table = "msf.version", spec = media_standards::MSF_02, clause = "5.1.1")]
pub enum MsfVersion {
    /// MSF draft-02 catalog syntax.
    #[inspect(value = "draft-02", label = "draft-02")]
    #[default]
    #[serde(rename = "draft-02")]
    Draft02,
}

fn invalid(issue: &'static str) -> MoqFormatError {
    MoqFormatError::InvalidCatalog(issue)
}

wire_codec::value_table! {
    InitializationKind, "msf.02.initialization_type", media_standards::MSF_02, "5.1.7",
    [
        (Text("inline"), Assigned, "inline", "Base64-encoded initialization data in the catalog."),
        (Text("object-property"), Assigned, "object-property", "Initialization data carried by the indicated object property."),
        (Text("track-property"), Assigned, "track-property", "Initialization data carried by the indicated track property."),
    ]
}

/// Inline decoder initialization bytes or a reference to a track or object property.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "msf_init_source", spec = media_standards::MSF_02, syntax = "5.1.7")]
#[wire_transient(
    kind,
    values = InitializationKind,
    rename = "type",
    doc = "Discriminator for the initialization source."
)]
pub enum MsfInitSource {
    Inline(Bytes),
    TrackProperty(u64),
    ObjectProperty(u64),
}

impl fmt::Debug for MsfInitSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inline(bytes) => f
                .debug_struct("Inline")
                .field("length", &bytes.len())
                .finish(),
            Self::TrackProperty(id) => f.debug_tuple("TrackProperty").field(id).finish(),
            Self::ObjectProperty(id) => f.debug_tuple("ObjectProperty").field(id).finish(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "msf_init_data", spec = media_standards::MSF_02, syntax = "5.1.7")]
pub struct MsfInitData {
    /// Catalog-unique identifier referenced by a track's initRef.
    #[wire(domain = Identifier)]
    pub id: String,
    /// Base64 initialization bytes or a hexadecimal property type, selected by the source type.
    #[wire(domain = Contextual, rename = "data")]
    pub source: MsfInitSource,
}

impl fmt::Debug for MsfInitData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MsfInitData")
            .field("inline", &matches!(self.source, MsfInitSource::Inline(_)))
            .finish_non_exhaustive()
    }
}

impl Serialize for MsfInitData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = serializer.serialize_struct("MsfInitData", 3)?;
        fields.serialize_field("id", &self.id)?;
        let (kind, data) = match &self.source {
            MsfInitSource::Inline(bytes) => ("inline", BASE64.encode(bytes)),
            MsfInitSource::TrackProperty(id) => ("track-property", format!("{id:#04X}")),
            MsfInitSource::ObjectProperty(id) => ("object-property", format!("{id:#04X}")),
        };
        fields.serialize_field("type", kind)?;
        fields.serialize_field("data", &data)?;
        fields.end()
    }
}

/// Complete independent snapshot. Only the last snapshot in a terminated
/// broadcast may assert isComplete, and only with the value true.
#[derive(Debug, Default, Clone, PartialEq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(name = "msf_snapshot", spec = media_standards::MSF_02, syntax = "5.1")]
pub struct MsfCatalog {
    /// MSF version string governing the catalog syntax.
    #[wire(values = MsfVersion, semantics = "5.1.1")]
    pub version: MsfVersion,
    /// Wallclock time when the publisher generated this snapshot, in milliseconds since the Unix epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[wire(domain = Numeric, rename = "generatedAt", unit = "ms", semantics = "5.1.2", reference(spec = media_standards::MSF_02, clause = "11.6", role = semantics))]
    pub generated_at: Option<u64>,
    /// When present this must be true, committing the publisher to adding no more tracks or objects.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[wire(domain = Fixed, rename = "isComplete", semantics = "5.1.3")]
    pub is_complete: Option<bool>,
    /// Tracks offered to subscribers by the publisher.
    #[wire(domain = Structure, semantics = "5.1.4")]
    pub tracks: Vec<MsfTrack>,
    /// Tracks on which the subscriber can publish data in the reverse direction.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[wire(domain = Structure, rename = "publishTracks", semantics = "5.1.5")]
    pub publish_tracks: Vec<MsfTrack>,
    /// Initialization sources shared by tracks through their initRef identifiers.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[wire(domain = Structure, rename = "initDataList", semantics = "5.1.7")]
    pub init_data_list: Vec<MsfInitData>,
}

#[derive(Clone, PartialEq, Eq, Serialize, WireSchema)]
#[wire(name = "msf_remove", spec = media_standards::MSF_02, syntax = "5.1.6")]
pub struct MsfTrackRemoveRef {
    /// Namespace of the track to remove, defaulting to the catalog namespace.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "track::namespace_json"
    )]
    #[wire(domain = Identifier, semantics = "5.2.2")]
    pub namespace: Option<Vec<String>>,
    /// Name of the track to remove within that namespace.
    #[wire(domain = Identifier, semantics = "5.2.3")]
    pub name: String,
}

impl MsfTrackRemoveRef {
    pub fn full_track_name(&self, base: &TrackNamespace) -> FullTrackName {
        track::full_name(self.namespace.as_deref(), &self.name, base)
    }
}

impl fmt::Debug for MsfTrackRemoveRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MsfTrackRemoveRef").finish_non_exhaustive()
    }
}

wire_codec::value_table! {
    OperationKind, "msf.02.operation", media_standards::MSF_02, "5.1.6",
    [
        (Text("add"), Assigned, "add", "Adds the supplied tracks to the catalog."),
        (Text("clone"), Assigned, "clone", "Copies a declared track and applies the supplied changes."),
        (Text("remove"), Assigned, "remove", "Removes each referenced track."),
        (Text("update"), Assigned, "update", "Changes fields of a declared track."),
    ]
}

#[derive(Debug, Clone, PartialEq, Serialize, WireSchema)]
#[serde(tag = "op", content = "tracks", rename_all = "lowercase")]
#[wire(name = "msf_operation", spec = media_standards::MSF_02, syntax = "5.1.6")]
#[wire_transient(
    op,
    values = OperationKind,
    doc = "Discriminator selecting the operation's permitted track fields."
)]
#[wire_scope(
    tracks,
    doc = "Ordered array of additions, removals, clones, or updates."
)]
pub enum MsfOperation {
    Add(Vec<MsfTrack>),
    Remove(Vec<MsfTrackRemoveRef>),
    Clone(Vec<MsfTrackPatch>),
    Update(Vec<MsfTrackPatch>),
}

#[derive(Debug, Clone, PartialEq, Serialize, WireSchema)]
#[serde(rename_all = "camelCase")]
#[wire(name = "msf_delta", spec = media_standards::MSF_02, syntax = "5.3")]
pub struct MsfCatalogDelta {
    /// Wallclock time when the publisher generated this delta, in milliseconds since the Unix epoch.
    #[wire(domain = Numeric, rename = "generatedAt", unit = "ms", semantics = "5.1.2", reference(spec = media_standards::MSF_02, clause = "11.6", role = semantics))]
    pub generated_at: u64,
    /// Track operations applied in order to the preceding catalog state.
    #[wire(domain = Structure, rename = "deltaUpdate", semantics = "5.1.6")]
    pub delta_update: Vec<MsfOperation>,
}

impl MsfCatalogDelta {
    /// Full names whose bindings have ceased to exist, in wire order. Resolve
    /// inherited namespaces before deciding whether an update changed identity.
    pub fn retired_names<'a>(
        &'a self,
        base: &'a TrackNamespace,
    ) -> impl Iterator<Item = FullTrackName> + 'a {
        self.delta_update.iter().flat_map(move |op| {
            let (removed, updated): (&[MsfTrackRemoveRef], &[MsfTrackPatch]) = match op {
                MsfOperation::Remove(tracks) => (tracks, &[]),
                MsfOperation::Update(tracks) => (&[], tracks),
                MsfOperation::Add(_) | MsfOperation::Clone(_) => (&[], &[]),
            };
            removed
                .iter()
                .map(move |item| item.full_track_name(base))
                .chain(updated.iter().filter_map(move |patch| {
                    let parent = patch.parent_name.as_deref()?;
                    let namespace = patch.parent_namespace.as_deref();
                    let before = track::full_name(namespace, parent, base);
                    let after = track::full_name(
                        patch.namespace.as_deref().or(namespace),
                        patch.name.as_deref().unwrap_or(parent),
                        base,
                    );
                    (before != after).then_some(before)
                }))
        })
    }

    fn validate(&self) -> MoqFormatResult<()> {
        if self.delta_update.is_empty() || self.delta_update.len() > MAX_DELTA_EDITS {
            return Err(invalid("invalid delta operation count"));
        }
        let mut edits = 0usize;
        let base = TrackNamespace(Vec::new());
        for op in &self.delta_update {
            let n = match op {
                MsfOperation::Add(tracks) => {
                    for track in tracks {
                        track.validate()?;
                    }
                    tracks.len()
                }
                MsfOperation::Remove(tracks) => {
                    for track in tracks {
                        track::check_name(track.namespace.as_deref(), &track.name, &base)?;
                    }
                    tracks.len()
                }
                MsfOperation::Clone(tracks) | MsfOperation::Update(tracks) => {
                    let cloning = matches!(op, MsfOperation::Clone(_));
                    for patch in tracks {
                        let parent = patch
                            .parent_name
                            .as_deref()
                            .ok_or_else(|| invalid("missing parentName"))?;
                        track::check_name(patch.parent_namespace.as_deref(), parent, &base)?;
                        if cloning && patch.name.is_none() {
                            return Err(invalid("missing clone name"));
                        }
                        track::check_name(
                            patch
                                .namespace
                                .as_deref()
                                .or(patch.parent_namespace.as_deref()),
                            patch.name.as_deref().unwrap_or(parent),
                            &base,
                        )?;
                    }
                    tracks.len()
                }
            };
            edits = edits.saturating_add(n);
            if edits > MAX_DELTA_EDITS {
                return Err(invalid("delta edit budget exceeded"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "msf_catalog", spec = media_standards::MSF_02, syntax = "5")]
#[wire_transient(
    member_name,
    domain = Text,
    doc = "JSON member name indexed by its position in the containing object."
)]
#[wire_scope(item, doc = "Array element in source order.")]
#[wire_opaque(
    extension,
    doc = "Opaque JSON value indexed by the position of its member name in the containing object."
)]
#[wire_opaque(invalid_json, doc = "Malformed or incomplete input.")]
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
        let encoded = match self {
            Self::Snapshot(snap) => {
                snap.validate()?;
                serde_json::to_vec(snap)?
            }
            Self::Delta(delta) => {
                delta.validate()?;
                serde_json::to_vec(delta)?
            }
        };
        check_size(encoded.len())?;
        Ok(encoded)
    }
}

fn check_size(length: usize) -> MoqFormatResult<()> {
    if length > MAX_CATALOG_BYTES {
        return Err(MoqFormatError::FieldLengthExceeded {
            field: "MSF catalog",
            length: length as u64,
            max: MAX_CATALOG_BYTES as u64,
        });
    }
    Ok(())
}

impl MsfCatalog {
    /// §5 permits credentials, connection URIs, opaque initialization data,
    /// and key material. Expose only an allowlisted media projection for
    /// inspection, with synthetic names for all noncanonical identifiers.
    pub fn encode_for_inspection(&self) -> MoqFormatResult<Bytes> {
        use crate::codec_id::WebCodecsCodec;
        use std::num::NonZeroU8;

        let mut snapshot = MsfCatalog {
            generated_at: self.generated_at,
            is_complete: self.is_complete,
            ..MsfCatalog::default()
        };
        let mut names = HashSet::new();
        for (index, track) in self.tracks.iter().enumerate() {
            if track.media_role().is_none()
                || matches!(track.codec, Some(WebCodecsCodec::Custom(_)))
            {
                continue;
            }
            let name = match track.name.as_str() {
                canonical @ (FullTrackName::AUDIO_TRACK_NAME | FullTrackName::VIDEO_TRACK_NAME)
                    if names.insert(canonical) =>
                {
                    canonical.to_owned()
                }
                _ => format!("track-{index}"),
            };
            let mut safe = MsfTrack::new(name, MsfPackaging::Loc, track.is_live);
            safe.codec = track.codec.clone();
            safe.role = track.role.clone();
            safe.width = track.width;
            safe.height = track.height;
            safe.bitrate = track.bitrate;
            safe.avg_bitrate = track.avg_bitrate;
            safe.timescale = track.timescale;
            safe.framerate = track.framerate;
            safe.samplerate = track.samplerate;
            safe.packaging_metadata = Some(track.stream_mapping()?.metadata().into());
            if let Some(channels) = &track.channel_config {
                safe.channel_config = Some(match channels.as_str() {
                    "mono" => "1".into(),
                    "stereo" => "2".into(),
                    _ => channels
                        .parse::<NonZeroU8>()
                        .map_or_else(|_| "unspecified".into(), |n| n.to_string()),
                });
            }
            if let Some(
                source @ (MsfInitSource::ObjectProperty(_) | MsfInitSource::TrackProperty(_)),
            ) = self.init_source(track)?
            {
                let id = format!("init-{index}");
                safe.init_ref = Some(id.clone());
                snapshot.init_data_list.push(MsfInitData {
                    id,
                    source: source.clone(),
                });
            }
            snapshot.tracks.push(safe);
        }
        Ok(Bytes::from(
            MsfCatalogDocument::Snapshot(snapshot).to_json_vec()?,
        ))
    }

    pub fn set_inline_init_data(&mut self, index: usize, bytes: &[u8]) -> MoqFormatResult<()> {
        let track = self
            .tracks
            .get_mut(index)
            .ok_or(MoqFormatError::MissingTrack {
                action: "initialize",
                index,
            })?;
        if let Some(entry) = self.init_data_list.iter().find(
            |entry| matches!(&entry.source, MsfInitSource::Inline(existing) if existing == bytes),
        ) {
            track.init_ref = Some(entry.id.clone());
            return Ok(());
        }
        let mut n = self.init_data_list.len();
        let mut id = format!("init{n}");
        while self.init_data_list.iter().any(|entry| entry.id == id) {
            n += 1;
            id = format!("init{n}");
        }
        track.init_ref = Some(id.clone());
        self.init_data_list.push(MsfInitData {
            id,
            source: MsfInitSource::Inline(Bytes::copy_from_slice(bytes)),
        });
        Ok(())
    }

    pub fn init_source(&self, track: &MsfTrack) -> MoqFormatResult<Option<&MsfInitSource>> {
        track
            .init_ref
            .as_deref()
            .map(|id| {
                self.init_data_list
                    .iter()
                    .find(|entry| entry.id == id)
                    .map(|entry| &entry.source)
                    .ok_or_else(|| invalid("unresolved initRef"))
            })
            .transpose()
    }

    /// Inline data is available immediately. Track and object property sources
    /// are resolved at reception, with their scope preserved.
    pub fn decoded_init_data(&self, track: &MsfTrack) -> MoqFormatResult<Option<Bytes>> {
        Ok(match self.init_source(track)? {
            Some(MsfInitSource::Inline(bytes)) => Some(bytes.clone()),
            _ => None,
        })
    }

    pub fn validate(&self) -> MoqFormatResult<()> {
        self.validate_in(&TrackNamespace(Vec::new()))
    }

    /// Resolve inherited namespaces before comparing full names (§5.2.2–3).
    pub fn validate_in(&self, base: &TrackNamespace) -> MoqFormatResult<()> {
        if self.is_complete == Some(false)
            || (self.is_complete == Some(true)
                && self
                    .tracks
                    .iter()
                    .chain(&self.publish_tracks)
                    .any(|t| t.is_live))
        {
            return Err(invalid("invalid broadcast completion marker"));
        }
        if self.tracks.len().saturating_add(self.publish_tracks.len()) > MAX_TRACKS {
            return Err(invalid("too many catalog tracks"));
        }
        let mut init = HashMap::new();
        for entry in &self.init_data_list {
            if entry.id.is_empty() || init.insert(entry.id.as_str(), &entry.source).is_some() {
                return Err(invalid("duplicate or empty initialization identifier"));
            }
        }
        let mut seen = HashSet::new();
        let mut names = HashMap::new();
        let mut groups: HashMap<_, &MsfTrack> = HashMap::new();
        for track in self.tracks.iter().chain(&self.publish_tracks) {
            track.validate()?;
            track::check_name(track.namespace.as_deref(), &track.name, base)?;
            if !seen.insert(track.full_track_name(base)) {
                return Err(invalid("duplicate full track name"));
            }
            *names.entry(track.name.as_str()).or_insert(0usize) += 1;
            if let Some(id) = &track.init_ref {
                let source = init
                    .get(id.as_str())
                    .ok_or_else(|| invalid("unresolved initRef"))?;
                match source {
                    MsfInitSource::Inline(_) => {}
                    MsfInitSource::TrackProperty(property)
                    | MsfInitSource::ObjectProperty(property) => {
                        if !matches!(
                            *property,
                            LocProperty::ID_AUDIO_CONFIG | LocProperty::ID_VIDEO_CONFIG
                        ) || matches!(track.media_role(), Some(MsfTrackRole::Audio))
                            && *property != LocProperty::ID_AUDIO_CONFIG
                            || matches!(track.media_role(), Some(MsfTrackRole::Video))
                                && *property != LocProperty::ID_VIDEO_CONFIG
                        {
                            return Err(invalid("wrong LOC initialization property"));
                        }
                    }
                }
            }
            for (alternate, group) in [(false, track.render_group), (true, track.alt_group)] {
                let Some(group) = group else {
                    continue;
                };
                if let Some(old) = groups.get(&(alternate, group)) {
                    // §5.2.45 applies to every alternate rendition. Only live
                    // members share the latency and buffer rules (§§5.2.9–10).
                    if alternate && old.accessible_window_time != track.accessible_window_time {
                        return Err(invalid("inconsistent alternate group window"));
                    }
                    if !track.is_live {
                        continue;
                    }
                    if old.is_live
                        && (old.target_latency != track.target_latency
                            || old.buffers != track.buffers)
                    {
                        return Err(invalid("inconsistent group playout settings"));
                    }
                }
                // Keep a live representative even when non-live members follow.
                groups.insert((alternate, group), track);
            }
        }
        for track in self.tracks.iter().chain(&self.publish_tracks) {
            for dependency in &track.depends {
                let valid = match dependency {
                    MsfDependency::Track(name) => {
                        name != &track.name && names.get(name.as_str()) == Some(&1)
                    }
                    MsfDependency::RenderGroup(group) => groups.contains_key(&(false, *group)),
                };
                if !valid {
                    return Err(invalid("ambiguous or unresolved track dependency"));
                }
            }
        }
        Ok(())
    }

    pub fn apply_delta(&mut self, delta: &MsfCatalogDelta) -> MoqFormatResult<()> {
        self.apply_delta_in(delta, &TrackNamespace(Vec::new()))
    }

    /// A failure never exposes a partially applied sequence or advances time.
    pub fn apply_delta_in(
        &mut self,
        delta: &MsfCatalogDelta,
        base: &TrackNamespace,
    ) -> MoqFormatResult<()> {
        delta.validate()?;
        let complete = self.is_complete == Some(true);
        let mut staged = self.clone();
        // A small delta can otherwise expand one large label or authInfo
        // into thousands of owned copies. Budget the serialized snapshot
        // and each clone before retaining it in the candidate.
        let mut expansion = serde_json::to_vec(self)?.len();
        check_size(expansion)?;
        let mut declared = HashSet::new();
        let mut ended = HashSet::new();
        for track in self.tracks.iter().chain(&self.publish_tracks) {
            let name = track.full_track_name(base);
            if !track.is_live {
                ended.insert(name.clone());
            }
            declared.insert(name);
        }
        // Validate identities, initialization references and the lifetime
        // promises at every step. Cross-track dependencies can point forward
        // and are resolved only against the final candidate.
        let register = |track: &MsfTrack,
                        prior: Option<&FullTrackName>,
                        declared: &mut HashSet<FullTrackName>,
                        ended: &mut HashSet<FullTrackName>|
         -> MoqFormatResult<()> {
            let name = track.full_track_name(base);
            if complete && prior != Some(&name) {
                return Err(invalid("completed catalog cannot introduce a track"));
            }
            if !declared.insert(name.clone()) {
                return Err(invalid("duplicate full track name"));
            }
            if track.is_live && ended.contains(&name) {
                return Err(invalid("ended track cannot resume"));
            }
            if !track.is_live {
                ended.insert(name);
            }
            track::check_name(track.namespace.as_deref(), &track.name, base)?;
            self.init_source(track)?;
            Ok(())
        };
        for op in &delta.delta_update {
            match op {
                MsfOperation::Add(add) => {
                    for track in add {
                        register(track, None, &mut declared, &mut ended)?;
                        staged.tracks.push(track.clone());
                    }
                }
                MsfOperation::Remove(remove) => {
                    for (index, track) in remove.iter().enumerate() {
                        let full = track.full_track_name(base);
                        let at =
                            staged
                                .position(&full, base)
                                .ok_or(MoqFormatError::MissingTrack {
                                    action: "remove",
                                    index,
                                })?;
                        staged.tracks.remove(at);
                        declared.remove(&full);
                    }
                }
                MsfOperation::Clone(edits) | MsfOperation::Update(edits) => {
                    let cloning = matches!(op, MsfOperation::Clone(_));
                    let action = if cloning { "clone" } else { "update" };
                    for (index, edit) in edits.iter().enumerate() {
                        let parent = edit
                            .parent_name
                            .as_deref()
                            .ok_or_else(|| invalid("missing parentName"))?;
                        let full = track::full_name(edit.parent_namespace.as_deref(), parent, base);
                        let at = staged
                            .position(&full, base)
                            .ok_or(MoqFormatError::MissingTrack { action, index })?;
                        if cloning {
                            let mut track = staged.tracks[at].clone();
                            edit.apply(&mut track);
                            track.validate()?;
                            register(&track, None, &mut declared, &mut ended)?;
                            expansion = expansion.saturating_add(serde_json::to_vec(&track)?.len());
                            check_size(expansion)?;
                            staged.tracks.push(track);
                        } else {
                            let track = &mut staged.tracks[at];
                            if !track.is_live && edit.is_live == Some(true) {
                                return Err(invalid("ended track cannot resume"));
                            }
                            if edit.template.is_some() && track.template != edit.template {
                                return Err(invalid("timeline template is immutable"));
                            }
                            edit.apply(track);
                            track.validate()?;
                            declared.remove(&full);
                            register(track, Some(&full), &mut declared, &mut ended)?;
                        }
                    }
                }
            }
            if declared.len() > MAX_TRACKS {
                return Err(invalid("too many catalog tracks"));
            }
        }
        staged.generated_at = Some(delta.generated_at);
        staged.validate_in(base)?;
        check_size(serde_json::to_vec(&staged)?.len())?;
        *self = staged;
        Ok(())
    }

    fn position(&self, full: &FullTrackName, base: &TrackNamespace) -> Option<usize> {
        self.tracks
            .iter()
            .position(|t| t.name.as_bytes() == full.name && t.full_track_name(base) == *full)
    }
}
