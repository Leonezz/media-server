use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::tap::{TapUnitId, WireTap};
use codec_common::video::VideoCodecCommon;
use media_core::{MediaFrame, StreamMetadata};
use moq_adapter::ingest::MoqIngestEngine;
use moq_formats::{
    codec_id::WebCodecsCodec,
    msf::{MsfCatalog, MsfTrack, MsfTrackRole},
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, RequestId, SubscriberPriority, TrackAlias,
        TrackNamespace,
    },
    transport::params::{GroupOrder, MessageParameter, SubscriptionFilter},
};
use moq_proto::{
    errors::{MoqProtoError, MoqProtoResult},
    moqt_engine::MoqtSessionEngine,
};

use super::{MoqClientEngine, MoqClientEngineEvent, MoqSessionMode};

/// Only delivered objects cover the live path. The same Object ID often
/// appears in thousands of consecutive groups, even for audio-only joins.
/// Store exact inclusive group runs per Object ID so holes remain visible
/// and either arrival direction can extend an existing run.
#[derive(Default)]
struct SpliceCoverage {
    runs: BTreeMap<(ObjectId, GroupId), GroupId>,
}

impl SpliceCoverage {
    // Bound sparse metadata independently of the pending payload queue.
    // One subscription gets at most one concurrent FETCH's share of bytes.
    const MAX_RUNS: usize = super::MAX_PENDING_ACCEPT_BYTES
        / super::MAX_PENDING_FETCHES
        / size_of::<((ObjectId, GroupId), GroupId)>();

    fn preceding(&self, location: Location) -> Option<(GroupId, GroupId)> {
        self.runs
            .range((location.object, GroupId(0))..=(location.object, location.group))
            .next_back()
            .map(|(&(_, start), &end)| (start, end))
    }

    fn contains(&self, location: Location) -> bool {
        self.preceding(location)
            .is_some_and(|(_, end)| location.group <= end)
    }

    fn record(&mut self, location: Location) -> Result<(), &'static str> {
        let Location { group, object } = location;
        let start = match self.preceding(location) {
            Some((_, end)) if group <= end => return Ok(()),
            Some((start, end)) if end.next() == group => start,
            _ => group,
        };
        let end = self.runs.remove(&(object, group.next())).unwrap_or(group);
        // Refuse a new disjoint run rather than silently replaying an evicted
        // object when a delayed live stream arrives after FETCH FIN.
        if start == group && self.runs.len() >= Self::MAX_RUNS {
            return Err("joining FETCH coverage limit exceeded");
        }
        self.runs.insert((object, start), end);
        Ok(())
    }
}

struct SelectedTrack {
    id: RequestId,
    video: bool,
    alias: Option<TrackAlias>,
    response_by: Option<Instant>,
    order: GroupOrder,
    boundary: Option<GroupId>,
    spliced: SpliceCoverage,
    interrupted: bool,
}

impl SelectedTrack {
    fn follows(&self, next: GroupId, previous: GroupId) -> bool {
        match self.order {
            GroupOrder::Descending => next < previous,
            _ => next > previous,
        }
    }

    fn interrupt(&mut self, group: Option<GroupId>) -> bool {
        // QUIC streams can be reordered. A reset of an earlier group cannot
        // invalidate an independent frame that has already arrived after it.
        if let Some(group) = group {
            if self.boundary.is_some_and(|last| self.follows(last, group)) {
                return false;
            }
            self.boundary = Some(group);
        }
        self.interrupted = true;
        self.video
    }
}

pub(super) struct CatalogSelection {
    response_timeout: Duration,
    request_id: Option<RequestId>,
    catalog_response_by: Option<Instant>,
    missing_selection_by: Option<Instant>,
    preferred_video: Option<String>,
    subscriptions: HashMap<String, SelectedTrack>,
    emitted: HashMap<String, Arc<MediaFrame>>,
}

impl CatalogSelection {
    pub(super) fn new(response_timeout: Duration) -> Self {
        Self {
            response_timeout,
            request_id: None,
            catalog_response_by: None,
            missing_selection_by: None,
            preferred_video: None,
            subscriptions: HashMap::new(),
            emitted: HashMap::new(),
        }
    }

    pub(super) fn awaiting_catalog_accept(&self) -> bool {
        self.catalog_response_by.is_some()
    }

    pub(super) fn has_missing_selection(&self) -> bool {
        self.missing_selection_by.is_some()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.subscriptions
            .values()
            .filter_map(|track| track.response_by)
            .chain(self.catalog_response_by)
            .chain(self.missing_selection_by)
            .min()
    }

    pub(super) fn rejected(&mut self, id: RequestId) -> bool {
        if self.request_id == Some(id) {
            self.request_id = None;
            self.catalog_response_by = None;
            return true;
        }
        let before = self.subscriptions.len();
        self.subscriptions.retain(|_, track| track.id != id);
        before != self.subscriptions.len()
    }

    pub(super) fn video_requests(&self) -> impl Iterator<Item = RequestId> + '_ {
        self.subscriptions
            .values()
            .filter_map(|track| track.video.then_some(track.id))
    }

    pub(super) fn accepted(&mut self, name: &str, id: RequestId, alias: TrackAlias) -> bool {
        if self.request_id == Some(id) {
            self.catalog_response_by = None;
        }
        let Some(track) = self
            .subscriptions
            .get_mut(name)
            .filter(|track| track.id == id)
        else {
            return false;
        };
        track.alias = Some(alias);
        track.response_by = None;
        track.video
    }

    pub(super) fn interrupted(&self) -> bool {
        self.subscriptions.values().any(|track| track.interrupted)
    }

    pub(super) fn accepts_object(&self, name: &str, id: RequestId, alias: TrackAlias) -> bool {
        if name == FullTrackName::CATALOG_TRACK_NAME {
            return self.request_id == Some(id) && !self.awaiting_catalog_accept();
        }
        self.subscriptions
            .get(name)
            .is_some_and(|track| track.id == id && track.alias == Some(alias))
    }

    pub(super) fn accepted_parent(&self, id: RequestId) -> Option<(String, TrackAlias)> {
        let (name, track) = self
            .subscriptions
            .iter()
            .find(|(_, track)| track.id == id)?;
        Some((name.clone(), track.alias?))
    }

    pub(super) fn mark_fetched(
        &mut self,
        name: &str,
        location: Location,
    ) -> Result<(), &'static str> {
        if let Some(track) = self.subscriptions.get_mut(name) {
            track.spliced.record(location)?;
        }
        Ok(())
    }

    pub(super) fn covered_by_fetch(&self, name: &str, location: Location) -> bool {
        self.subscriptions
            .get(name)
            .is_some_and(|s| s.spliced.contains(location))
    }

    /// The engine has already checked the active subscription or FETCH.
    /// Late damage in an older group cannot revoke a newer recovery boundary.
    pub(super) fn interrupt_object(&mut self, name: &str, group: GroupId) -> bool {
        self.subscriptions
            .get_mut(name)
            .is_some_and(|track| track.interrupt(Some(group)))
    }

    pub(super) fn interrupt(
        &mut self,
        subgroup: Option<(FullTrackName, TrackAlias, GroupId, RequestId)>,
    ) -> Option<bool> {
        if let Some((name, alias, group, id)) = subgroup {
            let track = self.subscriptions.get_mut(name.name_str()?)?;
            return (track.id == id && track.alias == Some(alias))
                .then(|| track.interrupt(Some(group)));
        }
        // QUIC may discard the header entirely. Require a fresh independent
        // boundary for every active track before declaring a clean live EOF.
        let mut video = false;
        for track in self.subscriptions.values_mut() {
            video |= track.interrupt(None);
        }
        Some(video)
    }

    pub(super) fn observe_media(
        &mut self,
        name: &str,
        alias: TrackAlias,
        group: GroupId,
        frame: &MediaFrame,
    ) {
        if let Some(track) = self.subscriptions.get_mut(name)
            && track.alias == Some(alias)
            && (frame.is_video_key_frame() || matches!(frame, MediaFrame::Audio { .. }))
            && track.boundary.is_none_or(|last| track.follows(group, last))
        {
            track.boundary = Some(group);
            track.interrupted = false;
        }
    }

    pub(super) fn cancel(&mut self, moqt: &mut MoqtSessionEngine) {
        self.catalog_response_by = None;
        self.missing_selection_by = None;
        for (_, track) in self.subscriptions.drain() {
            moqt.cancel_request(track.id);
        }
        if let Some(id) = self.request_id.take() {
            moqt.cancel_request(id);
        }
    }

    fn reconcile(
        &mut self,
        now: Instant,
        mode: &MoqSessionMode,
        namespace: &TrackNamespace,
        cat: &MsfCatalog,
        auth: Vec<MessageParameter>,
        moqt: &mut MoqtSessionEngine,
    ) -> MoqProtoResult<()> {
        let MoqSessionMode::PullSubscribe {
            want_video,
            want_audio,
            filter,
            group_order,
        } = *mode
        else {
            return Ok(());
        };
        let declared: HashSet<&str> = cat.tracks.iter().map(|t| t.name.as_str()).collect();
        self.subscriptions.retain(|name, track| {
            let keep = declared.contains(name.as_str())
                && (!track.video
                    || self
                        .preferred_video
                        .as_ref()
                        .is_none_or(|target| target == name));
            if !keep {
                moqt.cancel_request(track.id);
            }
            keep
        });

        let mut has_video = self.video_requests().next().is_some();
        for track in &cat.tracks {
            if self.subscriptions.contains_key(&track.name) {
                continue;
            }
            let (is_video, priority) = match classify_msf_track_role(track) {
                MsfTrackRole::Video
                    if want_video
                        && !has_video
                        && self
                            .preferred_video
                            .as_ref()
                            .is_none_or(|target| target == &track.name) =>
                {
                    (true, SubscriberPriority(128))
                }
                MsfTrackRole::Audio if want_audio => (false, SubscriberPriority(32)),
                _ => continue,
            };
            let response_by =
                now.checked_add(self.response_timeout)
                    .ok_or(MoqProtoError::Protocol(
                        "SUBSCRIBE response timeout overflow",
                    ))?;
            let full = FullTrackName::new(namespace.clone(), track.name.clone());
            let id = moqt.send_subscribe(full, priority, group_order, filter, auth.clone())?;
            self.subscriptions.insert(
                track.name.clone(),
                SelectedTrack {
                    id,
                    video: is_video,
                    alias: None,
                    response_by: Some(response_by),
                    order: group_order,
                    boundary: None,
                    spliced: SpliceCoverage::default(),
                    interrupted: false,
                },
            );
            has_video |= is_video;
        }
        let missing = ((want_video || want_audio) && self.subscriptions.is_empty())
            || (want_video && self.preferred_video.is_some() && !has_video);
        if missing {
            if self.missing_selection_by.is_none() {
                self.missing_selection_by = Some(now.checked_add(self.response_timeout).ok_or(
                    MoqProtoError::Protocol("SUBSCRIBE selection timeout overflow"),
                )?);
            }
        } else {
            self.missing_selection_by = None;
        }
        Ok(())
    }

    pub(super) fn selected(&self, mode: &MoqSessionMode, name: &str) -> bool {
        match mode {
            MoqSessionMode::PullFetch { track_name, .. } => track_name == name,
            MoqSessionMode::PullSubscribe { .. } => self.subscriptions.contains_key(name),
            MoqSessionMode::Push { .. } => false,
        }
    }

    fn config_changes(
        &mut self,
        mode: &MoqSessionMode,
        cat: &MsfCatalog,
        ingest: &MoqIngestEngine,
    ) -> Vec<MediaFrame> {
        let mut meta = StreamMetadata::default();

        let mut cfg_frames = Vec::new();

        let mut active = HashMap::new();
        for track in &cat.tracks {
            if !self.selected(mode, &track.name) {
                continue;
            }
            let Some(config) = ingest.track_config(&track.name) else {
                continue;
            };
            active.insert(track.name.clone(), config.clone());
            if self
                .emitted
                .get(&track.name)
                .is_some_and(|previous| Arc::ptr_eq(previous, config))
            {
                continue;
            }
            match config.as_ref() {
                MediaFrame::VideoConfig { config, .. } => {
                    meta.video_codec = Some(VideoCodecCommon::from(config.as_ref()));
                    meta.width = track.width;
                    meta.height = track.height;
                    meta.frame_rate = track.framerate;
                    meta.video_data_rate = track.bitrate.map(|b| b as f64 / 1000.0);
                }
                MediaFrame::AudioConfig {
                    audio_format,
                    config,
                    ..
                } => {
                    meta.audio_codec = Some(config.as_ref().into());
                    meta.audio_sample_rate = Some(audio_format.sample_rate.as_hz());
                    meta.audio_sample_size = Some(audio_format.sample_format.bit_depth());
                    meta.audio_channels = Some(audio_format.channels.count());
                    meta.audio_data_rate = track.bitrate.map(|b| b as f64 / 1000.0);
                }
                _ => continue,
            }
            cfg_frames.push(config.as_ref().clone());
        }
        self.emitted = active;

        if !cfg_frames.is_empty() {
            cfg_frames.insert(
                0,
                MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(meta),
                },
            );
        }

        cfg_frames
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    /// Join the selected video subscription, or the first audio subscription
    /// for an audio-only catalog. Never use a catalog or retired request ID.
    pub(crate) fn joining_fetch_mode(
        &self,
        start: super::JoiningFetch,
    ) -> Option<moq_formats::transport::messages::FetchMode> {
        use moq_formats::transport::messages::FetchMode;
        if self.catalog.has_missing_selection() {
            return None;
        }
        let track = self
            .catalog
            .subscriptions
            .values()
            .min_by_key(|track| (!track.video, track.id.0))?;
        track.alias?;
        let joining_request_id = track.id;
        Some(match start {
            super::JoiningFetch::Relative { start_offset } => FetchMode::RelativeJoining {
                joining_request_id,
                joining_start_offset: start_offset,
            },
            super::JoiningFetch::Absolute { start_group } => FetchMode::AbsoluteJoining {
                joining_request_id,
                joining_start_group: start_group,
            },
        })
    }

    pub(super) fn subscribe_catalog(&mut self, now: Instant) -> MoqProtoResult<()> {
        let response_by =
            now.checked_add(self.catalog.response_timeout)
                .ok_or(MoqProtoError::Protocol(
                    "catalog SUBSCRIBE timeout overflow",
                ))?;
        let auth = self.auth_params();
        let id = self
            .driver
            .moqt_mut()
            .ok_or(MoqProtoError::Protocol("MOQT session unavailable"))?
            .send_subscribe(
                FullTrackName::new(self.namespace.clone(), FullTrackName::CATALOG_TRACK_NAME),
                SubscriberPriority(0),
                GroupOrder::Ascending,
                SubscriptionFilter::LatestObject,
                auth,
            )?;
        self.catalog.request_id = Some(id);
        self.catalog.catalog_response_by = Some(response_by);
        Ok(())
    }

    /// Request an immediate keyframe on all active video subscriptions.
    pub fn request_keyframe(&mut self, now: Instant) -> bool {
        if !self.check_pull_deadlines(now) {
            return false;
        }
        let Some(moqt) = self.driver.moqt_mut() else {
            return false;
        };
        let result = self.catalog.video_requests().try_fold(false, |sent, id| {
            moqt.send_request_update(id, vec![MessageParameter::NewGroupRequest(1)])
                .map(|updated| sent || updated)
        });
        let sent = match result {
            Ok(sent) => sent,
            Err(error) => {
                self.fail_protocol_error(error);
                return false;
            }
        };
        if sent {
            self.drive(now);
        }
        sent
    }

    /// Switch the video rendition and emit its configuration before media starts.
    pub fn select_video_track(&mut self, now: Instant, target_track_name: impl Into<String>) {
        if !self.check_pull_deadlines(now) {
            return;
        }
        let target = target_track_name.into();
        if self.catalog.preferred_video.as_ref() == Some(&target) {
            return;
        }
        self.catalog.preferred_video = Some(target);
        self.catalog.missing_selection_by = None;
        if self.setup_completed && self.ingest.catalog().is_some() {
            self.catalog_updated(now, None);
            self.drive(now);
        }
    }

    pub(super) fn catalog_updated(&mut self, now: Instant, unit_id: Option<TapUnitId>) {
        let Some(cat) = self.ingest.catalog() else {
            return;
        };
        let auth = self.auth_params();
        let video = self.video_subscribe_request_id();
        let reconcile_res = match self.driver.moqt_mut() {
            Some(moqt) => self
                .catalog
                .reconcile(now, &self.mode, &self.namespace, cat, auth, moqt),
            None => Err(MoqProtoError::Protocol("MOQT session unavailable")),
        };
        if let Err(error) = reconcile_res {
            self.fail_protocol_error(error);
            return;
        }
        if video.is_some() && video != self.video_subscribe_request_id() {
            self.pending_events
                .push(MoqClientEngineEvent::VideoTrack { active: false });
        }
        for frame in self.catalog.config_changes(&self.mode, cat, &self.ingest) {
            self.emit_pull_frame(now, frame, unit_id);
        }
        self.cancel_retired_joins();
    }
}

fn classify_msf_track_role(track: &MsfTrack) -> MsfTrackRole {
    if let Some(role) = &track.role {
        return role.clone();
    }
    if let Some(codec) = &track.codec {
        if codec.is_video() {
            return MsfTrackRole::Video;
        }
        if matches!(
            codec,
            WebCodecsCodec::Opus
                | WebCodecsCodec::Mp4a { .. }
                | WebCodecsCodec::Flac
                | WebCodecsCodec::Pcm
        ) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_coverage_keeps_sparse_holes_and_compacts_both_directions() {
        let mut coverage = SpliceCoverage::default();
        let at = |g, o| Location {
            group: GroupId(g),
            object: ObjectId(o),
        };
        for group in [5, 4, 0, 1, 2, 5] {
            coverage.record(at(group, 0)).unwrap();
        }
        coverage.record(at(3, 1)).unwrap();
        assert!(!coverage.contains(at(3, 0)));
        assert!(!coverage.contains(at(2, 1)));
        assert!(coverage.contains(at(3, 1)));
        assert_eq!(coverage.runs.len(), 3);
        coverage.record(at(3, 0)).unwrap();
        assert_eq!(coverage.runs.len(), 2);
        assert!((0..=5).all(|g| coverage.contains(at(g, 0))));
        assert!(!coverage.contains(at(6, 0)));
    }

    #[test]
    fn full_splice_index_keeps_known_objects_and_still_accepts_extensions() {
        let mut coverage = SpliceCoverage::default();
        let at = |g| Location {
            group: GroupId(g),
            object: ObjectId(0),
        };
        for i in 0..SpliceCoverage::MAX_RUNS as u64 {
            coverage.record(at(2 * i)).unwrap();
        }
        let distant = at(2 * SpliceCoverage::MAX_RUNS as u64);
        assert!(coverage.record(distant).is_err());
        assert!(!coverage.contains(distant));
        assert!(coverage.contains(at(0)));
        coverage.record(at(1)).unwrap();
        coverage.record(distant).unwrap();
        assert_eq!(coverage.runs.len(), SpliceCoverage::MAX_RUNS);
    }
}
