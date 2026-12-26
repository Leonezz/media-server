//! Per-RID caches and subscriber switching at decoder boundaries.
use std::{
    cmp::Reverse,
    collections::HashMap,
    time::{Duration, Instant},
};
use stream_types::{LayerId, StreamIdentifier};

use crate::{
    delivery::SubscriberRetention,
    errors::{StreamCenterError, StreamCenterResult},
    events::LayerSelectionResult,
    gop::{CacheUpdate, GopQueue, MediaFrame},
    obs::StreamSourceObs,
};

use super::{
    FrameDrop, SubscribeHandler, SubscriberLayerState,
    timeline::{Timeline, VideoContinuity},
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
    fn new(order: usize) -> Self {
        Self {
            cache: GopQueue::new(60_000, 4000),
            video: VideoContinuity::default(),
            pixel_area: 0,
            order,
        }
    }

    fn record(&mut self, frame: &MediaFrame, now: Instant) -> Result<CacheUpdate, FrameDrop> {
        if let MediaFrame::VideoConfig { config, .. } = frame {
            self.pixel_area = config
                .dimensions()
                .map_or(0, |(w, h)| u64::from(w) * u64::from(h));
        }
        let update = self.cache.append_frame(frame.clone());
        self.video.observe(frame, update, now)?;
        Ok(update)
    }

    fn active(&self, now: Instant) -> bool {
        self.active_until().is_some_and(|until| now < until)
    }

    fn active_until(&self) -> Option<Instant> {
        self.cache.video_config.as_ref()?;
        self.video.last_frame_at?.checked_add(LAYER_STALL_TIMEOUT)
    }

    fn rank(&self) -> (Reverse<u64>, usize) {
        (Reverse(self.pixel_area), self.order)
    }
}

#[derive(Debug, Default)]
pub(super) struct Layers(HashMap<LayerId, Layer>);

impl Layers {
    pub(super) fn declare(&mut self, rids: Vec<LayerId>) {
        for rid in rids {
            let order = self.0.len();
            self.0.entry(rid).or_insert_with(|| Layer::new(order));
        }
    }

    /// Only expiration of the selected active RID can change the default
    /// choice without another frame. A stalled layer never rearms a timer.
    pub(super) fn selection_deadline(&self, rid: &LayerId, now: Instant) -> Option<Instant> {
        if self.0.len() < 2 {
            return None;
        }
        self.0.get(rid)?.active_until().filter(|until| *until > now)
    }

    pub(super) fn has_keyframe(&self, rid: &LayerId) -> bool {
        self.0
            .get(rid)
            .is_some_and(|layer| layer.video.last_frame_at.is_some())
    }

    pub(super) fn caches_mut(&mut self) -> impl Iterator<Item = &mut GopQueue> {
        self.0.values_mut().map(|layer| &mut layer.cache)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.0
            .values()
            .map(|layer| layer.cache.retained_bytes())
            .sum()
    }
    pub(super) fn id(&self, rid: &str) -> Option<&str> {
        self.0.get_key_value(rid).map(|(key, _)| key.as_str())
    }

    pub(super) fn cache(&self, rid: &str) -> Option<&GopQueue> {
        self.0.get(rid).map(|layer| &layer.cache)
    }

    pub(super) fn record(
        &mut self,
        rid: &str,
        frame: &MediaFrame,
        now: Instant,
    ) -> Result<CacheUpdate, FrameDrop> {
        if let Some(layer) = self.0.get_mut(rid) {
            return layer.record(frame, now);
        }
        let id = rid
            .parse::<LayerId>()
            .map_err(|source| FrameDrop::InvalidLayer {
                bytes: rid.len(),
                source,
            })?;
        if self.0.len() >= MAX_LAYERS {
            return Err(FrameDrop::LayerLimit { limit: MAX_LAYERS });
        }
        // A rejected first frame cannot create a candidate for automatic selection.
        let mut layer = Layer::new(self.0.len());
        let update = layer.record(frame, now)?;
        self.0.insert(id, layer);
        Ok(update)
    }

    pub(super) fn ordered(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.0.iter().collect();
        ids.sort_by_key(|(_, layer)| layer.rank());
        ids.into_iter()
            .map(|(rid, _)| rid.as_str().to_owned())
            .collect()
    }

    pub(super) fn best(&self, now: Instant) -> Option<&LayerId> {
        self.0
            .iter()
            .min_by_key(|(_, layer)| {
                let unseen =
                    layer.video.last_frame_at.is_none() && layer.cache.video_config.is_none();
                (!layer.active(now), unseen, layer.rank())
            })
            .map(|(rid, _)| rid)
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
                .map(|rid| rid.as_str().to_owned())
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
        now: Instant,
        requests: &mut Vec<String>,
    ) -> SubscriberRetention {
        if ((!self.options.tracks().video() || !self.data_sender.expects_video())
            && frame.is_video())
            || (!self.options.tracks().audio() && frame.is_audio())
        {
            return SubscriberRetention::Keep;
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
                return SubscriberRetention::Keep;
            }

            if state.active_layer.is_none() {
                // A source can reveal or activate a new RID after a viewer joins.
                state.pending_layer = state
                    .preferred_layer
                    .clone()
                    .or_else(|| timeline.primary_rid().map(str::to_owned));
            } else if state.pending_layer.is_none()
                && let Some(active) = &state.active_layer
            {
                if state.preferred_layer.is_none()
                    && !timeline
                        .layers
                        .0
                        .get(active.as_str())
                        .is_some_and(|layer| layer.active(now))
                    && let Some(best) = timeline.primary_rid()
                    && best != active
                    && state.codec.is_none_or(|codec| {
                        timeline.snapshot.for_layer(Some(best)).codec() == Some(codec)
                    })
                {
                    state.pending_layer = Some(best.to_owned());
                    if !requests.iter().any(|rid| rid == best) {
                        requests.push(best.to_owned());
                    }
                } else if state.preferred_layer.is_none()
                    && timeline.primary_rid() == Some(rid)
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
                return SubscriberRetention::Keep;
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
    ) -> SubscriberRetention {
        let Some(config) = timeline
            .layers
            .cache(rid)
            .and_then(|cache| cache.video_config.as_ref())
        else {
            return SubscriberRetention::Keep;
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
            Ok(media_core::delivery::Offer::WaitingForKeyframe) => {
                return SubscriberRetention::Keep;
            }
            Ok(_) => {}
            Err(StreamCenterError::Delivery(err)) => {
                StreamSourceObs::on_subscriber_send_fail();
                return SubscriberRetention::Evicted(err);
            }
            Err(_) => return SubscriberRetention::Disconnected,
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
        SubscriberRetention::Keep
    }
}
