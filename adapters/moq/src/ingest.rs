use std::{
    collections::{HashMap, HashSet, VecDeque},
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
        VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig,
    },
};
use codec_opus::access_unit::OpusAccessUnit;
use codec_vp8::frame::Vp8Frame;
use codec_vp9::config::inspect_vp9_sample;
use media_core::{MediaFrame, StreamMetadata};
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::{LocHeaderView, LocProperty},
    msf::{MsfCatalog, MsfCatalogDocument, MsfTrack, MsfTrackRole},
    primitives::{FullTrackName, GroupId, Location, ObjectId},
};
use wire_codec::WireDecode;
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

#[derive(Debug, Clone)]
pub struct MoqIngestItem {
    pub track_name: Option<Arc<str>>,
    pub frame: MediaFrame,
    pub inferred_timestamp: bool,
}

impl MoqIngestItem {
    /// A center publication has one shared audio timeline and independent
    /// video layers. Keep the name on both decoder config and coded video.
    pub fn into_stream_frame(self) -> MediaFrame {
        if self.frame.is_video() {
            self.frame
                .with_video_layer(self.track_name.map(|name| name.to_string()))
        } else {
            self.frame
        }
    }
}

#[derive(Debug, Clone)]
struct PendingPreCatalogObject {
    track_name: String,
    group_id: GroupId,
    object_id: ObjectId,
    properties: Vec<LocProperty>,
    payload: Bytes,
    size: usize,
}

#[derive(Debug, Clone)]
struct IngestTrackBinding {
    role: MsfTrackRole,
    codec: WebCodecsCodec,
    timescale: Option<NonZeroU64>,
    name: Arc<str>,
    config: Option<Arc<MediaFrame>>,
    progress: TrackProgress,
}

#[derive(Debug, Default, Clone)]
struct TrackProgress {
    last_video_init_bytes: Option<Bytes>,
    avc: InbandAvcParameterSets,
    last_inband_config: Option<Bytes>,
    last_inband_vp8_dims: Option<(u32, u32)>,
    nalu_width: Option<u8>,
    next_timestamp: Option<(GroupId, ObjectId, u64)>,
}

impl TrackProgress {
    fn configure_video(&mut self, config: &VideoConfig) {
        self.nalu_width = config.nalu_length_size();
        if let VideoConfig::H264(avc) = config
            && let Some(record) = avc.avc_decoder_configuration_record.as_ref()
        {
            self.avc = InbandAvcParameterSets::from_avcc(record);
        }
    }
}

/// Per-publication MSF and LOC depackager.
#[derive(Debug)]
pub struct MoqIngestEngine {
    catalog: Option<MsfCatalog>,
    last_catalog_location: Option<Location>,
    tracks: HashMap<String, IngestTrackBinding>,
    pre_catalog_queue: VecDeque<PendingPreCatalogObject>,
    pending_bytes: usize,
    max_pending_objects: usize,
    max_pending_bytes: usize,
    pending_track_expiry: Duration,
    max_expected_tracks: usize,
    expected_tracks: HashMap<String, Instant>,
    retired_tracks: VecDeque<String>,
    /// Objects expired on paths that cannot report to the owner directly
    /// (catalog application, per-object housekeeping). Drained by `expire_pending`.
    unreported_expired: usize,
    diagnostics: DiagnosticSamples,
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
            last_catalog_location: None,
            tracks: HashMap::new(),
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

    pub fn with_max_expected_tracks(mut self, max_expected_tracks: usize) -> Self {
        self.max_expected_tracks = max_expected_tracks;
        self
    }

    fn is_retired_track(&self, track_name: &str) -> bool {
        self.retired_tracks.iter().any(|name| name == track_name)
    }

    fn remove_retired_track(&mut self, track_name: &str) {
        self.retired_tracks.retain(|name| name != track_name);
    }

    fn retire_pre_catalog_track(&mut self, track_name: String) {
        if self.catalog.is_some() || self.is_retired_track(&track_name) {
            return;
        }
        if self.retired_tracks.len() >= MAX_RETIRED_TRACKS {
            self.retired_tracks.pop_front();
        }
        self.retired_tracks.push_back(track_name);
    }

    fn drop_pending_objects_for_track(&mut self, track_name: &str) -> usize {
        let mut dropped = 0usize;
        self.pre_catalog_queue.retain(|item| {
            if item.track_name == track_name {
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

    /// Whether the current catalog (or an inline-configured video track) declares `name`.
    pub fn is_declared(&self, name: &str) -> bool {
        self.tracks.contains_key(name)
    }

    fn note_expired(&mut self, now: Instant) {
        let expired = self.expire_overdue(now);
        self.unreported_expired = self.unreported_expired.saturating_add(expired);
    }

    /// Register a track that the peer has announced/published before the catalog
    /// revision declaring it arrives, so early objects stay buffered until expiry.
    /// Returns `false` when the track cannot be tracked (table full or deadline overflow).
    #[must_use]
    pub fn expect_track_at(&mut self, track_name: &str, now: Instant) -> bool {
        if track_name == FullTrackName::CATALOG_TRACK_NAME || self.tracks.contains_key(track_name) {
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
        let expired: Vec<String> = self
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
            if self.catalog.is_none() {
                self.retire_pre_catalog_track(name.clone());
            }
        }
        let expired_set: HashSet<&str> = expired.iter().map(String::as_str).collect();
        let mut dropped = 0usize;
        self.pre_catalog_queue.retain(|item| {
            if expired_set.contains(item.track_name.as_str()) {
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
    pub fn discard_pending_track(&mut self, track_name: &str) -> usize {
        self.expected_tracks.remove(track_name);
        if self.catalog.is_none() && !self.tracks.contains_key(track_name) {
            self.retire_pre_catalog_track(track_name.to_owned());
        }
        self.drop_pending_objects_for_track(track_name)
    }

    /// Drain any remaining buffered objects for tracks never declared before EOS.
    pub fn finish(&mut self) -> usize {
        let dropped = self.pre_catalog_queue.len();
        self.pre_catalog_queue.clear();
        self.pending_bytes = 0;
        self.expected_tracks.clear();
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

    pub fn catalog(&self) -> Option<&MsfCatalog> {
        self.catalog.as_ref()
    }

    pub fn declared_media_track_names(&self) -> Vec<String> {
        self.tracks.keys().cloned().collect()
    }

    pub fn track_config(&self, name: &str) -> Option<&Arc<MediaFrame>> {
        self.tracks.get(name)?.config.as_ref()
    }

    /// Validate and prepare the entire snapshot before changing any live bindings.
    pub fn on_catalog_object(&mut self, payload: &[u8]) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        self.on_catalog_object_at(Instant::now(), payload)
    }

    /// Validate and apply a catalog snapshot/delta at explicit monotonic time `now`.
    pub fn on_catalog_object_at(
        &mut self,
        now: Instant,
        payload: &[u8],
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        let mut removed = std::collections::HashSet::new();
        let snap = match MsfCatalogDocument::from_json_slice(payload)
            .ctx(MoqAdapterError::ReadCatalog, |e| {
                frame!("moq.read_catalog", bytes = payload.len()).with_reason(e.diagnostic())
            })? {
            MsfCatalogDocument::Snapshot(snap) => snap,
            MsfCatalogDocument::Delta(delta) => {
                let mut next = self
                    .catalog
                    .clone()
                    .ok_or(MoqAdapterError::DeltaBeforeSnapshot)?;
                next.apply_delta(&delta)
                    .ctx(MoqAdapterError::ApplyDelta, |e| {
                        frame!(
                            "moq.apply_delta",
                            add = delta.add_tracks.len(),
                            remove = delta.remove_tracks.len(),
                            clone = delta.clone_tracks.len()
                        )
                        .with_reason(e.diagnostic())
                    })?;
                removed.extend(delta.remove_tracks.into_iter().map(|r| r.name));
                next
            }
        };
        let mut candidate = Self::with_pending_limits(
            self.max_pending_objects,
            self.max_pending_bytes,
            self.pending_track_expiry,
        );
        candidate.max_expected_tracks = self.max_expected_tracks;
        candidate.last_catalog_location = self.last_catalog_location;
        candidate.expected_tracks = self.expected_tracks.clone();
        candidate.unreported_expired = self.unreported_expired;
        let declared: HashSet<String> = snap.tracks.iter().map(|t| t.name.clone()).collect();
        let mut out = Vec::new();
        let mut meta = StreamMetadata::default();
        for (index, track) in snap.tracks.iter().enumerate() {
            let invalid = |issue| MoqAdapterError::InvalidTrack { index, issue };
            let context = |role: &'static str| {
                move |e: &MoqAdapterError| {
                    frame!(
                        "moq.configure_track",
                        index,
                        role,
                        init_data = track.init_data.is_some()
                    )
                    .with_reason(e.reason())
                }
            };
            let name = &track.name;
            if candidate.tracks.contains_key(name) {
                return Err(invalid("duplicate_name"));
            }
            let role = infer_track_role(track);
            if !matches!(role, MsfTrackRole::Video | MsfTrackRole::Audio) {
                continue;
            }
            let codec = track
                .codec
                .clone()
                .ok_or_else(|| invalid("missing_codec"))?;
            let timescale = track
                .timescale
                .map(|rate| NonZeroU64::new(rate).ok_or_else(|| invalid("zero_timescale")))
                .transpose()?;
            let previous = self
                .catalog
                .as_ref()
                .and_then(|c| c.tracks.iter().find(|t| t.name == *name));
            if !removed.contains(name)
                && let Some(prev) = previous
                && prev.namespace == track.namespace
                && prev.codec == track.codec
                && prev.role == track.role
                && prev.init_data == track.init_data
                && prev.width == track.width
                && prev.height == track.height
                && prev.timescale == track.timescale
                && prev.channel_config == track.channel_config
                && prev.samplerate == track.samplerate
                && let Some(binding) = self.tracks.get(name)
            {
                candidate.tracks.insert(name.clone(), binding.clone());
                continue;
            }
            let mut binding = IngestTrackBinding {
                role: role.clone(),
                codec,
                name: Arc::from(name.as_str()),
                timescale,
                config: None,
                progress: TrackProgress::default(),
            };
            let config = match role {
                MsfTrackRole::Video => {
                    if !binding.codec.is_video() {
                        return Err(invalid("video_codec"));
                    }
                    decode_video_config_from_track(track)
                        .ctx(MoqAdapterError::ConfigureTrack, context("video"))?
                        .map(|cfg| {
                            binding.progress.configure_video(&cfg);
                            MediaFrame::VideoConfig {
                                timestamp_nano: 0,
                                config: Box::new(cfg),
                                layer_id: None,
                            }
                        })
                }
                MsfTrackRole::Audio => {
                    let (afmt, acfg) = decode_audio_config_from_track(track)
                        .ctx(MoqAdapterError::ConfigureTrack, context("audio"))?
                        .ok_or_else(|| invalid("missing_audio_config"))?;
                    Some(MediaFrame::AudioConfig {
                        timestamp_nano: 0,
                        audio_format: afmt,
                        config: Box::new(acfg),
                    })
                }
                _ => unreachable!(),
            };
            if let Some(frame) = config {
                if role == MsfTrackRole::Video {
                    binding.progress.last_video_init_bytes =
                        track.decoded_init_data()?.map(Bytes::from);
                }
                binding.config = Some(Arc::new(frame.clone()));
                out.push(MoqIngestItem {
                    track_name: Some(binding.name.clone()),
                    frame,
                    inferred_timestamp: false,
                });
            }
            candidate.tracks.insert(name.clone(), binding);
        }
        // Reused bindings preserve their decoder and timing state, but metadata
        // always describes the complete snapshot, including rate-only updates.
        if self
            .catalog
            .as_ref()
            .is_some_and(|old| old.tracks != snap.tracks)
            || !out.is_empty()
        {
            for track in &snap.tracks {
                let Some(binding) = candidate.tracks.get(&track.name) else {
                    continue;
                };
                let rate = track.bitrate.map(|b| b as f64 / 1000.0);
                match binding.config.as_deref() {
                    Some(MediaFrame::VideoConfig { config, .. }) => {
                        meta.width = track.width;
                        meta.height = track.height;
                        meta.frame_rate = track.framerate;
                        meta.video_data_rate = rate;
                        meta.video_codec = Some(config.as_ref().into());
                    }
                    Some(MediaFrame::AudioConfig {
                        config,
                        audio_format,
                        ..
                    }) => {
                        meta.audio_codec = Some(config.as_ref().into());
                        meta.audio_sample_rate = Some(audio_format.sample_rate.as_hz());
                        meta.audio_sample_size = Some(audio_format.sample_format.bit_depth());
                        meta.audio_channels = Some(audio_format.channels.count());
                        meta.audio_data_rate = rate;
                    }
                    _ => {}
                }
            }
            out.insert(
                0,
                MoqIngestItem {
                    track_name: None,
                    frame: MediaFrame::Metadata {
                        timestamp_nano: 0,
                        metadata: Box::new(meta),
                    },
                    inferred_timestamp: false,
                },
            );
        }
        for old_name in self.tracks.keys() {
            if !candidate.tracks.contains_key(old_name) {
                candidate.expected_tracks.remove(old_name);
            }
        }
        for name in &removed {
            candidate.expected_tracks.remove(name);
        }
        // Every declared name (including non-media roles) is settled by this catalog.
        for declared_name in &declared {
            candidate.expected_tracks.remove(declared_name);
        }
        let overdue: HashSet<String> = candidate
            .expected_tracks
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(name, _)| name.clone())
            .collect();
        for name in &overdue {
            candidate.expected_tracks.remove(name);
        }
        candidate.catalog = Some(snap);
        // All fallible catalog validation has finished. Transfer undrained
        // samples at commit, so a rejected replacement leaves the old batch intact.
        candidate.diagnostics = self.take_diagnostics();
        let mut dropped = FailureCount::default();
        let mut non_media = 0usize;
        for item in self.pre_catalog_queue.drain(..) {
            if overdue.contains(&item.track_name) {
                // Reported by the owner through `expire_pending`, not as an unknown track.
                candidate.unreported_expired = candidate.unreported_expired.saturating_add(1);
            } else if declared.contains(&item.track_name)
                && !candidate.tracks.contains_key(&item.track_name)
            {
                non_media += 1;
            } else if candidate.tracks.contains_key(&item.track_name) {
                match candidate.on_media_object_at(
                    now,
                    &item.track_name,
                    item.group_id,
                    item.object_id,
                    &item.properties,
                    item.payload,
                ) {
                    Ok(frames) => out.extend(frames),
                    Err(error) => {
                        if let Some(count) = dropped.record() {
                            candidate.diagnostics.record(
                                SampleLevel::Warning,
                                frame!(
                                    "moq.replay_early_object",
                                    group_id = item.group_id.0,
                                    object_id = item.object_id.0
                                ),
                                DiagnosticReport::capture(&error).with_fallback(error.reason()),
                                count,
                            );
                        }
                    }
                }
            } else if candidate.expected_tracks.contains_key(&item.track_name) {
                candidate.pending_bytes = candidate.pending_bytes.saturating_add(item.size);
                candidate.pre_catalog_queue.push_back(item);
            } else if let Some(count) = dropped.record() {
                let error = MoqAdapterError::UnknownTrack {
                    group: item.group_id.0,
                    object: item.object_id.0,
                };
                candidate.diagnostics.record(
                    SampleLevel::Warning,
                    frame!(
                        "moq.replay_early_object",
                        group_id = item.group_id.0,
                        object_id = item.object_id.0
                    ),
                    DiagnosticReport::capture(&error).with_fallback(error.reason()),
                    count,
                );
            }
        }
        if non_media > 0 {
            candidate.diagnostics.record(
                SampleLevel::Detail,
                frame!("moq.replay_early_object", dropped = non_media),
                DiagnosticReport::from_reason(reason!("moq.non_media")),
                non_media as u64,
            );
        }
        *self = candidate;
        Ok(out)
    }

    /// Depackage a single media object received on `track_name` into `StreamCenter` [`MediaFrame`]s.
    pub fn on_media_object(
        &mut self,
        track_name: &str,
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
        track_name: &str,
        group_id: GroupId,
        object_id: ObjectId,
        properties: &[LocProperty],
        payload: Bytes,
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        if track_name == FullTrackName::CATALOG_TRACK_NAME {
            let location = Location {
                group: group_id,
                object: object_id,
            };
            if self
                .last_catalog_location
                .is_some_and(|prev| location <= prev)
            {
                return Ok(Vec::new());
            }
            let items = self.on_catalog_object_at(now, &payload)?;
            self.last_catalog_location = Some(location);
            return Ok(items);
        }
        self.note_expired(now);
        if payload.is_empty() {
            return Ok(Vec::new());
        }

        let mut out = Vec::with_capacity(2);
        let loc_view = LocHeaderView::from_properties(properties);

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
                provisional = Some(IngestTrackBinding {
                    role: MsfTrackRole::Video,
                    codec: codec.clone(),
                    name: Arc::from(track_name),
                    timescale: None,
                    config: None,
                    progress: TrackProgress::default(),
                });
            } else {
                let mut size = payload.len().saturating_add(track_name.len());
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
                self.pre_catalog_queue.push_back(PendingPreCatalogObject {
                    track_name: track_name.to_owned(),
                    group_id,
                    object_id,
                    properties: properties.to_vec(),
                    payload,
                    size,
                });
                return Ok(Vec::new());
            }
        }
        let binding = self
            .tracks
            .get_mut(track_name)
            .or(provisional.as_mut())
            .ok_or(MoqAdapterError::UnknownTrack {
                group: group_id.0,
                object: object_id.0,
            })?;
        let mut state = binding.progress.clone();
        let previous = state.next_timestamp.take();
        let pts_nano = if loc_view.timestamp.is_some() {
            loc_view.timestamp_ns(binding.timescale)
        } else {
            previous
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
                    && state.last_video_init_bytes.as_deref() != Some(inline_vcfg.as_ref())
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
                    state.last_video_init_bytes = Some(inline_vcfg.clone());
                    state.configure_video(&vcfg);
                    out.push(MediaFrame::VideoConfig {
                        timestamp_nano: pts_nano,
                        config: Box::new(vcfg),
                        layer_id: None,
                    });
                }

                let marked_key = loc_view.video_frame_marking.is_some_and(|m| m.independent);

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
                        && state.last_video_init_bytes.is_none()
                    {
                        state.last_inband_config = Some(sig.into());
                        out.push(MediaFrame::VideoConfig {
                            timestamp_nano: pts_nano,
                            config: Box::new(vcfg),
                            layer_id: None,
                        });
                    }
                    let is_key = unit.is_random_access_with_hint(marked_key);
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
                            && state.last_video_init_bytes.is_none()
                        {
                            state.last_inband_config = Some(sig.into());
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(VideoConfig::from(av1_cfg)),
                                layer_id: None,
                            });
                        }
                    }
                    let is_key = marked_key || av1_info.is_keyframe;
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
                } else if matches!(binding.codec, WebCodecsCodec::Vp8) {
                    let vp8_hdr = Vp8Frame::decode_exact(payload.clone())
                        .ctx(MoqAdapterError::DecodeVideoObject, |e| {
                            video_context("vp8").with_reason(e.diagnostic())
                        })?
                        .header;
                    if let Some(kf) = vp8_hdr.keyframe() {
                        let dims = kf.display_dimensions();
                        if state.last_inband_vp8_dims != Some(dims) {
                            state.last_inband_vp8_dims = Some(dims);
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(VideoConfig::Vp8(
                                    Vp8VideoConfig::from_keyframe_header(kf),
                                )),
                                layer_id: None,
                            });
                        }
                    }
                    let is_key = marked_key || vp8_hdr.is_keyframe();
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::VP8,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: VideoFrameUnit::Vp8 { frame: payload },
                    });
                } else if matches!(binding.codec, WebCodecsCodec::Vp09(_)) {
                    let vp9_hdr = inspect_vp9_sample(&payload)
                        .ctx(MoqAdapterError::DecodeVideoObject, |e| {
                            video_context("vp9").with_reason(e.diagnostic())
                        })?;
                    if let Some(info) = vp9_hdr.intra_info() {
                        let dims = (info.render_width.get(), info.render_height.get());
                        if state.last_inband_vp8_dims != Some(dims)
                            && state.last_video_init_bytes.is_none()
                        {
                            let cfg = Vp9VideoConfig::from_intra_info(vp9_hdr.profile, info)?;
                            state.last_inband_vp8_dims = Some(dims);
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(VideoConfig::Vp9(cfg)),
                                layer_id: None,
                            });
                        }
                    }
                    let is_key = marked_key || vp9_hdr.is_keyframe();
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::VP9,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: VideoFrameUnit::Vp9 { frame: payload },
                    });
                } else {
                    return Err(MoqAdapterError::UnsupportedCodec("video_codec"));
                }
            }
            MsfTrackRole::Audio => {
                let Some(MediaFrame::AudioConfig {
                    config,
                    audio_format: format,
                    ..
                }) = binding.config.as_deref()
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
                        state.next_timestamp = Some((group_id, ObjectId(next), pts));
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
            let dropped = self.drop_pending_objects_for_track(track_name);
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

fn infer_track_role(track: &MsfTrack) -> MsfTrackRole {
    if let Some(r) = &track.role {
        return r.clone();
    }
    if let Some(codec) = &track.codec {
        if codec.is_h264()
            || matches!(
                codec,
                WebCodecsCodec::Hvc1(_)
                    | WebCodecsCodec::Hev1(_)
                    | WebCodecsCodec::Vp8
                    | WebCodecsCodec::Vp09(_)
                    | WebCodecsCodec::Av01(_)
            )
        {
            return MsfTrackRole::Video;
        }
        if matches!(codec, WebCodecsCodec::Custom(id) if ["mp3", ".mp3", "ac-3", "ec-3"].iter().any(|name| id.eq_ignore_ascii_case(name)))
            || matches!(
                codec,
                WebCodecsCodec::Opus
                    | WebCodecsCodec::Mp4a { .. }
                    | WebCodecsCodec::Flac
                    | WebCodecsCodec::Pcm
            )
        {
            return MsfTrackRole::Audio;
        }
    }
    if track.name.contains("video") {
        MsfTrackRole::Video
    } else if track.name.contains("audio") {
        MsfTrackRole::Audio
    } else {
        MsfTrackRole::Metadata
    }
}
