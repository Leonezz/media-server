use std::{sync::OnceLock, time::Instant};

use observability::{Introspectable, StateCell};
use serde::{Deserialize, Serialize};

use crate::server::delivery::{WindowDelivery, WindowDeliverySnapshot};

use super::super::{CmafCursor, SegmentFormat};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CmafPartPosition {
    pub msn: u64,
    pub part_index: u32,
}

impl From<(u64, u32)> for CmafPartPosition {
    fn from((msn, part_index): (u64, u32)) -> Self {
        Self { msn, part_index }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CmafPackagerSnapshot {
    pub stream_id: String,
    /// Business identity used in the HLS and DASH asset paths.
    pub instance_id: String,
    pub publication_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_layer: Option<String>,
    pub tracks: String,
    pub segment_format: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_video: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_audio: Option<bool>,
    pub init_ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_msn: Option<u64>,
    pub current_msn: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_msn: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_part: Option<CmafPartPosition>,
    pub segments_produced: u64,
    pub parts_produced: u64,
    pub bytes_produced: u64,
    pub ended: bool,
    pub failed: bool,
    pub closed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    pub delivery: WindowDeliverySnapshot,
}

#[derive(Debug)]
pub(super) struct SubscriptionInfo {
    pub id: String,
    pub selected_layer: Option<String>,
}

/// A single worker publishes a cursor and the output that advanced it together.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Progress {
    pub tracks: Option<(bool, bool)>,
    pub cursor: CmafCursor,
    pub first_msn: Option<u64>,
    pub segments: u64,
    pub parts: u64,
    pub bytes: u64,
    pub failure: Option<&'static str>,
}

#[derive(Debug)]
pub struct CmafPackagerNode {
    pub(super) stream_id: String,
    pub(super) instance_id: String,
    pub(super) publication_id: String,
    pub(super) layer: Option<String>,
    pub(super) tracks: &'static str,
    pub(super) segment_format: SegmentFormat,
    pub(super) subscription: OnceLock<SubscriptionInfo>,
    pub(super) progress: StateCell<Progress>,
    // Only the counters are shared. The registry cannot retain the worker or window.
    pub(super) delivery: WindowDelivery,
}

impl Introspectable for CmafPackagerNode {
    const KIND: &'static str = "cmaf_packager_session";
    type Snapshot = CmafPackagerSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let sub = self.subscription.get();
        let progress = self.progress.get_cloned().unwrap_or_default();
        let cursor = progress.cursor;
        CmafPackagerSnapshot {
            stream_id: self.stream_id.clone(),
            instance_id: self.instance_id.clone(),
            publication_id: self.publication_id.clone(),
            subscribe_id: sub.map(|s| s.id.clone()),
            layer: self.layer.clone(),
            selected_layer: sub.and_then(|s| s.selected_layer.clone()),
            tracks: self.tracks.to_owned(),
            segment_format: self.segment_format.name().to_owned(),
            has_video: progress.tracks.map(|(video, _)| video),
            has_audio: progress.tracks.map(|(_, audio)| audio),
            init_ready: cursor.init_ready,
            first_msn: progress.first_msn,
            current_msn: cursor.current_msn,
            latest_msn: cursor.latest_msn,
            latest_part: cursor.latest_part.map(Into::into),
            segments_produced: progress.segments,
            parts_produced: progress.parts,
            bytes_produced: progress.bytes,
            ended: cursor.ended,
            failed: progress.failure.is_some(),
            closed: cursor.closed,
            failure_reason: progress.failure.map(str::to_owned),
            delivery: self.delivery.snapshot(now),
        }
    }
}
