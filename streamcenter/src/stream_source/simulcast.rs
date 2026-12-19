//! Per-RID caches and subscriber switching at decoder boundaries.
use std::{
    cmp::Reverse,
    collections::HashMap,
    time::{Duration, Instant},
};
use stream_types::StreamIdentifier;

use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::LayerSelectionResult,
    gop::{CacheUpdate, GopQueue, MediaFrame},
    obs::StreamSourceObs,
};

use super::{
    FrameDrop, SubscribeHandler, SubscriberLayerState,
    timeline::{FrameUpdate, Timeline, VideoContinuity},
};

const LAYER_STALL_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_LAYERS: usize = 32;

#[derive(Debug)]
struct Layer {
    cache: GopQueue,
    video: VideoContinuity,
    pixel_area: u64,
    order: usize,
}

impl Layer {
    fn active(&self, now: Instant) -> bool {
        self.cache.video_config.is_some()
            && self
                .video
                .last_frame_at
                .is_some_and(|last| now.saturating_duration_since(last) < LAYER_STALL_TIMEOUT)
    }

    fn rank(&self) -> (Reverse<u64>, usize) {
        (Reverse(self.pixel_area), self.order)
    }
}

#[derive(Debug)]
pub(super) struct Layers {
    map: HashMap<String, Layer>,
    gop_max_duration_ms: u64,
    gop_max_frames: usize,
}

impl Default for Layers {
    fn default() -> Self {
        Self::new(60_000, 4_000)
    }
}

impl Layers {
    pub(super) fn new(gop_max_duration_ms: u64, gop_max_frames: usize) -> Self {
        Self {
            map: HashMap::new(),
            gop_max_duration_ms,
            gop_max_frames,
        }
    }

    pub(super) fn declare(&mut self, rids: Vec<String>) {
        for rid in rids {
            self.get_or_insert(&rid);
        }
    }

    fn get_or_insert(&mut self, rid: &str) -> &mut Layer {
        if !self.map.contains_key(rid) {
            let next_order = self.map.len();
            self.map.insert(
                rid.to_owned(),
                Layer {
                    cache: GopQueue::new(self.gop_max_duration_ms, self.gop_max_frames as u64),
                    video: VideoContinuity::default(),
                    pixel_area: 0,
                    order: next_order,
                },
            );
        }
        self.map.get_mut(rid).unwrap()
    }

    pub(super) fn caches_mut(&mut self) -> impl Iterator<Item = &mut GopQueue> {
        self.map.values_mut().map(|layer| &mut layer.cache)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.map
            .values()
            .map(|layer| layer.cache.retained_bytes())
            .sum()
    }
    pub(super) fn id(&self, rid: &str) -> Option<&str> {
        self.map.get_key_value(rid).map(|(key, _)| key.as_str())
    }

    pub(super) fn cache(&self, rid: &str) -> Option<&GopQueue> {
        self.map.get(rid).map(|layer| &layer.cache)
    }

    pub(super) fn record(
        &mut self,
        rid: &str,
        frame: &MediaFrame,
        now: Instant,
    ) -> Result<CacheUpdate, FrameDrop> {
        if !self.map.contains_key(rid) {
            stream_types::LayerId::validate(rid).map_err(|source| FrameDrop::InvalidLayer {
                bytes: rid.len(),
                source,
            })?;
            if self.map.len() >= MAX_LAYERS {
                return Err(FrameDrop::LayerLimit { limit: MAX_LAYERS });
            }
        }
        let layer = self.get_or_insert(rid);
        if let MediaFrame::VideoConfig { config, .. } = frame {
            layer.pixel_area = config
                .dimensions()
                .map_or(0, |(w, h)| u64::from(w) * u64::from(h));
        }
        let update = layer.cache.append_frame(frame.clone());
        layer.video.observe(frame, update, now)?;
        Ok(update)
    }

    pub(super) fn ordered(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.map.keys().cloned().collect();
        ids.sort_by_key(|rid| self.map[rid].rank());
        ids
    }

    pub(super) fn best(&self, now: Instant) -> Option<&str> {
        self.map
            .iter()
            .min_by_key(|(_, layer)| {
                let unseen =
                    layer.video.last_frame_at.is_none() && layer.cache.video_config.is_none();
                (!layer.active(now), unseen, layer.rank())
            })
            .map(|(rid, _)| rid.as_str())
    }
}

impl SubscriberLayerState {
    pub(super) fn select(
        &mut self,
        timeline: &Timeline,
        preferred: Option<String>,
        now: Instant,
    ) -> StreamCenterResult<LayerSelectionResult> {
        let mut available = timeline.layers.ordered();
        if let Some(codec) = self.codec {
            available.retain(|rid| {
                timeline
                    .snapshot
                    .for_layer(Some(rid))
                    .codec()
                    .is_none_or(|other| codec == other)
            });
        }
        if let Some(rid) = &preferred
            && !available.contains(rid)
        {
            return Err(StreamCenterError::InvalidLayer(rid.clone()));
        }
        let target = preferred.clone().or_else(|| {
            timeline
                .layers
                .best(now)
                .map(str::to_owned)
                .filter(|rid| available.contains(rid))
                .or_else(|| available.first().cloned())
        });
        self.pending_layer = target.filter(|rid| Some(rid) != self.active_layer.as_ref());
        self.preferred_layer = preferred.clone();
        Ok(LayerSelectionResult {
            active_layer: self.active_layer.clone(),
            target_layer: preferred,
            available_layers: available,
            switch_count: self.switch_count,
        })
    }
}

impl SubscribeHandler {
    /// Skip ineligible frames without treating them as a send failure.
    pub(super) fn forward(
        &mut self,
        stream: &StreamIdentifier,
        frame: &MediaFrame,
        timeline: &Timeline,
        update: &FrameUpdate,
        now: Instant,
        requests: &mut Vec<String>,
    ) -> bool {
        if ((!self.options.tracks().video() || !self.data_sender.expects_video())
            && frame.is_video())
            || (!self.options.tracks().audio() && frame.is_audio())
        {
            return true;
        }
        if let Some(rid) = frame.video_layer() {
            let state = &mut self.layer_state;
            if let Some(codec) = state.codec
                && timeline
                    .snapshot
                    .for_layer(Some(rid))
                    .codec()
                    .is_some_and(|actual| actual != codec)
            {
                return true;
            }

            if state.active_layer.is_none() {
                // A source can reveal or activate a new RID after a viewer joins.
                state.pending_layer = state
                    .preferred_layer
                    .clone()
                    .or_else(|| update.best.clone());
            } else if state.pending_layer.is_none()
                && let Some(active) = &state.active_layer
            {
                if state.preferred_layer.is_none()
                    && !timeline
                        .layers
                        .map
                        .get(active)
                        .is_some_and(|layer| layer.active(now))
                    && let Some(best) = &update.best
                    && best != active
                    && state.codec.is_none_or(|codec| {
                        timeline.snapshot.for_layer(Some(best)).codec() == Some(codec)
                    })
                {
                    state.pending_layer = Some(best.clone());
                    if !requests.contains(best) {
                        requests.push(best.clone());
                    }
                } else if state.preferred_layer.is_none()
                    && update.primary
                    && active != rid
                    && frame.is_video_key_frame()
                {
                    state.pending_layer = Some(rid.to_owned());
                }
            }
            if frame.is_video_key_frame() && state.pending_layer.as_deref() == Some(rid) {
                return self.activate(stream, timeline, rid, frame, now);
            }
            if state.active_layer.as_deref() != Some(rid) {
                return true;
            }
        }
        if frame.is_metadata()
            && let Some(rid) = self
                .layer_state
                .active_layer
                .as_deref()
                .or(self.layer_state.pending_layer.as_deref())
            && let Some(metadata) = timeline.view(Some(rid)).metadata()
        {
            return self.deliver(stream, &metadata, now);
        }
        self.deliver(stream, frame, now)
    }

    fn activate(
        &mut self,
        stream: &StreamIdentifier,
        timeline: &Timeline,
        rid: &str,
        frame: &MediaFrame,
        now: Instant,
    ) -> bool {
        let Some(config) = timeline
            .layers
            .cache(rid)
            .and_then(|cache| cache.video_config.as_ref())
        else {
            return true;
        };
        let header = MediaFrame::VideoConfig {
            timestamp_nano: frame.get_presentation_timestamp_ns(),
            config: Box::new(config.clone()),
            layer_id: Some(rid.to_owned()),
        };
        match self
            .data_sender
            .offer(self.sequence, &[&header, frame], now)
        {
            Ok(media_core::delivery::Offer::WaitingForKeyframe) => return true,
            Ok(_) => {}
            Err(_) => {
                StreamSourceObs::on_subscriber_send_fail();
                return false;
            }
        }
        self.record(stream, &header, now, false);
        self.record(stream, frame, now, false);
        let state = &mut self.layer_state;
        if state
            .active_layer
            .as_deref()
            .is_some_and(|prev| prev != rid)
        {
            state.switch_count += 1;
        }
        state.codec = Some(config.into());
        state.active_layer = state.pending_layer.take();
        true
    }
}
