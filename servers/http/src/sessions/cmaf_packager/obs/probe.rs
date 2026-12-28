//! One probe per committed media window, independent of which route opened it.

use std::{collections::BTreeMap, sync::OnceLock};

use observability::{EventLevel, NodeGuard, ObservabilityHub};
use stream_center::events::Subscription;
use stream_types::{PlaybackOptions, PublicationKey, TrackSelection};

use super::{
    super::{
        CmafCursor, CmafPackagerHandle, SegmentFormat, handle::PackagerExit, window::WindowUpdate,
    },
    models::{CmafPackagerNode, Progress, SubscriptionInfo},
};

const DOMAIN: &str = "cmaf_packager";
const ROLE: &str = "package";

/// Shared only by the registry entry and requests bound to that window.
/// The node holds counters, never a reference back to this lease or the media.
#[derive(Debug, Default)]
pub(crate) struct WindowArchive(OnceLock<(NodeGuard<CmafPackagerNode>, &'static str)>);

impl Drop for WindowArchive {
    fn drop(&mut self) {
        if let Some((guard, reason)) = self.0.take() {
            guard.close_with(reason);
        }
    }
}

#[derive(Debug, Default)]
pub struct CmafPackagerObs {
    guard: Option<NodeGuard<CmafPackagerNode>>,
}

impl CmafPackagerObs {
    pub(in crate::sessions::cmaf_packager) fn register(
        hub: &ObservabilityHub,
        handle: &CmafPackagerHandle,
        publication: &PublicationKey,
        options: &PlaybackOptions,
        format: SegmentFormat,
    ) -> Self {
        if !hub.is_active() {
            return Self::default();
        }
        let tracks = match options.tracks() {
            TrackSelection::Auto => "auto",
            TrackSelection::AudioOnly => "audio",
            TrackSelection::VideoOnly => "video",
        };
        let node = CmafPackagerNode {
            stream_id: publication.stream_id.to_string(),
            instance_id: handle.instance_id().to_owned(),
            publication_id: publication.id.to_string(),
            layer: options.preferred_layer().map(str::to_owned),
            tracks,
            segment_format: format,
            subscription: Default::default(),
            progress: Default::default(),
            delivery: handle.delivery.clone(),
        };
        let mut labels = BTreeMap::from([
            ("stream".to_owned(), node.stream_id.clone()),
            ("protocol".to_owned(), DOMAIN.to_owned()),
            ("role".to_owned(), ROLE.to_owned()),
            ("tracks".to_owned(), tracks.to_owned()),
            ("segment_format".to_owned(), format.name().to_owned()),
        ]);
        if let Some(layer) = &node.layer {
            labels.insert("layer".to_owned(), layer.clone());
        }
        Self {
            guard: Some(hub.register(handle.instance_id(), labels, node)),
        }
    }

    pub fn on_subscribed(&self, subscription: &Subscription) {
        if let Some(obs) = &self.guard {
            let _ = obs.subscription.set(SubscriptionInfo {
                id: subscription.id().to_string(),
                selected_layer: subscription.selected_layer().map(str::to_owned),
            });
        }
    }

    pub fn on_connected(&self, has_video: bool, has_audio: bool) {
        let Some(obs) = &self.guard else { return };
        let progress = Progress {
            tracks: Some((has_video, has_audio)),
            ..Default::default()
        };
        obs.progress.set(progress);
        obs.activate(
            DOMAIN,
            ROLE,
            "cmaf_packager.disconnected",
            Some(&obs.stream_id),
        );
        emit(obs, EventLevel::Info, "cmaf_packager.connected", progress);
    }

    pub(in crate::sessions::cmaf_packager) fn on_output(&self, batch: &WindowUpdate) {
        let cursor = batch.cursor;
        let Some(obs) = &self.guard else { return };
        let mut progress = obs.progress.get_cloned().unwrap_or_default();
        let initialized = !progress.cursor.init_ready && cursor.init_ready;
        let playable = cursor.media_ready(obs.segment_format);
        let media_ready = playable && !progress.cursor.media_ready(obs.segment_format);
        progress.cursor = cursor;
        progress.first_msn = playable.then_some(batch.first_msn);
        progress.segments = progress.segments.saturating_add(batch.segments);
        progress.parts = progress.parts.saturating_add(batch.parts);
        progress.bytes = progress.bytes.saturating_add(batch.bytes);
        obs.progress.set(progress);
        let part_metric = match obs.segment_format {
            SegmentFormat::Cmaf => Some("yams_cmaf_parts_total"),
            SegmentFormat::DashIsoff => Some("yams_dash_isoff_fragments_total"),
            SegmentFormat::MpegTs => None,
        };
        if batch.parts != 0
            && let Some(metric) = part_metric
        {
            observability::counter!(metric).increment(batch.parts);
        }
        if batch.bytes != 0 {
            let metric = match obs.segment_format {
                SegmentFormat::Cmaf => "yams_cmaf_produced_bytes_total",
                SegmentFormat::DashIsoff => "yams_dash_isoff_produced_bytes_total",
                SegmentFormat::MpegTs => "yams_hls_ts_produced_bytes_total",
            };
            observability::counter!(metric).increment(batch.bytes);
        }
        if initialized {
            emit(obs, EventLevel::Info, "cmaf_packager.init_ready", progress);
        }
        if media_ready {
            emit(obs, EventLevel::Info, "cmaf_packager.media_ready", progress);
        }
        if batch.segments != 0 {
            let metric = match obs.segment_format {
                SegmentFormat::Cmaf => "yams_cmaf_segments_total",
                SegmentFormat::DashIsoff => "yams_dash_isoff_segments_total",
                SegmentFormat::MpegTs => "yams_hls_ts_segments_total",
            };
            observability::counter!(metric).increment(batch.segments);
            emit(
                obs,
                EventLevel::Info,
                "cmaf_packager.segment_produced",
                progress,
            );
        }
    }

    pub fn on_ended(&self, cursor: CmafCursor) {
        let Some(obs) = &self.guard else { return };
        let mut progress = obs.progress.get_cloned().unwrap_or_default();
        progress.cursor = cursor;
        obs.progress.set(progress);
        emit(obs, EventLevel::Info, "cmaf_packager.ended", progress);
    }

    pub(in crate::sessions::cmaf_packager) fn close(
        &mut self,
        cursor: CmafCursor,
        exit: PackagerExit,
        archive: &WindowArchive,
    ) {
        let Some(obs) = self.guard.take() else { return };
        let mut progress = obs.progress.get_cloned().unwrap_or_default();
        progress.cursor = cursor;
        let reason = match exit {
            PackagerExit::Closed(reason) => reason,
            PackagerExit::Failed(reason) => {
                progress.failure = Some(reason);
                reason
            }
        };
        obs.progress.set(progress);
        if progress.failure.is_some() {
            emit(&obs, EventLevel::Warn, "cmaf_packager.failed", progress);
        }
        // The worker has finished. A waiting handler may still return an
        // error status, and a previously issued body may still deliver bytes.
        let _ = archive.0.set((obs, reason));
    }
}

fn emit(
    obs: &NodeGuard<CmafPackagerNode>,
    level: EventLevel,
    kind: &'static str,
    progress: Progress,
) {
    let events = obs.events();
    if !events.enabled() {
        return;
    }
    let sub = obs.subscription.get();
    events.emit(
        level,
        DOMAIN,
        kind,
        serde_json::json!({
            "stream": obs.stream_id,
            "protocol": DOMAIN,
            "role": ROLE,
            "instance_id": obs.instance_id,
            "publication_id": obs.publication_id,
            "subscribe_id": sub.map(|s| &s.id),
            "layer": obs.layer,
            "selected_layer": sub.and_then(|s| s.selected_layer.as_deref()),
            "tracks": obs.tracks,
            "segment_format": obs.segment_format.name(),
            "has_video": progress.tracks.map(|(video, _)| video),
            "has_audio": progress.tracks.map(|(_, audio)| audio),
            "first_msn": progress.first_msn,
            "current_msn": progress.cursor.current_msn,
            "latest_msn": progress.cursor.latest_msn,
            "latest_part": progress.cursor.latest_part.map(super::models::CmafPartPosition::from),
            "segments_produced": progress.segments,
            "parts_produced": progress.parts,
            "bytes_produced": progress.bytes,
            "reason": progress.failure,
        }),
    );
}
