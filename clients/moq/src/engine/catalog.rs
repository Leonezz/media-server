//! Full Track Names own subscription state. A reused alias or bare name is
//! insufficient to authorize data from a withdrawn request.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use client_utils::tap::{TapUnitId, WireTap};
use codec_common::video::VideoCodecCommon;
use media_core::{MediaFrame, StreamMetadata};
use moq_adapter::{
    egress::{MoqStandardTrackKind as Kind, SubscriptionRange},
    ingest::MoqIngestEngine,
};
use moq_formats::{
    msf::{MsfCatalog, MsfTrackRole},
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, RequestId, SubscriberPriority, TrackAlias,
        TrackNamespace,
    },
    transport::{
        error_codes::PublishDoneCode,
        kvp::RawKeyValuePair,
        params::{GroupOrder, LocationFilter, MessageParameter},
    },
};
use moq_proto::{
    errors::{MoqProtoError, MoqProtoResult},
    moqt_engine::MoqtSessionEngine,
};

use super::{MoqClientEngine, MoqClientEngineEvent, MoqSessionMode, fetch::fill_parameter};

enum Admission {
    Pending(Instant),
    Active {
        alias: TrackAlias,
        range: SubscriptionRange,
        dynamic_groups: bool,
        // Transport has drained, but media may still be waiting for the catalog.
        deferred_end: Option<u64>,
    },
    Ended,
}

/// Only delivered objects cover the live path. The same Object ID often
/// appears in thousands of consecutive groups, even for audio-only Fills.
/// Store exact inclusive group runs per Object ID so holes remain visible
/// and either arrival direction can extend an existing run.
#[derive(Default)]
struct FillCoverage {
    runs: BTreeMap<(ObjectId, GroupId), GroupId>,
}

impl FillCoverage {
    // Bound sparse metadata independently of the pending payload queue.
    // One subscription gets at most one concurrent Fill's share of bytes.
    const MAX_RUNS: usize = super::MAX_PENDING_ACCEPT_BYTES
        / super::MAX_PENDING_FILLS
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
        // object when a delayed live stream arrives after Fill FIN.
        if start == group && self.runs.len() >= Self::MAX_RUNS {
            return Err("Fill coverage limit exceeded");
        }
        self.runs.insert((object, start), end);
        Ok(())
    }
}

struct SelectedTrack {
    id: RequestId,
    kind: Kind,
    filter: LocationFilter,
    requested_order: Option<GroupOrder>,
    admission: Admission,
    largest_group: Option<GroupId>,
    group_update: Option<(RequestId, Instant)>,
    boundary: Option<GroupId>,
    interrupted: bool,
    recent_live: BTreeSet<Location>,
    filled: FillCoverage,
}

impl SelectedTrack {
    fn follows(&self, next: GroupId, previous: GroupId) -> bool {
        match self.requested_order.unwrap_or_default() {
            GroupOrder::Descending => next < previous,
            GroupOrder::Ascending => next > previous,
        }
    }

    fn interrupt(&mut self, group: Option<GroupId>) -> bool {
        if let Some(group) = group {
            if self.boundary.is_some_and(|last| self.follows(last, group)) {
                return false;
            }
            self.boundary = Some(group);
        }
        self.interrupted = true;
        self.kind == Kind::Video
    }

    fn observe_largest(&mut self, location: Location) {
        self.largest_group = self.largest_group.max(Some(location.group));
    }

    fn active(&self) -> Option<TrackAlias> {
        match self.admission {
            Admission::Active { alias, .. } => Some(alias),
            _ => None,
        }
    }
}

pub(super) struct CatalogSelection {
    response_timeout: Duration,
    catalog: FullTrackName,
    missing_selection_by: Option<Instant>,
    preferred_video: Option<String>,
    catalog_source: Option<TapUnitId>,
    subscriptions: HashMap<FullTrackName, SelectedTrack>,
    emitted: HashMap<FullTrackName, Arc<MediaFrame>>,
    complete: bool,
}

impl CatalogSelection {
    pub(super) fn new(response_timeout: Duration, namespace: TrackNamespace) -> Self {
        Self {
            response_timeout,
            catalog: FullTrackName::new(namespace, FullTrackName::CATALOG_TRACK_NAME),
            missing_selection_by: None,
            preferred_video: None,
            catalog_source: None,
            subscriptions: HashMap::new(),
            emitted: HashMap::new(),
            complete: false,
        }
    }

    pub(super) fn is_catalog(&self, name: &FullTrackName) -> bool {
        name == &self.catalog
    }

    pub(super) fn awaiting_catalog_accept(&self) -> bool {
        self.subscriptions
            .get(&self.catalog)
            .is_some_and(|s| matches!(s.admission, Admission::Pending(_)))
    }

    pub(super) fn awaiting_accept(&self) -> bool {
        self.subscriptions
            .values()
            .any(|s| matches!(s.admission, Admission::Pending(_)))
    }

    pub(super) fn has_missing_selection(&self) -> bool {
        self.missing_selection_by.is_some()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.subscriptions
            .values()
            .filter_map(|s| match s.admission {
                Admission::Pending(deadline) => Some(deadline),
                Admission::Active { .. } => s.group_update.map(|(_, deadline)| deadline),
                Admission::Ended => None,
            })
            .chain(self.missing_selection_by)
            .min()
    }

    pub(super) fn contains(&self, name: &FullTrackName, id: RequestId) -> bool {
        self.subscriptions
            .get(name)
            .is_some_and(|s| s.id == id && !matches!(s.admission, Admission::Ended))
    }

    pub(super) fn active(
        &self,
        name: &FullTrackName,
    ) -> Option<(RequestId, TrackAlias, GroupOrder)> {
        let s = self.subscriptions.get(name)?;
        Some((s.id, s.active()?, s.requested_order.unwrap_or_default()))
    }

    pub(super) fn rejected(&mut self, id: RequestId) -> bool {
        let count = self.subscriptions.len();
        self.subscriptions
            .retain(|_, s| s.id != id && !s.group_update.is_some_and(|(update, _)| update == id));
        self.subscriptions.len() != count
    }

    pub(super) fn finished(&self) -> bool {
        if self.has_missing_selection() {
            return false;
        }
        let mut has_media = false;
        for track in self
            .subscriptions
            .values()
            .filter(|s| s.kind != Kind::Catalog)
        {
            has_media = true;
            if !matches!(track.admission, Admission::Ended) {
                return false;
            }
        }
        has_media
            || self.complete
            || self
                .subscriptions
                .get(&self.catalog)
                .is_some_and(|s| matches!(s.admission, Admission::Ended))
    }

    fn end(&mut self, id: RequestId) -> Option<Kind> {
        let s = self.subscriptions.values_mut().find(|s| s.id == id)?;
        s.admission = Admission::Ended;
        s.group_update = None;
        Some(s.kind)
    }

    pub(super) fn video_requests(&self) -> impl Iterator<Item = RequestId> + '_ {
        self.subscriptions.values().filter_map(|s| {
            (s.kind == Kind::Video && !matches!(s.admission, Admission::Ended)).then_some(s.id)
        })
    }

    pub(super) fn live_range(
        &self,
        name: &FullTrackName,
        id: RequestId,
        alias: TrackAlias,
        location: Location,
    ) -> Option<SubscriptionRange> {
        let subscription = self.subscriptions.get(name)?;
        let Admission::Active {
            alias: expected,
            range,
            ..
        } = subscription.admission
        else {
            return None;
        };
        (subscription.id == id && alias == expected && range.permits(location, location))
            .then_some(range)
    }

    pub(super) fn track_for(&self, id: RequestId) -> Option<&FullTrackName> {
        self.subscriptions
            .iter()
            .find_map(|(name, sub)| (sub.id == id).then_some(name))
    }

    pub(super) fn seen(&self, name: &FullTrackName, location: Location) -> bool {
        self.subscriptions
            .get(name)
            .is_some_and(|s| s.recent_live.contains(&location) || s.filled.contains(location))
    }

    pub(super) fn observe_location(&mut self, name: &FullTrackName, location: Location) {
        if let Some(track) = self.subscriptions.get_mut(name) {
            track.observe_largest(location);
        }
    }

    pub(super) fn observe_publish_state(&mut self, id: RequestId, location: Location) {
        if let Some(track) = self
            .subscriptions
            .values_mut()
            .find(|track| track.id == id && track.active().is_some())
        {
            track.observe_largest(location);
        }
    }

    pub(super) fn mark_live(&mut self, name: &FullTrackName, location: Location) {
        if let Some(track) = self.subscriptions.get_mut(name) {
            track.observe_largest(location);
            // Continuous live delivery keeps a sliding duplicate window. Fill
            // overlap has its own exact index for the life of this request.
            track.recent_live.insert(location);
            if track.recent_live.len() > super::MAX_PENDING_ACCEPT_EVENTS {
                if track.requested_order == Some(GroupOrder::Descending) {
                    track.recent_live.pop_last();
                } else {
                    track.recent_live.pop_first();
                }
            }
        }
    }

    pub(super) fn interrupt_object(&mut self, name: &FullTrackName, group: GroupId) -> bool {
        self.subscriptions
            .get_mut(name)
            .is_some_and(|s| s.interrupt(Some(group)))
    }

    pub(super) fn interrupt(
        &mut self,
        subgroup: Option<&(FullTrackName, TrackAlias, GroupId, RequestId)>,
    ) -> Option<bool> {
        if let Some((name, alias, group, id)) = subgroup {
            let track = self.subscriptions.get_mut(name)?;
            return (track.id == *id && track.active() == Some(*alias))
                .then(|| track.interrupt(Some(*group)));
        }
        let mut video = false;
        for track in self
            .subscriptions
            .values_mut()
            .filter(|s| s.kind != Kind::Catalog && s.active().is_some())
        {
            video |= track.interrupt(None);
        }
        Some(video)
    }

    pub(super) fn interrupted(&self) -> bool {
        self.subscriptions.values().any(|s| s.interrupted)
    }

    pub(super) fn observe_media(
        &mut self,
        name: &FullTrackName,
        group: GroupId,
        frame: &MediaFrame,
    ) {
        if let Some(track) = self.subscriptions.get_mut(name)
            && (frame.is_video_key_frame() || matches!(frame, MediaFrame::Audio { .. }))
            && track.boundary.is_none_or(|last| track.follows(group, last))
        {
            track.boundary = Some(group);
            track.interrupted = false;
        }
    }

    pub(super) fn cancel(&mut self, moqt: &mut MoqtSessionEngine) {
        self.missing_selection_by = None;
        for (_, track) in self.subscriptions.drain() {
            if !matches!(track.admission, Admission::Ended) {
                moqt.cancel_request(track.id);
            }
        }
    }

    pub(super) fn selected(&self, mode: &MoqSessionMode, name: &FullTrackName) -> bool {
        match mode {
            MoqSessionMode::PullFetch { track_name, .. } => {
                name.namespace == self.catalog.namespace
                    && name.name.as_ref() == track_name.as_bytes()
            }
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
            let name = track.full_track_name(&self.catalog.namespace);
            if !self.selected(mode, &name) {
                continue;
            }
            let Some(config) = ingest.track_config(&name) else {
                continue;
            };
            let changed = !self
                .emitted
                .get(&name)
                .is_some_and(|previous| Arc::ptr_eq(previous, config));
            active.insert(name, config.clone());
            let rate = track
                .avg_bitrate
                .or(track.bitrate)
                .map(|b| b as f64 / 1000.0);
            match config.as_ref() {
                MediaFrame::VideoConfig { config, .. } => {
                    meta.video_codec = Some(VideoCodecCommon::from(config.as_ref()));
                    meta.width = track.width;
                    meta.height = track.height;
                    meta.frame_rate = track.framerate;
                    meta.video_data_rate = rate;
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
                    meta.audio_data_rate = rate;
                }
                _ => continue,
            }
            if changed {
                cfg_frames.push(config.as_ref().clone());
            }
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
    pub(super) fn commit_fill_object(&mut self, name: &FullTrackName, location: Location) -> bool {
        let Some(track) = self.catalog.subscriptions.get_mut(name) else {
            return false;
        };
        if let Err(reason) = track.filled.record(location) {
            self.cancel_pull_requests();
            self.fail_protocol(reason);
            return false;
        }
        track.observe_largest(location);
        track.recent_live.remove(&location);
        self.fetches.discard_live_copy(track.id, location);
        true
    }

    fn subscribe_track(
        &mut self,
        now: Instant,
        name: FullTrackName,
        kind: Kind,
    ) -> MoqProtoResult<()> {
        let (priority, filter, fill, order) = if kind == Kind::Catalog {
            (
                SubscriberPriority(0),
                LocationFilter::NextObject,
                (!self.mode.pins_catalog()).then_some(LocationFilter::RelativeStart { groups: 1 }),
                Some(GroupOrder::Ascending),
            )
        } else if let MoqSessionMode::PullSubscribe {
            filter,
            fill,
            group_order,
            ..
        } = self.mode
        {
            (
                SubscriberPriority(kind.default_publisher_priority().0),
                filter,
                fill,
                group_order,
            )
        } else {
            return Err(MoqProtoError::Protocol(
                "media subscription outside pull session",
            ));
        };
        let deadline = now
            .checked_add(self.catalog.response_timeout)
            .ok_or(MoqProtoError::TimeoutOverflow("SUBSCRIBE response"))?;
        let mut params = self.auth_params_for(&name);
        if self.mode.pins_catalog() {
            // No live catalog is needed. FETCH owns the decoder and its properties.
            params.push(MessageParameter::Paused(true));
            params.push(MessageParameter::IncludeProperties(false));
        } else if let Some(filter) = fill {
            self.fetches.check_capacity()?;
            params.push(fill_parameter(filter, None));
        }
        let id = self
            .driver
            .moqt_mut()
            .ok_or(MoqProtoError::Protocol("MOQT session unavailable"))?
            .send_subscribe(name.clone(), priority, order, filter, params)?;
        if let Some(fill) = fill {
            self.fetches.open_fill(id, id, name.clone(), fill, deadline);
        }
        self.catalog.subscriptions.insert(
            name,
            SelectedTrack {
                id,
                kind,
                filter,
                requested_order: order,
                admission: Admission::Pending(deadline),
                largest_group: None,
                group_update: None,
                boundary: None,
                interrupted: false,
                recent_live: BTreeSet::new(),
                filled: FillCoverage::default(),
            },
        );
        Ok(())
    }

    pub(super) fn subscribe_catalog(&mut self, now: Instant) -> MoqProtoResult<()> {
        self.subscribe_track(now, self.catalog.catalog.clone(), Kind::Catalog)
    }

    pub(super) fn accept_subscription(
        &mut self,
        now: Instant,
        track: FullTrackName,
        id: RequestId,
        alias: TrackAlias,
        largest: Option<Location>,
        properties: &[RawKeyValuePair],
    ) {
        if !self.catalog.contains(&track, id) {
            return;
        }
        let Some(summary) = self.apply_track_properties(now, &track, id, properties) else {
            return;
        };
        let Some(selected) = self.catalog.subscriptions.get_mut(&track) else {
            return;
        };
        selected.admission = Admission::Active {
            alias,
            range: SubscriptionRange::new(selected.filter, largest),
            dynamic_groups: summary.dynamic_groups,
            deferred_end: None,
        };
        selected
            .requested_order
            .get_or_insert(summary.default_group_order);
        selected.largest_group = largest.map(|loc| loc.group);
        if selected.kind == Kind::Video {
            self.pending_events
                .push(MoqClientEngineEvent::VideoTrack { active: true });
        }
        if self.mode.pins_catalog() {
            self.fetch_catalog_ready(now);
        } else {
            self.accept_fill(now, id, id, largest);
            self.release_live(now, id, &track);
        }
    }

    pub(super) fn on_publish_done(
        &mut self,
        now: Instant,
        request_id: RequestId,
        status_code: PublishDoneCode,
        stream_count: u64,
    ) {
        if status_code == PublishDoneCode::TrackEnded {
            self.end_fills(now, request_id);
            // A confirmed Fill or a live object received before PUBLISH_DONE
            // still belongs to this track while the catalog is being repaired.
            if self.catalog_blocked()
                && (self.fetches.has_held(request_id) || self.fetches.has_fill(request_id))
                && let Some(track) = self
                    .catalog
                    .subscriptions
                    .values_mut()
                    .find(|track| track.id == request_id && track.kind != Kind::Catalog)
                && let Admission::Active { deferred_end, .. } = &mut track.admission
            {
                track.group_update = None;
                *deferred_end = Some(stream_count);
                return;
            }
        }
        self.finish_subscription(request_id, status_code, stream_count);
    }

    fn finish_subscription(
        &mut self,
        request_id: RequestId,
        status_code: PublishDoneCode,
        stream_count: u64,
    ) {
        let Some(kind) = self.catalog.end(request_id) else {
            return;
        };
        if status_code == PublishDoneCode::TrackEnded && self.fetches.order.has_pending(request_id)
        {
            self.fail_protocol("MSF object stream gap at PUBLISH_DONE");
        }
        self.fetches.retire(request_id);
        if status_code != PublishDoneCode::TrackEnded {
            self.protocol_failure
                .get_or_insert("subscription ended with an error");
        }
        if kind == Kind::Video {
            self.pending_events
                .push(MoqClientEngineEvent::VideoTrack { active: false });
        }
        self.pending_events.push(MoqClientEngineEvent::PublishDone {
            request_id,
            status_code,
            stream_count,
        });
    }

    pub(super) fn accept_subscription_update(
        &mut self,
        now: Instant,
        id: RequestId,
        update_id: RequestId,
        largest: Option<Location>,
    ) {
        let Some(track) = self
            .catalog
            .subscriptions
            .values_mut()
            .find(|s| s.id == id && s.active().is_some())
        else {
            return;
        };
        if let Some(location) = largest {
            track.observe_largest(location);
        }
        if track
            .group_update
            .is_some_and(|(pending, _)| pending == update_id)
        {
            track.group_update = None;
        }
        self.accept_fill(now, id, update_id, largest);
    }

    /// NEW_GROUP_REQUEST carries the largest known Group ID plus one. A
    /// publisher that omitted DYNAMIC_GROUPS has not offered this facility.
    pub fn request_keyframe(&mut self, now: Instant) -> bool {
        if !self.check_pull_deadlines(now) {
            return false;
        }
        let Some((name, s)) = self.catalog.subscriptions.iter().find(|(_, s)| {
            s.kind == Kind::Video
                && s.group_update.is_none()
                && matches!(
                    s.admission,
                    Admission::Active {
                        dynamic_groups: true,
                        deferred_end: None,
                        ..
                    }
                )
        }) else {
            return false;
        };
        let id = s.id;
        let name = name.clone();
        let next = match s.largest_group {
            None => 0,
            Some(group) => {
                let Some(next) = group.0.checked_add(1) else {
                    return false;
                };
                next
            }
        };
        let Some(deadline) = now.checked_add(self.catalog.response_timeout) else {
            self.fail_protocol_error(MoqProtoError::TimeoutOverflow("REQUEST_UPDATE"));
            return false;
        };
        let mut params = self.auth_params_for(&name);
        params.push(MessageParameter::NewGroupRequest(next));
        let Some(moqt) = self.driver.moqt_mut() else {
            return false;
        };
        match moqt.send_request_update(id, params) {
            Ok(Some(update_id)) => {
                if let Some(track) = self.catalog.subscriptions.get_mut(&name) {
                    track.group_update = Some((update_id, deadline));
                }
                self.drive(now);
                true
            }
            Ok(None) => false,
            Err(error) => {
                self.fail_protocol_error(error);
                false
            }
        }
    }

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

    fn reconcile_subscriptions(&mut self, now: Instant) -> MoqProtoResult<()> {
        let MoqSessionMode::PullSubscribe {
            want_video,
            want_audio,
            ..
        } = self.mode
        else {
            return Ok(());
        };
        let Some(cat) = self.ingest.catalog() else {
            return Ok(());
        };
        let mut desired = Vec::new();
        let mut has_video = false;
        for track in &cat.tracks {
            let kind = match track.media_role() {
                Some(MsfTrackRole::Video)
                    if want_video
                        && !has_video
                        && self
                            .catalog
                            .preferred_video
                            .as_ref()
                            .is_none_or(|target| target == &track.name) =>
                {
                    has_video = true;
                    Kind::Video
                }
                Some(MsfTrackRole::Audio) if want_audio => Kind::Audio,
                _ => continue,
            };
            desired.push((track.full_track_name(&self.namespace), kind));
        }
        self.catalog.complete = cat.is_complete == Some(true) && cat.tracks.is_empty();
        let missing = !self.catalog.complete
            && (((want_video || want_audio) && desired.is_empty())
                || (want_video && self.catalog.preferred_video.is_some() && !has_video));
        if !missing {
            self.catalog.missing_selection_by = None;
        } else if self.catalog.missing_selection_by.is_none() {
            self.catalog.missing_selection_by = Some(
                now.checked_add(self.catalog.response_timeout)
                    .ok_or(MoqProtoError::TimeoutOverflow("SUBSCRIBE selection"))?,
            );
        }
        let moqt = self
            .driver
            .moqt_mut()
            .ok_or(MoqProtoError::Protocol("MOQT session unavailable"))?;
        self.catalog.subscriptions.retain(|name, sub| {
            let keep = sub.kind == Kind::Catalog
                || desired.iter().any(|(n, k)| n == name && *k == sub.kind);
            if !keep {
                moqt.cancel_request(sub.id);
                self.fetches.retire(sub.id);
            }
            keep
        });
        for (name, kind) in desired {
            if !self.catalog.subscriptions.contains_key(&name) {
                self.subscribe_track(now, name, kind)?;
            }
        }
        Ok(())
    }

    pub(super) fn emit_config_changes(&mut self, now: Instant, unit_id: Option<TapUnitId>) {
        if self.catalog_blocked() {
            return;
        }
        if let Some(cat) = self.ingest.catalog() {
            for frame in self.catalog.config_changes(&self.mode, cat, &self.ingest) {
                self.emit_pull_frame(now, frame, unit_id);
            }
        }
    }

    /// Media admission and delivery share a single catalog barrier. A history
    /// read of the catalog itself must retain its exact requested range.
    pub(super) fn catalog_blocked(&self) -> bool {
        self.mode.uses_live_catalog()
            && (self.ingest.catalog_gap().is_some()
                || self.fetches.catalog_recovery.is_some()
                || self.fetches.catalog_pending(&self.catalog.catalog))
    }

    /// Called once already received events and held catalog objects have run.
    /// The original subscription remains authoritative for live data, and
    /// one absolute deadline covers the repair response and its entire Fill.
    pub(super) fn settle_catalog_recovery(&mut self, now: Instant) -> bool {
        if !self.mode.uses_live_catalog() || self.fetches.catalog_pending(&self.catalog.catalog) {
            return false;
        }
        if self.ingest.catalog_gap().is_none() {
            if self.fetches.catalog_recovery.take().is_none() {
                return false;
            }
            self.catalog_updated(now, None);
            return true;
        }
        let error = if self.fetches.catalog_recovery.is_some() {
            MoqProtoError::Protocol("MSF catalog still incomplete after recovery")
        } else {
            let track = self.catalog.catalog.clone();
            match self.enqueue_fill(
                now,
                &track,
                LocationFilter::RelativeStart { groups: 1 },
                None,
            ) {
                Ok(Some(id)) => {
                    self.fetches.catalog_recovery = Some(id);
                    return true;
                }
                Ok(None) => MoqProtoError::Protocol("MSF catalog recovery unavailable"),
                Err(error) => error,
            }
        };
        self.cancel_pull_requests();
        self.fail_protocol_error(error);
        true
    }

    /// Called on each committed revision, including intermediate Fill
    /// records. Never carry a sample across a decoder replacement.
    pub(super) fn reconcile_object_streams(&mut self) {
        let mut gaps = Vec::new();
        for (name, track) in &self.catalog.subscriptions {
            if track.kind != Kind::Catalog
                && !self.ingest.continues_object_streams(name)
                && let Some(position) = self.fetches.order.retire(track.id)
            {
                gaps.push((name.clone(), position));
            }
        }
        for (name, position) in gaps {
            self.reject_gap(&name, position);
        }
    }

    pub(super) fn catalog_updated(&mut self, now: Instant, unit_id: Option<TapUnitId>) {
        if unit_id.is_some() {
            self.catalog.catalog_source = unit_id;
        }
        if self.catalog_blocked() {
            return;
        }
        let video = self.video_subscribe_request_id();
        if let Err(error) = self.reconcile_subscriptions(now) {
            self.fail_protocol_error(error);
            return;
        }
        if video.is_some() && video != self.video_subscribe_request_id() {
            self.pending_events
                .push(MoqClientEngineEvent::VideoTrack { active: false });
        }
        self.emit_config_changes(now, self.catalog.catalog_source);
        self.fetch_catalog_ready(now);
        // Reconciliation retired removed tracks before any held object is
        // decoded. Streams still waiting for their own Fill stay queued.
        if matches!(self.mode, MoqSessionMode::PullSubscribe { .. }) {
            let held: Vec<_> = self
                .catalog
                .subscriptions
                .iter()
                .filter_map(|(name, track)| {
                    let Admission::Active { deferred_end, .. } = track.admission else {
                        return None;
                    };
                    (track.kind != Kind::Catalog
                        && (deferred_end.is_some() || self.fetches.has_held(track.id)))
                    .then(|| (track.id, name.clone(), deferred_end))
                })
                .collect();
            for (id, name, end) in held {
                if self.protocol_failure.is_some() {
                    break;
                }
                self.release_live(now, id, &name);
                if let Some(stream_count) = end {
                    self.finish_subscription(id, PublishDoneCode::TrackEnded, stream_count);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_coverage_keeps_sparse_holes_and_compacts_both_directions() {
        let mut coverage = FillCoverage::default();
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
    fn full_fill_index_keeps_known_objects_and_still_accepts_extensions() {
        let mut coverage = FillCoverage::default();
        let at = |g| Location {
            group: GroupId(g),
            object: ObjectId(0),
        };
        for i in 0..FillCoverage::MAX_RUNS as u64 {
            coverage.record(at(2 * i)).unwrap();
        }
        let distant = at(2 * FillCoverage::MAX_RUNS as u64);
        assert!(coverage.record(distant).is_err());
        assert!(!coverage.contains(distant));
        assert!(coverage.contains(at(0)));
        coverage.record(at(1)).unwrap();
        coverage.record(distant).unwrap();
        assert_eq!(coverage.runs.len(), FillCoverage::MAX_RUNS);
    }
}
