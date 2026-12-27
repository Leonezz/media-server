//! One publication owns the depackager and the set of announced or requested tracks.

use std::{collections::HashMap, time::Instant};

use moq_adapter::{
    egress::MoqStandardTrackKind,
    errors::MoqAdapterError,
    ingest::{DEFAULT_MAX_EXPECTED_TRACKS, MoqIngestEngine},
};
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, ObjectId, RequestId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{messages::PublishRequest, params::MessageParameter},
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use server_utils::auth::Grant;
use stream_center::events::Publication;
use stream_types::PublicationId;
use tokio_util::bytes::Bytes;
use yams_diagnostics::{Diagnostic, FailureCount, log_failure, typed_causes};

use crate::obs::MoqTrackSnapshot;

#[derive(Default)]
struct IngestTrackStats {
    alias: u64,
    codec: Option<String>,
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
    published_tracks: HashMap<RequestId, String>,
    // Only a server-initiated SUBSCRIBE can carry REQUEST_UPDATE.
    // Peer-initiated PUBLISH tracks reserve their name without a local ID.
    subscriptions: HashMap<String, Option<RequestId>>,
    failed_keyframes: FailureCount,
    failed_subscriptions: FailureCount,
    expired_objects: FailureCount,
    discarded_tracks: FailureCount,
    track_stats: HashMap<String, IngestTrackStats>,
}

impl Ingest {
    pub(super) fn new(namespace: TrackNamespace, publication: Publication, grant: Grant) -> Self {
        let publication_id = publication.id();
        Self {
            namespace,
            grant,
            publication,
            depackager: IngestDepackager {
                engine: MoqIngestEngine::new(),
                publication_id,
            },
            published_tracks: HashMap::new(),
            subscriptions: HashMap::new(),
            failed_keyframes: FailureCount::default(),
            failed_subscriptions: FailureCount::default(),
            expired_objects: FailureCount::default(),
            discarded_tracks: FailureCount::default(),
            track_stats: HashMap::new(),
        }
    }

    pub(super) fn accept_track(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        request: PublishRequest,
    ) -> bool {
        let Some(name) = request.track.name_str() else {
            return false;
        };
        if self.published_tracks.len() >= MAX_PUBLISHED_TRACKS
            || !self.depackager.expect_track_at(name, now)
        {
            return false;
        }
        self.published_tracks
            .insert(request.request_id, name.to_owned());
        self.subscriptions.entry(name.to_owned()).or_insert(None);
        moqt.accept_publish(request.request_id, request.track, request.track_alias);
        true
    }

    pub(super) fn cancel_track(&mut self, request_id: RequestId) {
        let Some(track_name) = self.published_tracks.remove(&request_id) else {
            return;
        };
        if self
            .published_tracks
            .values()
            .any(|name| name == &track_name)
        {
            return;
        }
        let dropped = self.depackager.discard_pending_track(&track_name);
        // A declared track keeps its statistics and blocks a redundant server
        // SUBSCRIBE. An undeclared one leaves no per-name state behind, so
        // repeated PUBLISH/cancel cycles cannot grow these tables.
        if !self.depackager.is_declared(&track_name) {
            self.subscriptions.remove(&track_name);
            self.track_stats.remove(&track_name);
        }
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
        self.depackager.next_expiry_deadline()
    }

    pub(super) fn expire_pending(&mut self, now: Instant) -> usize {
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
        expired
    }

    #[cfg(test)]
    pub(super) fn pending_objects(&self) -> usize {
        self.depackager.pending_objects()
    }

    pub(super) fn subscribe_catalog(&mut self, moqt: &mut MoqtSessionEngine) {
        self.subscribe(
            moqt,
            FullTrackName::CATALOG_TRACK_NAME.to_owned(),
            SubscriberPriority(0),
        );
    }

    pub(super) fn request_keyframe(&mut self, moqt: &mut MoqtSessionEngine) {
        let Some(catalog) = self.depackager.catalog() else {
            return;
        };
        for track in &catalog.tracks {
            if !track.codec.as_ref().is_some_and(WebCodecsCodec::is_video) {
                continue;
            }
            let Some(&Some(id)) = self.subscriptions.get(&track.name) else {
                continue;
            };
            // The engine checks that the original request stream is still active.
            if let Err(error) =
                moqt.send_request_update(id, vec![MessageParameter::NewGroupRequest(1)])
                && let Some(count) = self.failed_keyframes.record()
            {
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

    fn subscribe(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        name: String,
        priority: SubscriberPriority,
    ) {
        if self.subscriptions.contains_key(&name) {
            return;
        }
        match moqt.send_server_subscribe(
            FullTrackName::new(self.namespace.clone(), name.clone()),
            priority,
        ) {
            Ok(id) => {
                self.subscriptions.insert(name, Some(id));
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
                        catalog = name == FullTrackName::CATALOG_TRACK_NAME,
                        failures = count
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_object(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        track: FullTrackName,
        alias: TrackAlias,
        group_id: GroupId,
        object_id: ObjectId,
        properties: &[LocProperty],
        payload: Bytes,
    ) {
        if moqt.is_closed() {
            return;
        }
        let Some(name) = track.name_str() else {
            moqt.close_session("non-text track on MSF publication");
            return;
        };
        let stat = self.track_stats.entry(name.to_owned()).or_default();
        stat.alias = alias.0;
        if stat.last_group != Some(group_id) {
            stat.last_group = Some(group_id);
            stat.groups_rx += 1;
        }
        stat.objects_rx += 1;
        stat.bytes_rx += payload.len() as u64;

        let is_catalog = track.name == FullTrackName::CATALOG_TRACK_NAME;
        if !is_catalog {
            self.expire_pending(now);
        }
        let result = self
            .depackager
            .on_media_object_at(now, name, group_id, object_id, properties, payload);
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
                    .get_mut(name)
                    .and_then(|stat| stat.dropped_objects.record())
                {
                    log_failure!(
                        WARN,
                        "moq.ingest",
                        &error,
                        error.reason(),
                        "invalid MoQ object dropped",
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
        if let Some(catalog) = self.depackager.catalog() {
            for entry in &catalog.tracks {
                if let Some(stat) = self.track_stats.get_mut(&entry.name) {
                    stat.codec = entry.codec.as_ref().map(|codec| match codec {
                        WebCodecsCodec::Custom(_) => "other".to_owned(),
                        known => known.to_string(),
                    });
                }
            }
        }
        if is_catalog {
            for name in self.depackager.declared_media_track_names() {
                let priority = SubscriberPriority(if name.contains("audio") { 32 } else { 64 });
                self.subscribe(moqt, name, priority);
            }
        }
        for item in frames {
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
                    alias = alias.0,
                    group_id = group_id.0,
                    object_id = object_id.0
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
                name: MoqStandardTrackKind::from_track_name(name)
                    .map_or("other", MoqStandardTrackKind::track_name)
                    .to_owned(),
                direction: "inbound".to_owned(),
                alias: stat.alias,
                codec: stat.codec.clone(),
                groups_total: stat.groups_rx,
                objects_total: stat.objects_rx,
                bytes_total: stat.bytes_rx,
            })
    }
}
