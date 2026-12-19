//! One publication owns the depackager and the set of announced or requested tracks.

use std::collections::{HashMap, HashSet};

use moq_adapter::{egress::MoqStandardTrackKind, errors::MoqAdapterError, ingest::MoqIngestEngine};
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::LocProperty,
    primitives::{
        FullTrackName, GroupId, ObjectId, SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::messages::PublishRequest,
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use server_utils::auth::Grant;
use stream_center::events::Publication;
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

pub(super) struct Ingest {
    pub(super) namespace: TrackNamespace,
    pub(super) grant: Grant,
    pub(super) publication: Publication,
    depackager: MoqIngestEngine,
    subscribed_track_names: HashSet<String>,
    failed_subscriptions: FailureCount,
    track_stats: HashMap<String, IngestTrackStats>,
}

impl Ingest {
    pub(super) fn new(namespace: TrackNamespace, publication: Publication, grant: Grant) -> Self {
        Self {
            namespace,
            grant,
            publication,
            depackager: MoqIngestEngine::new(),
            subscribed_track_names: HashSet::new(),
            failed_subscriptions: FailureCount::default(),
            track_stats: HashMap::new(),
        }
    }

    pub(super) fn accept_track(&mut self, moqt: &mut MoqtSessionEngine, request: PublishRequest) {
        self.subscribed_track_names
            .insert(request.track.name.clone());
        moqt.accept_publish(request.request_id, request.track, request.track_alias);
    }

    pub(super) fn subscribe_catalog(&mut self, moqt: &mut MoqtSessionEngine) {
        self.subscribe(
            moqt,
            FullTrackName::CATALOG_TRACK_NAME.to_owned(),
            SubscriberPriority(0),
        );
    }

    fn subscribe(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        name: String,
        priority: SubscriberPriority,
    ) {
        if self.subscribed_track_names.contains(&name) {
            return;
        }
        match moqt.send_server_subscribe(
            FullTrackName::new(self.namespace.clone(), name.clone()),
            priority,
        ) {
            Ok(_) => {
                self.subscribed_track_names.insert(name);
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
        let stat = self.track_stats.entry(track.name.clone()).or_default();
        stat.alias = alias.0;
        if stat.last_group != Some(group_id) {
            stat.last_group = Some(group_id);
            stat.groups_rx += 1;
        }
        stat.objects_rx += 1;
        stat.bytes_rx += payload.len() as u64;

        let frames = match self.depackager.on_media_object(
            &track.name,
            group_id,
            object_id,
            properties,
            payload,
        ) {
            Ok(frames) => frames,
            Err(error)
                if track.name == FullTrackName::CATALOG_TRACK_NAME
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
                if let Some(count) = stat.dropped_objects.record() {
                    log_failure!(
                        WARN,
                        "moq.ingest",
                        &error,
                        error.reason(),
                        "invalid MoQ object dropped",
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
        if track.name == FullTrackName::CATALOG_TRACK_NAME {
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
