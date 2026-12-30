//! One publication owns the depackager and the set of announced or requested tracks.

use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

use moq_adapter::{
    egress::MoqStandardTrackKind,
    errors::MoqAdapterError,
    ingest::{
        DEFAULT_MAX_EXPECTED_TRACKS, MoqIngestEngine, MoqIngestItem, MoqIngestObject,
        ObjectStreamOrder,
    },
};
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::{LocProperty, decode_track_properties},
    primitives::{
        FullTrackName, GroupId, Location, RequestId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        error_codes::RequestErrorCode,
        kvp::RawKeyValuePair,
        messages::PublishRequest,
        params::{GroupOrder, MessageParameter, TrackPropertySummary},
    },
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use server_utils::auth::Grant;
use stream_center::events::Publication;
use stream_types::PublicationId;
use yams_diagnostics::{Diagnostic, FailureCount, log_failure, typed_causes};

use crate::obs::MoqTrackSnapshot;

mod delivery;
use delivery::{CatalogWait, Track};

pub(super) struct TrackProperties {
    default_group_order: GroupOrder,
    dynamic_groups: bool,
    loc: Vec<LocProperty>,
}

#[derive(Default)]
struct IngestTrackStats {
    alias: u64,
    last_group: Option<GroupId>,
    groups_rx: u64,
    objects_rx: u64,
    bytes_rx: u64,
    dropped_objects: FailureCount,
}

const MAX_PUBLISHED_TRACKS: usize = DEFAULT_MAX_EXPECTED_TRACKS;

struct IngestDepackager {
    engine: MoqIngestEngine,
    publication_id: PublicationId,
}

impl std::ops::Deref for IngestDepackager {
    type Target = MoqIngestEngine;

    fn deref(&self) -> &Self::Target {
        &self.engine
    }
}

impl std::ops::DerefMut for IngestDepackager {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.engine
    }
}

impl Drop for IngestDepackager {
    fn drop(&mut self) {
        let dropped = self.engine.finish();
        if dropped > 0 {
            tracing::warn!(
                operation = "moq.ingest.finish",
                code = "moq.pending_objects_unfinished",
                publication_id = %self.publication_id,
                dropped,
                "discarded pending MoQ objects for tracks never declared before EOS"
            );
        }
    }
}

pub(super) struct Ingest {
    pub(super) namespace: TrackNamespace,
    pub(super) grant: Grant,
    pub(super) publication: Publication,
    depackager: IngestDepackager,
    namespace_owners: HashSet<RequestId>,
    tracks: HashMap<RequestId, Track>,
    catalog_wait: Option<CatalogWait>,
    order: ObjectStreamOrder<delivery::Object>,
    failed_keyframes: FailureCount,
    failed_subscriptions: FailureCount,
    expired_objects: FailureCount,
    discarded_tracks: FailureCount,
    track_stats: HashMap<FullTrackName, IngestTrackStats>,
}

impl Ingest {
    pub(super) fn new(namespace: TrackNamespace, publication: Publication, grant: Grant) -> Self {
        let publication_id = publication.id();
        Self {
            namespace: namespace.clone(),
            grant,
            publication,
            depackager: IngestDepackager {
                engine: MoqIngestEngine::new().with_catalog_namespace(namespace),
                publication_id,
            },
            namespace_owners: HashSet::new(),
            tracks: HashMap::new(),
            catalog_wait: None,
            order: ObjectStreamOrder::default(),
            failed_keyframes: FailureCount::default(),
            failed_subscriptions: FailureCount::default(),
            expired_objects: FailureCount::default(),
            discarded_tracks: FailureCount::default(),
            track_stats: HashMap::new(),
        }
    }

    pub(super) fn accept_namespace(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
    ) -> Result<(), RequestErrorCode> {
        // §4.1. Each request has its own lifetime. The namespace and the
        // upstream catalog subscription belong to their union.
        if self.namespace_owners.len() >= super::MAX_NAMESPACE_REQUESTS {
            return Err(RequestErrorCode::ExcessiveLoad);
        }
        self.namespace_owners.insert(id);
        moqt.accept_publish_namespace(id);
        if self.namespace_owners.len() == 1 {
            self.subscribe_catalog(moqt);
        }
        Ok(())
    }

    pub(super) fn finished(&self) -> bool {
        self.namespace_owners.is_empty() && self.tracks.is_empty()
    }

    pub(super) fn cancel(&mut self, moqt: &mut MoqtSessionEngine, id: RequestId) {
        if self.cancel_repair(moqt, id) {
            return;
        }
        if !self.namespace_owners.remove(&id) {
            self.cancel_track(id);
            return;
        }
        if !self.namespace_owners.is_empty() {
            return;
        }
        let catalog_pending = self.catalog_wait.is_some();
        let derived: Vec<_> = self
            .tracks
            .iter()
            .filter_map(|(&id, track)| track.is_subscribed().then_some(id))
            .collect();
        for request in derived {
            moqt.cancel_request(request);
            self.cancel_track(request);
        }
        // A separate direct publisher cannot continue under the partial
        // state of a namespace whose catalog grant has just been withdrawn.
        if !self.tracks.is_empty() && catalog_pending && self.catalog_wait.is_none() {
            moqt.close_session("MSF catalog revoked during repair");
        }
    }

    pub(super) fn validate_properties(
        pairs: &[RawKeyValuePair],
    ) -> Result<TrackProperties, RequestErrorCode> {
        let properties =
            TrackPropertySummary::parse(pairs).map_err(|_| RequestErrorCode::MalformedTrack)?;
        if !properties.mandatory_types.is_empty() {
            return Err(RequestErrorCode::UnsupportedExtension);
        }
        let loc = decode_track_properties(pairs).map_err(|_| RequestErrorCode::MalformedTrack)?;
        Ok(TrackProperties {
            default_group_order: properties.default_group_order,
            dynamic_groups: properties.dynamic_groups,
            loc,
        })
    }

    pub(super) fn accept_track(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        request: PublishRequest,
        properties: TrackProperties,
    ) -> Result<(), RequestErrorCode> {
        if request.track.namespace != self.namespace {
            return Err(RequestErrorCode::Unauthorized);
        }
        if self
            .tracks
            .values()
            .any(|track| track.name == request.track)
        {
            return Err(RequestErrorCode::NotSupported);
        }
        let order = request
            .group_order()
            .unwrap_or(properties.default_group_order);
        if !self
            .depackager
            .begin_publish_at(request.request_id, &request.track, order, now)
        {
            return Err(RequestErrorCode::ExcessiveLoad);
        }
        let mut items = self
            .depackager
            .set_track_properties(&request.track, &properties.loc)
            .map_err(|_| {
                self.depackager.end_publish(request.request_id);
                RequestErrorCode::MalformedTrack
            })?;
        // The catalog may have arrived under a grant for the catalog alone.
        // Deliver a previously withheld configuration only after the named
        // track now has its own accepted PUBLISH.
        if self.namespace_owners.is_empty()
            && items.is_empty()
            && let Some(config) = self.depackager.track_config(&request.track)
        {
            items.push(MoqIngestItem {
                track_name: Some(request.track.clone()),
                frame: config.as_ref().clone(),
                inferred_timestamp: false,
            });
        }
        let track = Track::published(&request, now, properties.dynamic_groups);
        if let Some(end) = track.catalog_fill_end() {
            self.begin_catalog_fill(end);
        }
        self.tracks.insert(request.request_id, track);
        moqt.accept_publish(request.request_id, request.track, request.track_alias);
        self.publish_items(moqt, request.track_alias, items);
        Ok(())
    }

    pub(super) fn cancel_track(&mut self, request_id: RequestId) {
        let Some(track) = self.tracks.remove(&request_id) else {
            return;
        };
        if track.name.name == FullTrackName::CATALOG_TRACK_NAME {
            self.catalog_wait = None;
        } else if let Some(wait) = &mut self.catalog_wait {
            wait.discard(request_id, &track.name);
        }
        if let Some(position) = self.order.retire(request_id) {
            self.report_gap(request_id, position);
        }
        let dropped = if track.is_subscribed() {
            self.depackager.reset_media_sequence(&track.name);
            self.depackager.discard_pending_track(&track.name)
        } else {
            self.depackager.end_publish(request_id).unwrap_or_default()
        };
        self.track_stats.remove(&track.name);
        if dropped > 0
            && let Some(count) = self.discarded_tracks.record()
        {
            tracing::warn!(
                operation = "moq.ingest.discard_pending",
                code = "moq.pending_track_cancelled",
                publication_id = %self.publication.id(),
                request_id = request_id.0,
                dropped,
                occurrences = count,
                "discarded pending MoQ objects for cancelled undeclared track"
            );
        }
    }

    pub(super) fn next_expiry_deadline(&self) -> Option<Instant> {
        self.depackager
            .next_expiry_deadline()
            .into_iter()
            .chain(self.next_fill_deadline())
            .chain(self.order.next_deadline())
            .min()
    }

    fn report_gap(&mut self, id: RequestId, position: Location) {
        if let Some(count) = self.discarded_tracks.record() {
            tracing::warn!(
                operation = "moq.ingest.object_order",
                code = "moq.object_gap",
                publication_id = %self.publication.id(),
                request_id = id.0,
                group_id = position.group.0,
                object_id = position.object.0,
                occurrences = count,
                "discarded incomplete MoQ object stream prefix"
            );
        }
    }

    pub(super) fn expire_pending(&mut self, now: Instant) -> usize {
        let before = self.order.pending_objects();
        for (id, position) in self.order.expire(now) {
            self.report_gap(id, position);
        }
        let expired = self.depackager.expire_pending(now);
        if expired > 0
            && let Some(count) = self.expired_objects.record()
        {
            tracing::warn!(
                operation = "moq.ingest.expire_pending",
                code = "moq.pending_track_expired",
                publication_id = %self.publication.id(),
                dropped = expired,
                occurrences = count,
                "expired buffered MoQ objects for undeclared tracks"
            );
        }
        expired + (before - self.order.pending_objects())
    }

    #[cfg(test)]
    pub(super) fn pending_objects(&self) -> usize {
        self.depackager.pending_objects() + self.order.pending_objects()
    }

    pub(super) fn subscribe_catalog(&mut self, moqt: &mut MoqtSessionEngine) {
        self.subscribe(
            moqt,
            FullTrackName::new(self.namespace.clone(), FullTrackName::CATALOG_TRACK_NAME),
            SubscriberPriority(0),
        );
    }

    pub(super) fn request_keyframe(&mut self, moqt: &mut MoqtSessionEngine) {
        if self.catalog_wait.is_some() {
            return;
        }
        for (&id, channel) in &mut self.tracks {
            if !self
                .depackager
                .declared_track_codec(&channel.name)
                .is_some_and(WebCodecsCodec::is_video)
            {
                continue;
            }
            let Some(next) = channel.new_group_request() else {
                continue;
            };
            match moqt.send_request_update(id, vec![MessageParameter::NewGroupRequest(next)]) {
                Ok(Some(_)) => channel.requested_group(next),
                Ok(None) => {}
                Err(error) => {
                    if let Some(count) = self.failed_keyframes.record() {
                        log_failure!(
                            WARN,
                            "moq.ingest.keyframe",
                            &error,
                            error.diagnostic_or("moq.keyframe"),
                            "MoQ keyframe request could not be queued",
                            publication_id = tracing::field::display(self.publication.id()),
                            request_id = id.0,
                            count = count
                        );
                    }
                }
            }
        }
    }

    fn subscribe(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        name: FullTrackName,
        priority: SubscriberPriority,
    ) {
        if self.namespace_owners.is_empty()
            || name.namespace != self.namespace
            || self.tracks.values().any(|track| track.name == name)
        {
            return;
        }
        if self
            .tracks
            .values()
            .filter(|track| track.is_subscribed())
            .count()
            >= MAX_PUBLISHED_TRACKS
        {
            moqt.close_session("too many MSF tracks");
            return;
        }
        match moqt.send_server_subscribe(name.clone(), priority) {
            Ok(id) => {
                self.tracks.insert(id, Track::subscribing(name));
            }
            Err(error) => {
                if let Some(count) = self.failed_subscriptions.record() {
                    log_failure!(
                        WARN,
                        "moq.ingest.subscribe",
                        &error,
                        error.diagnostic_or("moq.subscribe"),
                        "MoQ upstream subscription could not be queued",
                        publication_id = tracing::field::display(self.publication.id()),
                        catalog = name.name == FullTrackName::CATALOG_TRACK_NAME,
                        failures = count
                    );
                }
            }
        }
    }

    pub(super) fn push_object(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        request_id: RequestId,
        track: FullTrackName,
        alias: TrackAlias,
        object: MoqIngestObject<'_>,
    ) {
        let Location {
            group: group_id,
            object: object_id,
        } = object.location;
        let Some(channel) = self.tracks.get(&request_id) else {
            return;
        };
        let subscribed = channel.is_subscribed();
        if moqt.is_closed() || channel.name != track {
            return;
        }
        if track.namespace != self.namespace || track.name_str().is_none() {
            moqt.close_session("invalid MSF track name");
            return;
        }
        let stat = self.track_stats.entry(track.clone()).or_default();
        stat.alias = alias.0;
        if stat.last_group != Some(group_id) {
            stat.last_group = Some(group_id);
            stat.groups_rx += 1;
        }
        stat.objects_rx += 1;
        stat.bytes_rx += object.payload.len() as u64;

        let is_catalog = track.name == FullTrackName::CATALOG_TRACK_NAME;
        if !is_catalog {
            self.expire_pending(now);
        }
        let previous_catalog = self.depackager.last_catalog_location();
        let provisional = if is_catalog {
            self.tracks
                .iter()
                .filter_map(|(&id, channel)| {
                    self.depackager.awaits_catalog(&channel.name).then_some(id)
                })
                .collect::<HashSet<_>>()
        } else {
            HashSet::new()
        };
        let result = if subscribed {
            // send_server_subscribe explicitly requests ascending groups.
            self.depackager
                .on_transport_object_at(now, &track, GroupOrder::Ascending, object)
        } else {
            self.depackager
                .on_publish_object_at(now, request_id, object)
        };
        yams_diagnostics::log_samples!(self.depackager.take_diagnostics());
        if is_catalog {
            self.expire_pending(now);
        }
        let frames = match result {
            Ok(frames) => frames,
            Err(error)
                if is_catalog
                    && typed_causes::<MoqAdapterError>(&error)
                        .any(|cause| matches!(cause, MoqAdapterError::UnsupportedAudioCodec)) =>
            {
                // Catalog application is atomic. Continuing under the previous
                // catalog would mislabel subsequent objects after a codec change.
                log_failure!(
                    DEBUG,
                    "moq.ingest_catalog",
                    &error,
                    error.reason(),
                    "MoQ publication declared an unsupported audio codec",
                    publication_id = tracing::field::display(self.publication.id()),
                    group_id = group_id.0
                );
                moqt.close_session(super::UNSUPPORTED_AUDIO);
                return;
            }
            Err(error) => {
                if let Some(count) = self
                    .track_stats
                    .get_mut(&track)
                    .and_then(|stat| stat.dropped_objects.record())
                {
                    log_failure!(
                        WARN,
                        "moq.ingest",
                        &error,
                        error.reason(),
                        "MoQ media object dropped",
                        publication_id = tracing::field::display(self.publication.id()),
                        alias = alias.0,
                        group_id = group_id.0,
                        object_id = object_id.0,
                        dropped = count
                    );
                }
                return;
            }
        };
        let catalog_changed =
            is_catalog && self.depackager.last_catalog_location() != previous_catalog;
        if catalog_changed {
            let names = self.depackager.declared_media_track_names();
            if names.iter().any(|name| name.namespace != self.namespace) {
                // A PUBLISH_NAMESPACE grant is scoped to this YAMS stream.
                moqt.close_session("catalog references an unauthorized namespace");
                return;
            }
            if self.catalog_wait.is_none() {
                self.reconcile_catalog(moqt, names);
            }
        }
        self.publish_items(moqt, alias, frames);
        if catalog_changed && !moqt.is_closed() {
            self.reconcile_object_streams(moqt, now, &provisional);
        }
    }

    fn reconcile_catalog(&mut self, moqt: &mut MoqtSessionEngine, names: Vec<FullTrackName>) {
        let retired: Vec<_> = self
            .tracks
            .iter()
            .filter(|(_, t)| {
                t.is_subscribed()
                    && t.name.name != FullTrackName::CATALOG_TRACK_NAME
                    && !names.contains(&t.name)
            })
            .map(|(&id, _)| id)
            .collect();
        for id in retired {
            moqt.cancel_request(id);
            self.cancel_track(id);
        }
        for name in names {
            let is_video = self
                .depackager
                .declared_track_codec(&name)
                .is_some_and(WebCodecsCodec::is_video);
            let priority = SubscriberPriority(if is_video { 64 } else { 32 });
            self.subscribe(moqt, name, priority);
        }
    }

    fn publish_items(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        alias: TrackAlias,
        frames: Vec<MoqIngestItem>,
    ) {
        if moqt.is_closed() || frames.is_empty() {
            return;
        }
        if self.catalog_wait.is_some() {
            self.hold_items(moqt, frames);
            return;
        }
        for item in frames {
            if item
                .track_name
                .as_ref()
                .is_some_and(|track| track.namespace != self.namespace)
            {
                moqt.close_session("unauthorized MSF track");
                break;
            }
            if self.namespace_owners.is_empty() {
                let authorized =
                    |name: &FullTrackName| self.tracks.values().any(|track| &track.name == name);
                // A catalog's aggregate metadata can also announce codecs of
                // tracks not yet authorized to publish into the center.
                if !match &item.track_name {
                    Some(name) => authorized(name),
                    None => self
                        .depackager
                        .declared_media_track_names()
                        .iter()
                        .all(authorized),
                } {
                    continue;
                }
            }
            if self.grant.is_expired() {
                moqt.close_session("publication grant expired");
                break;
            }
            if let Err(error) = self.publication.try_send(item.into_stream_frame()) {
                use stream_center::events::PublishError;
                log_failure!(
                    WARN,
                    "moq.publish_frame",
                    &error,
                    error.reason(),
                    "MoQ publication rejected a frame",
                    publication_id = tracing::field::display(self.publication.id()),
                    alias = alias.0
                );
                moqt.close_session(match error {
                    PublishError::Full(_) => "publication congested",
                    PublishError::Closed(_) => "publication closed",
                    PublishError::FrameTooLarge(_) => "publication frame too large",
                });
                break;
            }
        }
    }

    pub(super) fn snapshots(&self) -> impl Iterator<Item = MoqTrackSnapshot> + '_ {
        self.track_stats
            .iter()
            .map(|(name, stat)| MoqTrackSnapshot {
                name: name
                    .name_str()
                    .and_then(MoqStandardTrackKind::from_track_name)
                    .map_or("other", MoqStandardTrackKind::track_name)
                    .to_owned(),
                direction: "inbound".to_owned(),
                alias: stat.alias,
                codec: self
                    .depackager
                    .declared_track_codec(name)
                    .map(|codec| match codec {
                        WebCodecsCodec::Custom(_) => "other".to_owned(),
                        known => known.to_string(),
                    }),
                groups_total: stat.groups_rx,
                objects_total: stat.objects_rx,
                bytes_total: stat.bytes_rx,
            })
    }
}
