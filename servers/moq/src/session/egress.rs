//! Per-connection authorization and cursors over a publication's shared objects.
//! Every SUBSCRIBE/REQUEST_UPDATE fixes its own high-water mark exactly once.
use std::{collections::HashSet, sync::Arc, time::Instant};

use moq_adapter::egress::{
    FillSettings, MoqEgressEvent, MoqStandardTrackKind, PackagedMoqObject, SubscriptionRange,
    SubscriptionSettings,
};
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId, TrackAlias},
    transport::{
        error_codes::{PublishDoneCode, RequestErrorCode},
        messages::{FetchRequest, RequestUpdateMessage, SubscribeRequest, TrackStatusRequest},
        params::{LocationFilter, MessageParameter},
    },
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use observability::VideoProgress;
use server_utils::{
    auth::Grant,
    playback::{Playback, SourceLease},
};
use stream_center::errors::StreamCenterResult;
use yams_diagnostics::{FailureCount, log_failure, reason};

use super::timeline::{Delivery, Selection, Snapshot, Timeline};
use crate::obs::{MoqSessionObs, MoqTrackSnapshot};

pub(super) fn needs_source(filter: LocationFilter) -> bool {
    !matches!(
        filter,
        LocationFilter::AbsoluteRange { .. } | LocationFilter::AbsoluteGroupRange { .. }
    )
}

// Each accepted SUBSCRIBE or PUBLISH owns exactly one outbound alias.
// The awaiting PUBLISH holds only its coordinates until the peer accepts.
pub(super) struct TrackStart {
    pub(super) id: RequestId,
    pub(super) name: FullTrackName,
    pub(super) kind: MoqStandardTrackKind,
    pub(super) alias: TrackAlias,
    pub(super) settings: SubscriptionSettings,
    pub(super) fill: Option<FillSettings>,
    pub(super) snapshot: Snapshot,
}

struct SubscriberTrack {
    request_id: RequestId,
    name: FullTrackName,
    kind: MoqStandardTrackKind,
    settings: SubscriptionSettings,
    range: SubscriptionRange,
    from: u64,
    alias: TrackAlias,
    groups: u64,
    objects: u64,
    bytes: u64,
    encoding_failures: FailureCount,
}

impl SubscriberTrack {
    fn sent(&mut self, obj: &PackagedMoqObject) {
        self.groups += u64::from(obj.object_id.0 == 0);
        self.objects += 1;
        self.bytes += obj.payload.len() as u64;
    }

    fn send(&mut self, moqt: &mut MoqtSessionEngine, serial: u64, obj: &PackagedMoqObject) -> bool {
        if serial < self.from || self.settings.paused || !self.range.includes(obj) {
            return false;
        }
        match moqt.send_subgroup_object(self.alias, obj, self.settings.order) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                if let Some(count) = self.encoding_failures.record() {
                    log_failure!(
                        WARN,
                        "moq.send",
                        &error,
                        reason!("moq.object_encoding"),
                        "unencodable MoQ object dropped",
                        request_id = self.request_id.0,
                        dropped = count
                    );
                }
                return false;
            }
        }
        self.sent(obj);
        true
    }

    fn fill(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        fill: Option<FillSettings>,
        snapshot: Snapshot,
    ) {
        if let (Some(fill), Some(history)) = (fill, snapshot.history)
            && moqt.fulfill_fill(id, fill.order, &history)
        {
            for object in history.objects() {
                self.sent(object);
            }
        }
    }
}

pub(super) struct Egress {
    pub(super) grant: Grant,
    pub(super) timeline: Timeline,
    source: Option<Arc<SourceLease>>,
    video_progress: VideoProgress,
    tracks: Vec<SubscriberTrack>,
    claimed: HashSet<MoqStandardTrackKind>,
    end: Option<PublishDoneCode>,
    keyframe_failures: FailureCount,
}

impl Egress {
    pub(super) fn new(timeline: Timeline, grant: Grant) -> Self {
        Self {
            timeline,
            grant,
            source: None,
            video_progress: VideoProgress::default(),
            tracks: Vec::new(),
            claimed: HashSet::new(),
            end: None,
            keyframe_failures: FailureCount::default(),
        }
    }

    pub(super) const fn is_ended(&self) -> bool {
        self.end.is_some()
    }

    pub(super) fn finish(&mut self, moqt: &mut MoqtSessionEngine, code: PublishDoneCode) {
        if self.end.is_none() {
            self.source = None;
        } else if self.tracks.is_empty() {
            return;
        }
        self.end = Some(code);
        self.finish_ready(moqt, code);
    }

    fn finish_ready(&mut self, moqt: &mut MoqtSessionEngine, code: PublishDoneCode) {
        self.tracks.retain(|track| {
            // §§9.5, 9.9. Reply to updates already received before sending
            // the final PUBLISH_DONE on that stream. Other aliases can close
            // immediately. Expiry or an error must never wait for a grant.
            if code == PublishDoneCode::TrackEnded && moqt.has_pending_update(track.request_id) {
                return true;
            }
            moqt.finish_subscription(track.request_id, code);
            false
        });
    }

    pub(super) fn has_unclaimed_media(&self) -> bool {
        self.end == Some(PublishDoneCode::TrackEnded)
            && [MoqStandardTrackKind::Video, MoqStandardTrackKind::Audio]
                .into_iter()
                .any(|kind| !self.claimed.contains(&kind) && self.timeline.largest(kind).is_some())
    }

    pub(super) fn retained_source(&self) -> Option<&Arc<SourceLease>> {
        self.source.as_ref()
    }

    // A session first bound by FETCH can only retain this exact generation.
    pub(super) fn live_source(
        &self,
        playback: &Playback,
    ) -> StreamCenterResult<Option<Arc<SourceLease>>> {
        if !self.is_ended() && self.source.is_none() && !self.has_live_alias() {
            return Ok(playback.retain(self.timeline.publication())?.map(Arc::new));
        }
        Ok(self.source.clone())
    }

    pub(super) fn attach_source(&mut self, source: Option<Arc<SourceLease>>) {
        if !self.is_ended() && self.source.is_none() && self.has_live_alias() {
            self.source = source;
        }
    }

    fn has_live_alias(&self) -> bool {
        self.tracks
            .iter()
            .any(|track| needs_source(track.settings.filter))
    }

    pub(super) fn settings(&self, id: RequestId) -> Option<(&FullTrackName, SubscriptionSettings)> {
        self.tracks
            .iter()
            .find(|t| t.request_id == id)
            .map(|t| (&t.name, t.settings))
    }

    pub(super) fn subscribe(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        request: SubscribeRequest,
        kind: MoqStandardTrackKind,
    ) -> Result<bool, RequestErrorCode> {
        let settings = SubscriptionSettings::new(&request);
        let fill = settings.fill(request.fill_parameters());
        let snapshot = self.timeline.snapshot(
            kind,
            fill.map_or(Selection::Status, |f| Selection::Fill(f.filter)),
        )?;
        let id = request.request_id;
        let largest = snapshot.largest;
        let Some(alias) = moqt.accept_subscribe(
            id,
            &request.track,
            largest,
            kind.track_properties(request.include_properties()),
        ) else {
            return Ok(false);
        };
        self.start(
            moqt,
            TrackStart {
                id,
                name: request.track,
                kind,
                alias,
                settings,
                fill,
                snapshot,
            },
        );
        if !self.is_ended() {
            self.maybe_keyframe(kind, largest, &request.parameters);
        }
        Ok(true)
    }

    pub(super) fn start(&mut self, moqt: &mut MoqtSessionEngine, start: TrackStart) {
        let TrackStart {
            id,
            name,
            kind,
            alias,
            settings,
            fill,
            snapshot,
        } = start;
        let mut track = SubscriberTrack {
            request_id: id,
            name,
            kind,
            settings,
            range: SubscriptionRange::new(settings.filter, snapshot.largest),
            from: snapshot.next,
            alias,
            groups: 0,
            objects: 0,
            bytes: 0,
            encoding_failures: FailureCount::default(),
        };
        track.fill(moqt, id, fill, snapshot);
        if track.objects > 0 {
            self.claimed.insert(kind);
        }
        self.tracks.push(track);
        if let Some(code) = self.end {
            // A subscriber may have pipelined updates before SUBSCRIBE_OK.
            self.finish_ready(moqt, code);
        }
    }

    pub(super) fn update(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        update: RequestUpdateMessage,
    ) -> Result<bool, RequestErrorCode> {
        let track = self
            .tracks
            .iter_mut()
            .find(|t| t.request_id == id)
            .ok_or(RequestErrorCode::DoesNotExist)?;
        let kind = track.kind;
        let settings = track.settings.updated(&update);
        let fill = settings.fill(update.fill_parameters());
        let snapshot = self.timeline.snapshot(
            kind,
            fill.map_or(Selection::Status, |f| Selection::Fill(f.filter)),
        )?;
        let largest = snapshot.largest;
        if update
            .parameters
            .iter()
            .any(|p| matches!(p, MessageParameter::LocationFilter(_)))
        {
            let range = SubscriptionRange::new(settings.filter, largest);
            if !range.is_subset_of(&track.range) {
                return Err(RequestErrorCode::Unauthorized);
            }
            track.range = range;
        }
        // Resuming cannot leak objects produced while paused. A fresh fill
        // uses the update's ID and exactly this same point in the timeline.
        if track.settings.paused || fill.is_some() {
            track.from = snapshot.next;
        }
        track.settings = settings;
        moqt.accept_update(id, update.request_id, largest);
        track.fill(moqt, update.request_id, fill, snapshot);
        if track.objects > 0 {
            self.claimed.insert(kind);
        }
        if !self.has_live_alias() {
            self.source = None;
        }
        if let Some(code) = self.end {
            self.finish_ready(moqt, code);
        } else {
            self.maybe_keyframe(kind, largest, &update.parameters);
        }
        Ok(true)
    }

    pub(super) fn fetch(
        &self,
        moqt: &mut MoqtSessionEngine,
        request: &FetchRequest,
        kind: MoqStandardTrackKind,
    ) -> Result<bool, RequestErrorCode> {
        let filter = request.filter();
        let snapshot = self.timeline.snapshot(kind, Selection::Fetch(filter))?;
        let largest = snapshot
            .largest
            .filter(|last| SubscriptionRange::new(filter, None).permits(*last, *last));
        let history = snapshot.history.ok_or(RequestErrorCode::InvalidRange)?;
        Ok(moqt.fulfill_fetch(
            request.request_id,
            request.group_order(),
            largest,
            kind.track_properties(request.include_properties()),
            &history,
        ))
    }

    pub(super) fn status(
        &self,
        moqt: &mut MoqtSessionEngine,
        request: &TrackStatusRequest,
        kind: MoqStandardTrackKind,
    ) -> Result<bool, RequestErrorCode> {
        let snapshot = self.timeline.snapshot(kind, Selection::Status)?;
        moqt.accept_track_status(
            request.request_id,
            snapshot.largest,
            kind.track_properties(request.include_properties()),
        );
        Ok(true)
    }

    pub(super) fn is_subscribed(&self, id: RequestId) -> bool {
        self.settings(id).is_some()
    }

    pub(super) fn cancel(&mut self, request_id: RequestId) {
        self.tracks.retain(|t| t.request_id != request_id);
        if !self.has_live_alias() {
            self.source = None;
        }
    }

    fn maybe_keyframe(
        &mut self,
        kind: MoqStandardTrackKind,
        largest: Option<Location>,
        parameters: &[MessageParameter],
    ) {
        if kind != MoqStandardTrackKind::Video
            || !parameters.iter().any(|p| {
                matches!(p, MessageParameter::NewGroupRequest(value)
                if *value == 0 || largest.is_none_or(|l| *value > l.group.0))
            })
        {
            return;
        }
        if let Err(error) = self.timeline.request_keyframe()
            && let Some(count) = self.keyframe_failures.record()
        {
            log_failure!(
                DEBUG,
                "moq.keyframe",
                &error,
                error.reason(),
                "MoQ keyframe request was not delivered",
                count = count,
                subscription_id = tracing::field::display(self.timeline.id())
            );
        }
    }

    pub(super) fn dispatch_pending(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        obs: Option<&MoqSessionObs>,
    ) {
        if self.is_ended() {
            return;
        }
        if self.grant.is_expired() {
            self.finish(moqt, PublishDoneCode::ExpiredAuthToken);
            return;
        }
        let batch = self.timeline.batch();
        for event in batch.events {
            match &event.content {
                Delivery::Withdrawn {
                    kind,
                    withdraw_catalog,
                } => {
                    self.tracks.retain(|track| {
                        let retire = event.serial >= track.from
                            && (track.kind == *kind
                                || (*withdraw_catalog
                                    && track.kind == MoqStandardTrackKind::Catalog));
                        if retire {
                            moqt.finish_subscription(
                                track.request_id,
                                PublishDoneCode::MalformedTrack,
                            );
                        }
                        !retire
                    });
                    if !self.has_live_alias() {
                        self.source = None;
                    }
                }
                Delivery::Media(MoqEgressEvent::GroupEnded { track, group_id }) => {
                    // A different reader may still be sending this group on
                    // an alias for the same full name (or an older generation).
                    for sub in &self.tracks {
                        if sub.kind == *track {
                            moqt.finish_subgroup(sub.alias, *group_id);
                        }
                    }
                }
                Delivery::Media(MoqEgressEvent::Object(obj)) => {
                    let mut bytes = 0;
                    for sub in &mut self.tracks {
                        if sub.kind == obj.track && sub.send(moqt, event.serial, obj) {
                            self.claimed.insert(obj.track);
                            bytes += obj.payload.len();
                        }
                    }
                    if bytes > 0
                        && let Some(obs) = obs
                    {
                        let video = (obj.track == MoqStandardTrackKind::Video)
                            .then_some(event.video)
                            .flatten();
                        obs.on_media_sent(
                            Instant::now(),
                            bytes,
                            event.ingested_at,
                            video,
                            &mut self.video_progress,
                        );
                    }
                }
            }
        }
        if let Some(code) = batch.end {
            self.finish(moqt, code);
        }
    }

    pub(super) fn snapshots(&self) -> impl Iterator<Item = MoqTrackSnapshot> + '_ {
        self.tracks.iter().map(|sub| MoqTrackSnapshot {
            name: sub.kind.track_name().to_owned(),
            direction: "outbound".to_owned(),
            alias: sub.alias.0,
            codec: None,
            groups_total: sub.groups,
            objects_total: sub.objects,
            bytes_total: sub.bytes,
        })
    }
}
