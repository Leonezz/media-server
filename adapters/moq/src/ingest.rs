mod catalog;
mod order;

pub use order::{ObjectStreamOrder, OrderedObjects};
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    num::{NonZeroU8, NonZeroU64},
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use codec_av1::{obu::encode_av1_obus, seq::inspect_av1_sample};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    video::{
        Av1VideoConfig, InbandAvcParameterSets, VideoCodecCommon, VideoConfig, VideoFrameInfo,
        VideoFrameUnit, Vp9VideoConfig,
        reader::{VpSample, VpTrack},
    },
};
use codec_opus::access_unit::OpusAccessUnit;
use codec_vp8::vpcc::VpCodec;
use flate2::bufread::MultiGzDecoder;
use media_core::{MediaFrame, StreamMetadata};
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::{LocHeaderView, LocProperty},
    msf::{
        MsfCatalog, MsfCatalogDocument, MsfCompression, MsfInitSource, MsfStreamMapping, MsfTrack,
        MsfTrackRole,
    },
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, RequestId, SubgroupId, TrackNamespace,
    },
    transport::params::GroupOrder,
};
use yams_diagnostics::{
    Diagnostic, DiagnosticReport, DiagnosticSamples, FailureCount, ResultExt, SampleLevel, frame,
    reason,
};

use crate::{
    codec_bridge::{
        decode_audio_config_from_track, decode_inline_loc_video_config,
        decode_video_config_from_track, parse_h264_payload, parse_hevc_payload,
    },
    errors::{MoqAdapterError, MoqAdapterResult},
};

pub const DEFAULT_MAX_PENDING_OBJECTS: usize = 64;
pub const DEFAULT_MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_PENDING_TRACK_EXPIRY: Duration = Duration::from_secs(5);
pub const DEFAULT_MAX_EXPECTED_TRACKS: usize = 32;
const MAX_RETIRED_TRACKS: usize = 64;
const MAX_MEDIA_OBJECT_BYTES: usize = 32 * 1024 * 1024;

/// A received object. A missing subgroup identifies a datagram.
pub struct MoqIngestObject<'a> {
    pub location: Location,
    pub subgroup: Option<SubgroupId>,
    pub properties: &'a [LocProperty],
    pub payload: Bytes,
}

#[derive(Clone, Default, PartialEq, Eq)]
struct TrackProperties {
    loc: LocHeaderView,
    compression: Option<MsfCompression>,
}

/// MSF-02 §12.1 applies to both catalog and media payloads. RFC 1952 §2.2
/// permits multiple members in one gzip file. Bound their combined output
/// without trusting any member's ISIZE and validate the entire file.
fn msf_payload(
    input: Bytes,
    track: Option<MsfCompression>,
    properties: &[LocProperty],
    limit: usize,
) -> MoqAdapterResult<Bytes> {
    let object = MsfCompression::from_properties(properties)?;
    if input.len() > limit || (track.is_some() && object.is_some()) {
        return Err(MoqAdapterError::InvalidCompression);
    }
    if object.or(track) != Some(MsfCompression::Gzip) {
        return Ok(input);
    }
    let mut decoder = MultiGzDecoder::new(input.as_ref());
    let mut output = Vec::new();
    decoder
        .by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut output)
        .map_err(|_| MoqAdapterError::InvalidCompression)?;
    if output.len() > limit || !decoder.into_inner().is_empty() {
        return Err(MoqAdapterError::InvalidCompression);
    }
    Ok(Bytes::from(output))
}

#[derive(Clone)]
pub struct MoqIngestItem {
    pub track_name: Option<FullTrackName>,
    pub frame: MediaFrame,
    pub inferred_timestamp: bool,
}

impl std::fmt::Debug for MoqIngestItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoqIngestItem")
            .field("has_track", &self.track_name.is_some())
            .field("timestamp_ns", &self.frame.get_presentation_timestamp_ns())
            .field("inferred_timestamp", &self.inferred_timestamp)
            .finish_non_exhaustive()
    }
}

impl MoqIngestItem {
    /// A center publication has one shared audio timeline and independent
    /// video layers. Keep the name on both decoder config and coded video.
    pub fn into_stream_frame(self) -> MediaFrame {
        if self.frame.is_video() {
            self.frame.with_video_layer(
                self.track_name
                    .as_ref()
                    .and_then(FullTrackName::name_str)
                    .map(str::to_owned),
            )
        } else {
            self.frame
        }
    }
}

#[derive(Debug, Clone)]
struct PendingPreCatalogObject {
    track_name: FullTrackName,
    publish: Option<RequestId>,
    location: Location,
    subgroup: Option<SubgroupId>,
    order: Option<GroupOrder>,
    properties: Vec<LocProperty>,
    payload: Bytes,
    size: usize,
}

#[derive(Debug, Default, Clone, Copy)]
struct MediaSequence {
    last_ascending_group: Option<GroupId>,
    next_timestamp: Option<(GroupId, ObjectId, u64)>,
}

#[derive(Debug, Clone)]
struct PublishedTrack {
    name: Arc<FullTrackName>,
    order: GroupOrder,
    sequence: MediaSequence,
}

#[derive(Debug, Clone)]
struct IngestTrackBinding {
    role: MsfTrackRole,
    // The catalog that installed the current independent-stream decoder.
    object_streams_since: Option<Location>,
    codec: WebCodecsCodec,
    timescale: Option<NonZeroU64>,
    name: FullTrackName,
    catalog_index: Option<usize>,
    init: Option<MsfInitSource>,
    config: Option<Arc<MediaFrame>>,
    sequence: MediaSequence,
    progress: TrackProgress,
}

#[derive(Debug, Default, Clone)]
struct TrackProgress {
    last_init_bytes: Option<Bytes>,
    avc: InbandAvcParameterSets,
    last_inband_config: Option<Bytes>,
    vp: Option<VpTrack>,
    nalu_width: Option<u8>,
}

impl TrackProgress {
    fn configure_video(&mut self, config: &VideoConfig) {
        self.nalu_width = config.nalu_length_size();
        self.vp = VpTrack::from_config(config);
        if let VideoConfig::H264(avc) = config
            && let Some(record) = avc.avc_decoder_configuration_record.as_ref()
        {
            self.avc = InbandAvcParameterSets::from_avcc(record);
        }
    }
}

/// The entire directory is validated, but only selected media needs a decoder
/// configuration. A historical read binds one exact full track name.
#[derive(Clone)]
pub enum MediaSelection {
    Roles { video: bool, audio: bool },
    Track(FullTrackName),
}

impl MediaSelection {
    fn wants(&self, name: &FullTrackName, role: &MsfTrackRole) -> bool {
        match self {
            Self::Track(target) => name == target,
            Self::Roles { video, audio } => match role {
                MsfTrackRole::Video => *video,
                MsfTrackRole::Audio => *audio,
                _ => false,
            },
        }
    }
}

/// Per-publication MSF and LOC depackager.
pub struct MoqIngestEngine {
    catalog: Option<MsfCatalog>,
    selection: MediaSelection,
    catalog_namespace: TrackNamespace,
    catalog_compression: Option<MsfCompression>,
    track_properties: HashMap<FullTrackName, TrackProperties>,
    last_catalog_location: Option<Location>,
    catalog_gap: Option<Location>,
    tracks: HashMap<FullTrackName, IngestTrackBinding>,
    publishes: HashMap<RequestId, PublishedTrack>,
    pre_catalog_queue: VecDeque<PendingPreCatalogObject>,
    pending_bytes: usize,
    max_pending_objects: usize,
    max_pending_bytes: usize,
    pending_track_expiry: Duration,
    max_expected_tracks: usize,
    expected_tracks: HashMap<FullTrackName, Instant>,
    retired_tracks: VecDeque<FullTrackName>,
    /// Objects expired on paths that cannot report to the owner directly
    /// (catalog application, per-object housekeeping). Drained by `expire_pending`.
    unreported_expired: usize,
    diagnostics: DiagnosticSamples,
}

impl std::fmt::Debug for MoqIngestEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoqIngestEngine")
            .field("last_catalog_location", &self.last_catalog_location)
            .field("tracks", &self.tracks.len())
            .field("pending_objects", &self.pending_objects())
            .field("pending_bytes", &self.pending_bytes)
            .finish_non_exhaustive()
    }
}

impl Default for MoqIngestEngine {
    fn default() -> Self {
        Self::with_pending_limits(
            DEFAULT_MAX_PENDING_OBJECTS,
            DEFAULT_MAX_PENDING_BYTES,
            DEFAULT_PENDING_TRACK_EXPIRY,
        )
    }
}

impl MoqIngestEngine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take diagnostic samples once, independently of delivered frames.
    pub fn take_diagnostics(&mut self) -> DiagnosticSamples {
        std::mem::take(&mut self.diagnostics)
    }

    pub fn with_pending_limits(
        max_pending_objects: usize,
        max_pending_bytes: usize,
        pending_track_expiry: Duration,
    ) -> Self {
        Self {
            catalog: None,
            selection: MediaSelection::Roles {
                video: true,
                audio: true,
            },
            catalog_namespace: TrackNamespace(Vec::new()),
            catalog_compression: None,
            track_properties: HashMap::new(),
            last_catalog_location: None,
            catalog_gap: None,
            tracks: HashMap::new(),
            publishes: HashMap::new(),
            pre_catalog_queue: VecDeque::new(),
            pending_bytes: 0,
            max_pending_objects,
            max_pending_bytes,
            pending_track_expiry,
            max_expected_tracks: DEFAULT_MAX_EXPECTED_TRACKS,
            expected_tracks: HashMap::new(),
            retired_tracks: VecDeque::new(),
            unreported_expired: 0,
            diagnostics: DiagnosticSamples::default(),
        }
    }

    pub fn with_media_selection(mut self, selection: MediaSelection) -> Self {
        self.selection = selection;
        self
    }

    pub fn with_catalog_namespace(mut self, namespace: TrackNamespace) -> Self {
        self.catalog_namespace = namespace;
        self
    }

    fn is_catalog(&self, name: &FullTrackName) -> bool {
        name.namespace == self.catalog_namespace && name.name == FullTrackName::CATALOG_TRACK_NAME
    }

    pub fn with_max_expected_tracks(mut self, max_expected_tracks: usize) -> Self {
        self.max_expected_tracks = max_expected_tracks;
        self
    }

    fn is_retired_track(&self, track_name: &FullTrackName) -> bool {
        self.retired_tracks.iter().any(|name| name == track_name)
    }

    fn remove_retired_track(&mut self, track_name: &FullTrackName) {
        self.retired_tracks.retain(|name| name != track_name);
    }

    fn retire_pre_catalog_track(&mut self, track_name: FullTrackName) {
        if self.catalog.is_some() || self.is_retired_track(&track_name) {
            return;
        }
        if self.retired_tracks.len() >= MAX_RETIRED_TRACKS {
            self.retired_tracks.pop_front();
        }
        self.retired_tracks.push_back(track_name);
    }

    fn drop_pending_objects(
        &mut self,
        discard: impl Fn(&PendingPreCatalogObject) -> bool,
    ) -> usize {
        let mut dropped = 0usize;
        self.pre_catalog_queue.retain(|item| {
            if discard(item) {
                self.pending_bytes = self.pending_bytes.saturating_sub(item.size);
                dropped += 1;
                false
            } else {
                true
            }
        });
        dropped
    }

    pub fn next_expiry_deadline(&self) -> Option<Instant> {
        self.expected_tracks.values().copied().min()
    }

    /// Bind the group boundary and inferred clock to a specific PUBLISH.
    /// They outlive catalog edits, but not cancellation of the request.
    pub fn begin_publish_at(
        &mut self,
        id: RequestId,
        name: &FullTrackName,
        order: GroupOrder,
        now: Instant,
    ) -> bool {
        if self.publishes.len() >= self.max_expected_tracks
            || self.publishes.contains_key(&id)
            || !self.expect_track_at(name, now)
        {
            return false;
        }
        self.publishes.insert(
            id,
            PublishedTrack {
                name: Arc::new(name.clone()),
                order,
                sequence: MediaSequence::default(),
            },
        );
        true
    }

    pub fn end_publish(&mut self, id: RequestId) -> Option<usize> {
        let track = self.publishes.remove(&id)?;
        let mut dropped = self.drop_pending_objects(|item| item.publish == Some(id));
        if !self
            .publishes
            .values()
            .any(|other| other.name == track.name)
        {
            dropped += self.discard_pending_track(&track.name);
        }
        Some(dropped)
    }

    /// A new subscription cannot reuse a predecessor's group or clock cursor.
    pub fn reset_media_sequence(&mut self, track_name: &FullTrackName) {
        if let Some(binding) = self.tracks.get_mut(track_name) {
            binding.sequence = MediaSequence::default();
        }
    }

    /// An independent historical read owns its own decoder and clock. Copy
    /// only the selected binding, never undelivered media or catalog progress.
    pub fn fork_for_fetch(&self, name: &FullTrackName) -> Self {
        let mut history = Self::with_pending_limits(
            self.max_pending_objects,
            self.max_pending_bytes,
            self.pending_track_expiry,
        )
        .with_catalog_namespace(self.catalog_namespace.clone())
        .with_max_expected_tracks(self.max_expected_tracks)
        .with_media_selection(MediaSelection::Track(name.clone()));
        if self.is_catalog(name) {
            history.catalog_compression = self.catalog_compression;
            return history;
        }
        let mut catalog = MsfCatalog::default();
        if let Some(binding) = self.tracks.get(name)
            && let Some(index) = binding.catalog_index
            && let Some(snapshot) = self.catalog.as_ref()
            && let Some(description) = snapshot.tracks.get(index)
        {
            catalog.tracks.push(description.clone());
            if let Some(id) = &description.init_ref
                && let Some(entry) = snapshot.init_data_list.iter().find(|entry| entry.id == *id)
            {
                catalog.init_data_list.push(entry.clone());
            }
            let mut binding = binding.clone();
            binding.catalog_index = Some(0);
            binding.sequence = MediaSequence::default();
            history.tracks.insert(name.clone(), binding);
        }
        if let Some(header) = self.track_properties.get(name) {
            history
                .track_properties
                .insert(name.clone(), header.clone());
        }
        history.catalog = Some(catalog);
        history
    }

    /// Whether the current catalog (or an inline-configured video track) declares `name`.
    pub fn is_declared(&self, name: &FullTrackName) -> bool {
        self.tracks.contains_key(name)
    }

    /// The peer published this track before the authoritative catalog
    /// declared its mapping. Inline video initialization is provisional.
    pub fn awaits_catalog(&self, name: &FullTrackName) -> bool {
        self.expected_tracks.contains_key(name)
            || self
                .tracks
                .get(name)
                .is_some_and(|track| track.catalog_index.is_none())
    }

    fn note_expired(&mut self, now: Instant) {
        let expired = self.expire_overdue(now);
        self.unreported_expired = self.unreported_expired.saturating_add(expired);
    }

    /// Register a track that the peer has announced/published before the catalog
    /// revision declaring it arrives, so early objects stay buffered until expiry.
    /// Returns `false` when the track cannot be tracked (table full or deadline overflow).
    #[must_use]
    pub fn expect_track_at(&mut self, track_name: &FullTrackName, now: Instant) -> bool {
        if self.is_catalog(track_name) || self.tracks.contains_key(track_name) {
            return true;
        }
        // An overdue entry for the same name is expired before a fresh window starts.
        self.note_expired(now);
        if !self.expected_tracks.contains_key(track_name)
            && self.expected_tracks.len() >= self.max_expected_tracks
        {
            return false;
        }
        let Some(deadline) = now.checked_add(self.pending_track_expiry) else {
            return false;
        };
        self.remove_retired_track(track_name);
        self.expected_tracks
            .entry(track_name.to_owned())
            .or_insert(deadline);
        true
    }

    /// Drop buffered objects belonging to expected tracks whose retention window expired.
    /// Also returns objects expired earlier on paths without an owner to report to.
    pub fn expire_pending(&mut self, now: Instant) -> usize {
        let expired = self.expire_overdue(now);
        expired.saturating_add(std::mem::take(&mut self.unreported_expired))
    }

    fn expire_overdue(&mut self, now: Instant) -> usize {
        let expired: Vec<FullTrackName> = self
            .expected_tracks
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(name, _)| name.clone())
            .collect();
        if expired.is_empty() {
            return 0;
        }
        for name in &expired {
            self.expected_tracks.remove(name);
            self.track_properties.remove(name);
            if self.catalog.is_none() {
                self.retire_pre_catalog_track(name.clone());
            }
        }
        let expired_set: HashSet<_> = expired.into_iter().collect();
        let mut dropped = 0usize;
        self.pre_catalog_queue.retain(|item| {
            if expired_set.contains(&item.track_name) {
                self.pending_bytes = self.pending_bytes.saturating_sub(item.size);
                dropped += 1;
                false
            } else {
                true
            }
        });
        dropped
    }

    /// Discard buffered objects for a cancelled/reset undeclared track.
    pub fn discard_pending_track(&mut self, track_name: &FullTrackName) -> usize {
        self.expected_tracks.remove(track_name);
        if !self.tracks.contains_key(track_name) {
            self.track_properties.remove(track_name);
        }
        if self.catalog.is_none() && !self.tracks.contains_key(track_name) {
            self.retire_pre_catalog_track(track_name.to_owned());
        }
        self.drop_pending_objects(|item| &item.track_name == track_name)
    }

    /// Drain any remaining buffered objects for tracks never declared before EOS.
    pub fn finish(&mut self) -> usize {
        let dropped = self.pre_catalog_queue.len();
        self.pre_catalog_queue.clear();
        self.pending_bytes = 0;
        self.expected_tracks.clear();
        self.publishes.clear();
        self.retired_tracks.clear();
        self.unreported_expired = 0;
        self.diagnostics = DiagnosticSamples::default();
        dropped
    }

    pub fn pending_objects(&self) -> usize {
        self.pre_catalog_queue.len()
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    pub fn last_catalog_location(&self) -> Option<Location> {
        self.last_catalog_location
    }

    /// Furthest observed catalog delta or promised Fill boundary that is
    /// still missing from the committed, contiguous catalog.
    pub fn catalog_gap(&self) -> Option<Location> {
        self.catalog_gap
    }

    /// An interrupted or short Fill can reveal a missing tail even when no
    /// later live object has arrived. Late completion cannot reopen an old gap.
    pub fn note_catalog_gap(&mut self, through: Location) {
        if self.last_catalog_location < Some(through) {
            self.catalog_gap = self.catalog_gap.max(Some(through));
        }
    }

    pub fn catalog(&self) -> Option<&MsfCatalog> {
        self.catalog.as_ref()
    }

    pub fn declared_media_track_names(&self) -> Vec<FullTrackName> {
        self.tracks.keys().cloned().collect()
    }

    /// The codec of a selected media track in the committed catalog. An
    /// inline configuration alone does not constitute a catalog declaration.
    pub fn declared_track_codec(&self, name: &FullTrackName) -> Option<&WebCodecsCodec> {
        let binding = self.tracks.get(name)?;
        binding.catalog_index.map(|_| &binding.codec)
    }

    /// Only this mapping permits independent subgroup streams for each LOC object.
    pub fn uses_object_streams(&self, name: &FullTrackName) -> bool {
        self.tracks
            .get(name)
            .is_some_and(|b| b.object_streams_since.is_some())
    }

    /// On a newly committed catalog, only preserve waiting objects for a
    /// reused decoder and an uninterrupted independent-stream mapping.
    pub fn continues_object_streams(&self, name: &FullTrackName) -> bool {
        self.tracks
            .get(name)
            .and_then(|b| b.object_streams_since)
            .is_some_and(|since| Some(since) < self.last_catalog_location)
    }

    pub fn track_config(&self, name: &FullTrackName) -> Option<&Arc<MediaFrame>> {
        self.tracks.get(name)?.config.as_ref()
    }

    /// Depackage a single media object received on `track_name` into `StreamCenter` [`MediaFrame`]s.
    pub fn on_media_object(
        &mut self,
        track_name: &FullTrackName,
        group_id: GroupId,
        object_id: ObjectId,
        properties: &[LocProperty],
        payload: Bytes,
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        self.on_media_object_at(
            Instant::now(),
            track_name,
            group_id,
            object_id,
            properties,
            payload,
        )
    }

    /// Depackage a single media object at explicit monotonic time `now`.
    pub fn on_media_object_at(
        &mut self,
        now: Instant,
        track_name: &FullTrackName,
        group_id: GroupId,
        object_id: ObjectId,
        properties: &[LocProperty],
        payload: Bytes,
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        self.receive_object_at(
            now,
            track_name,
            None,
            None,
            MoqIngestObject {
                location: Location {
                    group: group_id,
                    object: object_id,
                },
                subgroup: Some(SubgroupId(0)),
                properties,
                payload,
            },
        )
    }

    pub fn on_transport_object_at(
        &mut self,
        now: Instant,
        track_name: &FullTrackName,
        order: GroupOrder,
        object: MoqIngestObject<'_>,
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        self.receive_object_at(now, track_name, None, Some(order), object)
    }

    pub fn on_publish_object_at(
        &mut self,
        now: Instant,
        id: RequestId,
        object: MoqIngestObject<'_>,
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        let track = self
            .publishes
            .get(&id)
            .ok_or(MoqAdapterError::UnknownTrack {
                group: object.location.group.0,
                object: object.location.object.0,
            })?;
        let name = track.name.clone();
        self.receive_object_at(now, &name, Some(id), Some(track.order), object)
    }

    fn receive_object_at(
        &mut self,
        now: Instant,
        track_name: &FullTrackName,
        publish: Option<RequestId>,
        order: Option<GroupOrder>,
        object: MoqIngestObject<'_>,
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        let MoqIngestObject {
            location,
            subgroup,
            properties,
            payload,
        } = object;
        let Location {
            group: group_id,
            object: object_id,
        } = location;
        if self.is_catalog(track_name) {
            if self
                .last_catalog_location
                .is_some_and(|prev| location <= prev)
            {
                return Ok(Vec::new());
            }
            if subgroup != Some(SubgroupId(0)) {
                return Err(MoqAdapterError::CatalogPosition {
                    group: group_id.0,
                    object: object_id.0,
                });
            }
            let items = self.read_catalog(now, location, properties, payload)?;
            self.last_catalog_location = Some(location);
            if self.catalog_gap <= self.last_catalog_location {
                self.catalog_gap = None;
            }
            return Ok(items);
        }
        self.note_expired(now);
        if payload.is_empty() {
            return Ok(Vec::new());
        }

        let mut out = Vec::with_capacity(2);
        let loc_view = LocHeaderView::from_object_properties(properties)?;

        let mut provisional = None;
        let can_buffer = (self.catalog.is_none() && !self.is_retired_track(track_name))
            || self.expected_tracks.contains_key(track_name);
        if !self.tracks.contains_key(track_name) && can_buffer {
            // Inline-configured video may stand in for a catalog only until the
            // first authoritative catalog arrives.
            if self.catalog.is_none()
                && let Some(codec) = &loc_view.codec_string
                && codec.is_video()
                && (loc_view.video_config.is_some()
                    || !matches!(codec, WebCodecsCodec::Avc1 { .. } | WebCodecsCodec::Hvc1(_)))
            {
                let mut progress = TrackProgress::default();
                match codec {
                    WebCodecsCodec::Vp8 => progress.vp = Some(VpTrack::in_band(VpCodec::Vp8)),
                    WebCodecsCodec::Vp09(params) => {
                        progress.configure_video(&VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(
                            params.into(),
                        )));
                    }
                    _ => {}
                }
                provisional = Some(IngestTrackBinding {
                    role: MsfTrackRole::Video,
                    object_streams_since: None,
                    codec: codec.clone(),
                    name: track_name.clone(),
                    catalog_index: None,
                    init: None,
                    timescale: self
                        .track_properties
                        .get(track_name)
                        .and_then(|p| p.loc.timescale),
                    config: None,
                    sequence: MediaSequence::default(),
                    progress,
                });
            } else {
                let mut size = payload.len().saturating_add(track_name.encoded_len());
                for prop in properties {
                    use moq_formats::transport::kvp::RawParamValue;
                    size = size.saturating_add(std::mem::size_of::<LocProperty>());
                    if let RawParamValue::Bytes(bytes) = prop.to_raw()?.value {
                        size = size.saturating_add(bytes.len());
                    }
                }
                if self.pre_catalog_queue.len() >= self.max_pending_objects
                    || self.pending_bytes.saturating_add(size) > self.max_pending_bytes
                {
                    return Err(MoqAdapterError::PreCatalogLimit);
                }
                if self.catalog.is_none() && !self.expected_tracks.contains_key(track_name) {
                    if self.expected_tracks.len() >= self.max_expected_tracks {
                        return Err(MoqAdapterError::PreCatalogLimit);
                    }
                    // Never buffer an object without a deadline that bounds its lifetime.
                    let deadline = now
                        .checked_add(self.pending_track_expiry)
                        .ok_or(MoqAdapterError::PreCatalogLimit)?;
                    self.expected_tracks.insert(track_name.to_owned(), deadline);
                }
                self.pending_bytes += size;
                let item = PendingPreCatalogObject {
                    track_name: track_name.to_owned(),
                    publish,
                    location,
                    subgroup,
                    order,
                    properties: properties.to_vec(),
                    payload,
                    size,
                };
                if order == Some(GroupOrder::Ascending)
                    && let Some(index) = self.pre_catalog_queue.iter().position(|other| {
                        other.order == order
                            && other.publish == publish
                            && &other.track_name == track_name
                            && other.location > location
                    })
                {
                    self.pre_catalog_queue.insert(index, item);
                } else {
                    self.pre_catalog_queue.push_back(item);
                }
                return Ok(Vec::new());
            }
        }
        let payload = msf_payload(
            payload,
            self.track_properties
                .get(track_name)
                .and_then(|t| t.compression),
            properties,
            MAX_MEDIA_OBJECT_BYTES,
        )?;
        let binding = self
            .tracks
            .get_mut(track_name)
            .or(provisional.as_mut())
            .ok_or(MoqAdapterError::UnknownTrack {
                group: group_id.0,
                object: object_id.0,
            })?;
        let sequence = match publish {
            Some(id) => {
                &mut self
                    .publishes
                    .get_mut(&id)
                    .ok_or(MoqAdapterError::UnknownTrack {
                        group: group_id.0,
                        object: object_id.0,
                    })?
                    .sequence
            }
            None => &mut binding.sequence,
        };
        if order == Some(GroupOrder::Ascending)
            && let Some(newer) = sequence
                .last_ascending_group
                .filter(|&last| last > group_id)
        {
            return Err(MoqAdapterError::LateGroup {
                group: group_id.0,
                object: object_id.0,
                newer: newer.0,
            });
        }
        let description = binding
            .catalog_index
            .and_then(|index| self.catalog.as_ref()?.tracks.get(index));
        if loc_view
            .codec_string
            .as_ref()
            .is_some_and(|codec| *codec != binding.codec)
        {
            return Err(MoqAdapterError::UnsupportedCodec("conflicting_codec"));
        }
        if loc_view.video_config.is_some() && binding.role != MsfTrackRole::Video
            || loc_view.audio_config.is_some() && binding.role != MsfTrackRole::Audio
        {
            return Err(MoqAdapterError::UnsupportedCodec(
                "wrong_initialization_kind",
            ));
        }
        if binding.catalog_index.is_some()
            && (loc_view.video_config.is_some() || loc_view.audio_config.is_some())
            && !matches!(binding.init, Some(MsfInitSource::ObjectProperty(_)))
        {
            return Err(MoqAdapterError::UnsupportedCodec(
                "unexpected_object_initialization",
            ));
        }
        if binding.init.is_some()
            && binding.config.is_none()
            && binding.progress.last_init_bytes.is_none()
            && loc_view.video_config.is_none()
            && loc_view.audio_config.is_none()
        {
            return Err(MoqAdapterError::UnsupportedCodec("missing_initialization"));
        }
        let mut state = binding.progress.clone();
        let mut next_timestamp = None;
        let pts_nano = if loc_view.timestamp.is_some() {
            loc_view.timestamp_ns(binding.timescale)
        } else {
            sequence
                .next_timestamp
                .filter(|_| {
                    loc_view
                        .audio_config
                        .as_ref()
                        .is_none_or(|init| state.last_init_bytes.as_ref() == Some(init))
                })
                .filter(|(group, object, _)| (*group, *object) == (group_id, object_id))
                .map(|(_, _, pts)| pts)
        }
        .ok_or(MoqAdapterError::Timestamp {
            group: group_id.0,
            object: object_id.0,
        })?;
        match &binding.role {
            MsfTrackRole::Video => {
                if let Some(inline_vcfg) = &loc_view.video_config
                    && state.last_init_bytes.as_deref() != Some(inline_vcfg.as_ref())
                {
                    let vcfg = decode_inline_loc_video_config(&binding.codec, inline_vcfg).ctx(
                        MoqAdapterError::DecodeInlineVideo,
                        |e| {
                            frame!(
                                "moq.inline_video",
                                group = group_id.0,
                                object = object_id.0,
                                bytes = inline_vcfg.len()
                            )
                            .with_reason(e.reason())
                        },
                    )?;
                    state.last_init_bytes = Some(inline_vcfg.clone());
                    state.configure_video(&vcfg);
                    if state.vp.as_ref().is_none_or(VpTrack::ready) {
                        out.push(MediaFrame::VideoConfig {
                            timestamp_nano: pts_nano,
                            config: Box::new(vcfg),
                            layer_id: None,
                        });
                    }
                }

                let bytes = payload.len();
                let video_context = |codec: &'static str| {
                    frame!(
                        "moq.decode_video",
                        codec,
                        group = group_id.0,
                        object = object_id.0,
                        bytes
                    )
                };
                if binding.codec.is_h264() || binding.codec.is_hevc() {
                    let (unit, codec, inband_cfg) = if binding.codec.is_h264() {
                        let (nal_units, config) =
                            parse_h264_payload(payload, state.nalu_width, &mut state.avc)
                                .ctx(MoqAdapterError::DecodeVideoObject, |e| {
                                    video_context("h264").with_reason(e.reason())
                                })?;
                        (
                            VideoFrameUnit::H264 { nal_units },
                            VideoCodecCommon::AVC,
                            config,
                        )
                    } else {
                        let (nal_units, config) = parse_hevc_payload(payload, state.nalu_width)
                            .ctx(MoqAdapterError::DecodeVideoObject, |e| {
                                video_context("hevc").with_reason(e.reason())
                            })?;
                        (
                            VideoFrameUnit::Hevc { nal_units },
                            VideoCodecCommon::HEVC,
                            config,
                        )
                    };
                    if let Some((sig, vcfg)) = inband_cfg
                        && state.last_inband_config.as_deref() != Some(sig.as_slice())
                        && state.last_init_bytes.is_none()
                    {
                        state.last_inband_config = Some(sig.into());
                        out.push(MediaFrame::VideoConfig {
                            timestamp_nano: pts_nano,
                            config: Box::new(vcfg),
                            layer_id: None,
                        });
                    }
                    let is_key = unit.is_random_access();
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            codec,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: unit,
                    });
                } else if matches!(binding.codec, WebCodecsCodec::Av01(_)) {
                    let av1_info = inspect_av1_sample(payload.clone())
                        .ctx(MoqAdapterError::DecodeVideoObject, |e| {
                            video_context("av1").with_reason(e.diagnostic())
                        })?;
                    if let Some(ref seq) = av1_info.sequence_header {
                        let raw_obus = av1_info
                            .sequence_header_obu
                            .as_ref()
                            .map(|o| encode_av1_obus(std::slice::from_ref(o)));
                        let av1_cfg = Av1VideoConfig::from_sequence_header(seq, raw_obus)
                            .ctx(MoqAdapterError::DecodeVideoObject, |e| {
                                video_context("av1").with_reason(e.diagnostic())
                            })?;
                        let sig = av1_cfg.av1c.config_obus.to_vec();
                        if state.last_inband_config.as_deref() != Some(sig.as_slice())
                            && state.last_init_bytes.is_none()
                        {
                            state.last_inband_config = Some(sig.into());
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(VideoConfig::from(av1_cfg)),
                                layer_id: None,
                            });
                        }
                    }
                    let is_key = av1_info.is_keyframe;
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::AV1,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: VideoFrameUnit::Av1 { frame: payload },
                    });
                } else if let Some(vp) = &mut state.vp {
                    let codec = vp.codec_id();
                    let sample =
                        vp.decode(payload)
                            .ctx(MoqAdapterError::DecodeVideoObject, |e| {
                                let label = if codec == VideoCodecCommon::VP8 {
                                    "vp8"
                                } else {
                                    "vp9"
                                };
                                video_context(label).with_reason(e.diagnostic())
                            })?;
                    if let VpSample::Frame {
                        config,
                        keyframe,
                        payload,
                    } = sample
                    {
                        if let Some(config) = config {
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(config),
                                layer_id: None,
                            });
                        }
                        out.push(MediaFrame::Video {
                            frame_info: VideoFrameInfo::new(
                                codec,
                                if keyframe {
                                    FrameType::KeyFrame
                                } else {
                                    FrameType::CodedFrames
                                },
                                MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                            ),
                            payload,
                        });
                    }
                } else {
                    return Err(MoqAdapterError::UnsupportedCodec("video_codec"));
                }
            }
            MsfTrackRole::Audio => {
                if let Some(raw) = &loc_view.audio_config
                    && state.last_init_bytes.as_ref() != Some(raw)
                {
                    let track = description
                        .ok_or(MoqAdapterError::UnsupportedCodec("missing_audio_track"))?;
                    let (audio_format, config) = decode_audio_config_from_track(track, Some(raw))?
                        .ok_or(MoqAdapterError::UnsupportedAudioCodec)?;
                    state.last_init_bytes = Some(raw.clone());
                    out.push(MediaFrame::AudioConfig {
                        timestamp_nano: pts_nano,
                        audio_format,
                        config: Box::new(config),
                    });
                }
                let Some(MediaFrame::AudioConfig {
                    config,
                    audio_format: format,
                    ..
                }) = out.last().or(binding.config.as_deref())
                else {
                    return Err(MoqAdapterError::UnsupportedCodec("missing_audio_config"));
                };
                let codec_id = AudioCodecCommon::from(config.as_ref());
                if let AudioConfig::Opus(opus) = config.as_ref() {
                    let streams = opus
                        .channel_mapping
                        .as_ref()
                        .map_or(NonZeroU8::MIN, |m| m.stream_count());
                    let samples = OpusAccessUnit::samples_48k(&payload, streams).ctx(
                        MoqAdapterError::DecodeAudioObject,
                        |e| {
                            frame!(
                                "moq.decode_audio",
                                codec = "opus",
                                group = group_id.0,
                                object = object_id.0,
                                bytes = payload.len()
                            )
                            .with_reason(e.diagnostic())
                        },
                    )?;
                    let delta = u64::from(samples) * 1_000_000_000 / 48_000;
                    if let Some(next) = object_id.0.checked_add(1)
                        && let Some(pts) = pts_nano.checked_add(delta)
                    {
                        next_timestamp = Some((group_id, ObjectId(next), pts));
                    }
                }
                out.push(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        codec_id,
                        FrameType::CodedFrames,
                        format.sample_rate,
                        format.sample_format,
                        format.channels,
                        pts_nano,
                    ),
                    payload,
                });
            }
            // Non-media roles do not emit frames.
            _ => {}
        }

        if state.vp.as_ref().is_some_and(|track| !track.ready()) {
            binding.config = None;
        }
        if order == Some(GroupOrder::Ascending)
            && out
                .iter()
                .any(|frame| matches!(frame, MediaFrame::Video { .. } | MediaFrame::Audio { .. }))
        {
            sequence.last_ascending_group = Some(group_id);
        }
        sequence.next_timestamp = next_timestamp;
        binding.progress = state;
        let frames = out
            .into_iter()
            .map(|frame| {
                if matches!(
                    frame,
                    MediaFrame::VideoConfig { .. } | MediaFrame::AudioConfig { .. }
                ) {
                    binding.config = Some(Arc::new(frame.clone()));
                }
                MoqIngestItem {
                    track_name: Some(binding.name.clone()),
                    frame,
                    inferred_timestamp: loc_view.timestamp.is_none(),
                }
            })
            .collect();
        if let Some(new) = provisional {
            self.tracks.insert(track_name.to_owned(), new);
            self.expected_tracks.remove(track_name);
            self.remove_retired_track(track_name);
            // Earlier objects lacked a decoder configuration and cannot precede it.
            let dropped = self.drop_pending_objects(|item| &item.track_name == track_name);
            if dropped > 0 {
                self.diagnostics.record(
                    SampleLevel::Detail,
                    frame!("moq.ingest.promote_track", dropped = dropped),
                    DiagnosticReport::from_reason(reason!("moq.before_configuration")),
                    dropped as u64,
                );
            }
        }
        Ok(frames)
    }
}
