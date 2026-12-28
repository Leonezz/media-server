//! Single commit point for MSF catalog groups, their initialization
//! references, decoder state and replay of bounded pre-catalog objects.
use moq_formats::msf::MAX_CATALOG_BYTES;

use super::*;
use crate::codec_bridge::AnnouncedAudio;

impl IngestTrackBinding {
    fn configuration_item(&self) -> Option<MoqIngestItem> {
        Some(MoqIngestItem {
            track_name: Some(self.name.clone()),
            frame: self.config.as_deref()?.clone(),
            inferred_timestamp: false,
        })
    }
}

/// Both catalog arrays contain track objects (§5.1.5). Completion also
/// freezes the direction of a track, while §5.2.8 binds its full name.
fn validate_snapshot_transition(
    previous: &MsfCatalog,
    next: &MsfCatalog,
    namespace: &TrackNamespace,
) -> MoqAdapterResult<()> {
    fn tracks(catalog: &MsfCatalog) -> impl Iterator<Item = (bool, &MsfTrack)> {
        catalog
            .tracks
            .iter()
            .map(|track| (false, track))
            .chain(catalog.publish_tracks.iter().map(|track| (true, track)))
    }

    let complete = previous.is_complete == Some(true);
    if complete && next.is_complete != Some(true) {
        return Err(MoqAdapterError::InvalidCatalogGroup(
            "completed broadcast cannot resume",
        ));
    }
    let prior: HashMap<_, _> = tracks(previous)
        .map(|(reverse, track)| (track.full_track_name(namespace), (reverse, track)))
        .collect();
    for (reverse, track) in tracks(next) {
        let old = prior.get(&track.full_track_name(namespace));
        let same_direction = old.filter(|(was_reverse, _)| *was_reverse == reverse);
        if complete && same_direction.is_none() {
            return Err(MoqAdapterError::InvalidCatalogGroup(
                "completed broadcast cannot introduce a track",
            ));
        }
        if old.is_some_and(|(_, old)| !old.is_live && track.is_live)
            || same_direction.is_some_and(|(_, old)| old.template != track.template)
        {
            return Err(MoqAdapterError::InvalidCatalogGroup(
                "invalid track lifecycle transition",
            ));
        }
    }
    Ok(())
}

/// MSF §12.2 requires an explicit reference to the correct initialization
/// property and scope. Check both arrival orders before committing either.
fn validate_track_header(
    index: usize,
    codec: &WebCodecsCodec,
    source: Option<&MsfInitSource>,
    view: &LocHeaderView,
) -> MoqAdapterResult<()> {
    let invalid = |issue| MoqAdapterError::InvalidTrack { index, issue };
    if view
        .codec_string
        .as_ref()
        .is_some_and(|signaled| signaled != codec)
    {
        return Err(invalid("conflicting_codec"));
    }
    if (view.video_config.is_some()
        && !matches!(
            source,
            Some(MsfInitSource::TrackProperty(LocProperty::ID_VIDEO_CONFIG))
        ))
        || (view.audio_config.is_some()
            && !matches!(
                source,
                Some(MsfInitSource::TrackProperty(LocProperty::ID_AUDIO_CONFIG))
            ))
    {
        return Err(invalid("unexpected_track_initialization"));
    }
    Ok(())
}

fn prepare_binding(
    index: usize,
    track: &MsfTrack,
    role: MsfTrackRole,
    name: &FullTrackName,
    source: Option<&MsfInitSource>,
    props: Option<&LocHeaderView>,
    object_streams_since: Option<Location>,
) -> MoqAdapterResult<IngestTrackBinding> {
    let invalid = |issue| MoqAdapterError::InvalidTrack { index, issue };
    let context = |role: &'static str| {
        move |e: &MoqAdapterError| {
            frame!(
                "moq.configure_track",
                index,
                role,
                init_data = track.init_ref.is_some()
            )
            .with_reason(e.reason())
        }
    };
    let codec = track
        .codec
        .clone()
        .ok_or_else(|| invalid("missing_codec"))?;
    if role == MsfTrackRole::Video && !codec.is_video() {
        return Err(invalid("video_codec"));
    }
    if role == MsfTrackRole::Audio
        && matches!(
            source,
            Some(MsfInitSource::ObjectProperty(_) | MsfInitSource::TrackProperty(_))
        )
    {
        AnnouncedAudio::try_from(&codec).ctx(MoqAdapterError::ConfigureTrack, context("audio"))?;
    }
    if let Some(view) = props {
        validate_track_header(index, &codec, source, view)?;
    }
    let mut binding = IngestTrackBinding {
        role: role.clone(),
        object_streams_since,
        codec,
        name: name.clone(),
        catalog_index: Some(index),
        init: source.cloned(),
        // The LOC clock is scoped to a Track or Object Property. A
        // catalog's descriptive timescale does not establish an epoch.
        timescale: props.and_then(|props| props.timescale),
        config: None,
        sequence: MediaSequence::default(),
        progress: TrackProgress::default(),
    };
    let raw = match source {
        None => None,
        Some(MsfInitSource::Inline(data)) => Some(data),
        Some(MsfInitSource::ObjectProperty(_)) => return Ok(binding),
        Some(MsfInitSource::TrackProperty(id)) => {
            let Some(data) = props.and_then(|props| match *id {
                LocProperty::ID_VIDEO_CONFIG => props.video_config.as_ref(),
                LocProperty::ID_AUDIO_CONFIG => props.audio_config.as_ref(),
                _ => None,
            }) else {
                return Ok(binding);
            };
            Some(data)
        }
    };
    let config = match role {
        MsfTrackRole::Video => decode_video_config_from_track(track, raw.map(Bytes::as_ref))
            .ctx(MoqAdapterError::ConfigureTrack, context("video"))?
            .map(|cfg| {
                binding.progress.configure_video(&cfg);
                MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(cfg),
                    layer_id: None,
                }
            }),
        MsfTrackRole::Audio => {
            let (audio_format, cfg) = decode_audio_config_from_track(track, raw.map(Bytes::as_ref))
                .ctx(MoqAdapterError::ConfigureTrack, context("audio"))?
                .ok_or_else(|| invalid("missing_audio_config"))?;
            Some(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format,
                config: Box::new(cfg),
            })
        }
        _ => unreachable!("the catalog selected only supported media roles"),
    };
    binding.progress.last_init_bytes = raw.cloned();
    if binding.progress.vp.as_ref().is_none_or(VpTrack::ready) {
        binding.config = config.map(Arc::new);
    } else if raw.is_none() && binding.codec == WebCodecsCodec::Vp8 {
        binding.progress.vp = Some(VpTrack::in_band(VpCodec::Vp8));
    }
    Ok(binding)
}

impl MoqIngestEngine {
    /// Include every selected configuration, even on a rate-only catalog edit.
    pub fn include_track_metadata(
        &self,
        track: &MsfTrack,
        meta: &mut StreamMetadata,
    ) -> Option<&Arc<MediaFrame>> {
        let frame = self.track_config(&track.full_track_name(&self.catalog_namespace))?;
        let rate = track
            .avg_bitrate
            .or(track.bitrate)
            .map(|b| b as f64 / 1000.0);
        match frame.as_ref() {
            MediaFrame::VideoConfig { config, .. } => {
                meta.width = track.width;
                meta.height = track.height;
                meta.frame_rate = track.framerate;
                meta.video_data_rate = rate;
                meta.video_codec = Some(config.as_ref().into());
            }
            MediaFrame::AudioConfig {
                config,
                audio_format,
                ..
            } => {
                meta.audio_codec = Some(config.as_ref().into());
                meta.audio_sample_rate = Some(audio_format.sample_rate.as_hz());
                meta.audio_sample_size = Some(audio_format.sample_format.bit_depth());
                meta.audio_channels = Some(audio_format.channels.count());
                meta.audio_data_rate = rate;
            }
            _ => return None,
        }
        Some(frame)
    }

    /// WireTap observes the most recently committed independent view,
    /// including any successfully applied deltas.
    pub fn catalog_for_inspection(&self) -> MoqAdapterResult<Option<Bytes>> {
        Ok(self
            .catalog
            .as_ref()
            .map(MsfCatalog::encode_for_inspection)
            .transpose()?)
    }

    /// Apply properties carried by PUBLISH, SUBSCRIBE_OK or REQUEST_OK. They can
    /// arrive on either side of the independent catalog and may complete a
    /// previously unresolved Track initialization. Reject before committing.
    pub fn set_track_properties(
        &mut self,
        track: &FullTrackName,
        properties: &[LocProperty],
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        let header = TrackProperties {
            loc: LocHeaderView::from_track_properties(properties)?,
            compression: MsfCompression::from_properties(properties)?,
        };
        if self.is_catalog(track) {
            self.catalog_compression = header.compression;
            return Ok(Vec::new());
        }
        let view = &header.loc;
        if self.track_properties.get(track) == Some(&header)
            || (header == TrackProperties::default() && !self.track_properties.contains_key(track))
        {
            return Ok(Vec::new());
        }
        if !self.tracks.contains_key(track)
            && !self.track_properties.contains_key(track)
            && self.track_properties.len()
                >= self.max_expected_tracks.saturating_add(self.tracks.len())
        {
            return Err(MoqAdapterError::PreCatalogLimit);
        }
        let cost = |name: &FullTrackName, header: &LocHeaderView| {
            name.encoded_len()
                .saturating_add(header.video_config.as_ref().map_or(0, Bytes::len))
                .saturating_add(header.audio_config.as_ref().map_or(0, Bytes::len))
                .saturating_add(
                    header
                        .codec_string
                        .as_ref()
                        .map_or(0, |codec| codec.to_string().len()),
                )
        };
        let cost = self
            .track_properties
            .iter()
            .filter(|(name, _)| *name != track)
            .fold(cost(track, view), |bytes, (name, header)| {
                bytes.saturating_add(cost(name, &header.loc))
            });
        if cost > self.max_pending_bytes {
            return Err(MoqAdapterError::PreCatalogLimit);
        }
        let mut out = Vec::new();
        if let Some(current) = self.tracks.get(track)
            && let Some(index) = current.catalog_index
            && let Some(description) = self.catalog.as_ref().and_then(|c| c.tracks.get(index))
        {
            if matches!(current.init, Some(MsfInitSource::TrackProperty(_))) {
                if let Some(previous) = self.track_properties.get(track).map(|h| &h.loc)
                    && (previous.video_config.is_some()
                        && previous.video_config != view.video_config
                        || previous.audio_config.is_some()
                            && previous.audio_config != view.audio_config)
                {
                    return Err(MoqAdapterError::InvalidTrack {
                        index,
                        issue: "changed_track_initialization",
                    });
                }
                let mut binding = prepare_binding(
                    index,
                    description,
                    current.role.clone(),
                    track,
                    current.init.as_ref(),
                    Some(view),
                    current.object_streams_since,
                )?;
                binding.sequence.last_ascending_group = current.sequence.last_ascending_group;
                if let Some(item) = binding.configuration_item() {
                    out.push(item);
                }
                self.tracks.insert(track.clone(), binding);
            } else if let Some(binding) = self.tracks.get_mut(track) {
                validate_track_header(index, &binding.codec, binding.init.as_ref(), view)?;
                if binding.timescale != view.timescale {
                    binding.sequence.next_timestamp = None;
                    binding.timescale = view.timescale;
                }
            }
        }
        if matches!(
            self.tracks.get(track).map(|binding| &binding.init),
            Some(Some(MsfInitSource::TrackProperty(_)))
        ) || self
            .track_properties
            .get(track)
            .and_then(|header| header.loc.timescale)
            != view.timescale
        {
            for published in self
                .publishes
                .values_mut()
                .filter(|p| p.name.as_ref() == track)
            {
                published.sequence.next_timestamp = None;
            }
        }
        self.track_properties.insert(track.clone(), header);
        Ok(out)
    }

    pub(super) fn read_catalog(
        &mut self,
        now: Instant,
        location: Location,
        properties: &[LocProperty],
        payload: Bytes,
    ) -> MoqAdapterResult<Vec<MoqIngestItem>> {
        if location.object.0 != 0
            && !self.last_catalog_location.is_some_and(|prev| {
                prev.group == location.group
                    && prev.object.0.checked_add(1) == Some(location.object.0)
            })
        {
            self.note_catalog_gap(location);
            return Err(MoqAdapterError::CatalogGap {
                group: location.group.0,
                object: location.object.0,
            });
        }
        let payload = msf_payload(
            payload,
            self.catalog_compression,
            properties,
            MAX_CATALOG_BYTES,
        )?;
        let mut removed = HashSet::new();
        let snap = match MsfCatalogDocument::from_json_slice(&payload)
            .ctx(MoqAdapterError::ReadCatalog, |e| {
                frame!("moq.read_catalog", bytes = payload.len()).with_reason(e.diagnostic())
            })? {
            MsfCatalogDocument::Snapshot(snap) => {
                if location.object.0 != 0 {
                    return Err(MoqAdapterError::InvalidCatalogGroup(
                        "independent catalog must start a group",
                    ));
                }
                snap.validate_in(&self.catalog_namespace)?;
                if let Some(previous) = &self.catalog {
                    validate_snapshot_transition(previous, &snap, &self.catalog_namespace)?;
                }
                snap
            }
            MsfCatalogDocument::Delta(delta) => {
                if location.object.0 == 0 {
                    return Err(MoqAdapterError::InvalidCatalogGroup(
                        "delta cannot start a group",
                    ));
                }
                let mut next = self
                    .catalog
                    .clone()
                    .ok_or(MoqAdapterError::DeltaBeforeSnapshot)?;
                next.apply_delta_in(&delta, &self.catalog_namespace).ctx(
                    MoqAdapterError::ApplyDelta,
                    |e| {
                        frame!("moq.apply_delta", operations = delta.delta_update.len())
                            .with_reason(e.diagnostic())
                    },
                )?;
                removed.extend(delta.retired_names(&self.catalog_namespace));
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
        candidate.catalog_gap = self.catalog_gap;
        candidate.expected_tracks = self.expected_tracks.clone();
        candidate.unreported_expired = self.unreported_expired;
        candidate.catalog_namespace = self.catalog_namespace.clone();
        candidate.selection = self.selection.clone();
        candidate.catalog_compression = self.catalog_compression;
        let declared: HashSet<_> = snap
            .tracks
            .iter()
            .map(|t| t.full_track_name(&self.catalog_namespace))
            .collect();
        let mut out = Vec::new();
        let mut meta = StreamMetadata::default();
        let mut reused_names = HashSet::new();
        for (index, track) in snap.tracks.iter().enumerate() {
            let Some(role) = track.media_role() else {
                continue;
            };
            let name = track.full_track_name(&self.catalog_namespace);
            if !self.selection.wants(&name, &role) {
                continue;
            }
            let source = snap.init_source(track)?;
            let object_mapping = track.stream_mapping()? == MsfStreamMapping::Object;
            let previous = self.tracks.get(&name);
            let previous_track = previous
                .and_then(|binding| self.catalog.as_ref()?.tracks.get(binding.catalog_index?));
            if !removed.contains(&name)
                && let (Some(prev), Some(binding)) = (previous_track, previous)
                && prev.codec == track.codec
                && role == binding.role
                && binding.init.as_ref() == source
                && prev.width == track.width
                && prev.height == track.height
                && prev.timescale == track.timescale
                && prev.channel_config == track.channel_config
                && prev.samplerate == track.samplerate
            {
                let mut reused = binding.clone();
                reused.catalog_index = Some(index);
                reused.object_streams_since =
                    object_mapping.then_some(binding.object_streams_since.unwrap_or(location));
                reused_names.insert(name.clone());
                candidate.tracks.insert(name, reused);
                continue;
            }
            let mut binding = prepare_binding(
                index,
                track,
                role,
                &name,
                source,
                self.track_properties.get(&name).map(|h| &h.loc),
                object_mapping.then_some(location),
            )?;
            // The subscription still owns the committed group boundary,
            // even if this catalog has replaced the decoder.
            binding.sequence.last_ascending_group =
                previous.and_then(|old| old.sequence.last_ascending_group);
            if let Some(item) = binding.configuration_item() {
                out.push(item);
            }
            candidate.tracks.insert(name, binding);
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
                candidate.include_track_metadata(track, &mut meta);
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
        let overdue: HashSet<FullTrackName> = candidate
            .expected_tracks
            .iter()
            .filter(|(_, deadline)| **deadline <= now)
            .map(|(name, _)| name.clone())
            .collect();
        for name in &overdue {
            candidate.expected_tracks.remove(name);
        }
        self.track_properties.retain(|name, _| {
            candidate.tracks.contains_key(name) || candidate.expected_tracks.contains_key(name)
        });
        candidate.track_properties = std::mem::take(&mut self.track_properties);
        candidate.catalog = Some(snap);
        candidate.publishes = std::mem::take(&mut self.publishes);
        for published in candidate.publishes.values_mut() {
            if !reused_names.contains(published.name.as_ref()) {
                published.sequence.next_timestamp = None;
            }
        }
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
                match candidate.receive_object_at(
                    now,
                    &item.track_name,
                    item.publish,
                    item.order,
                    MoqIngestObject {
                        location: item.location,
                        subgroup: item.subgroup,
                        properties: &item.properties,
                        payload: item.payload,
                    },
                ) {
                    Ok(frames) => out.extend(frames),
                    Err(error) => {
                        if let Some(count) = dropped.record() {
                            candidate.diagnostics.record(
                                SampleLevel::Warning,
                                frame!(
                                    "moq.replay_early_object",
                                    group_id = item.location.group.0,
                                    object_id = item.location.object.0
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
                    group: item.location.group.0,
                    object: item.location.object.0,
                };
                candidate.diagnostics.record(
                    SampleLevel::Warning,
                    frame!(
                        "moq.replay_early_object",
                        group_id = item.location.group.0,
                        object_id = item.location.object.0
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
}
