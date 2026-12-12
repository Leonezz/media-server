use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime},
};
use stream_types::StreamIdentifier;

use tokio::sync::mpsc;

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{LayerSelectionResult, SubscriptionId, TrackSnapshot},
    gop::MediaFrame,
    mix_queue::MixQueue,
    obs::StreamSourceObs,
    signal::StreamSignal,
    stream_center::StreamSourceDynamicInfo,
};

mod replay;
mod simulcast;
mod subscriber;
mod timeline;

pub use subscriber::PlayStat;
pub(crate) use subscriber::{SubscribeHandler, SubscriberLayerState};
use timeline::Timeline;

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub enum PublishProtocol {
    RTMP,
    RTSP,
    WebRTC,
    MoQ,
    Custom(String),
}

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub enum PlayProtocol {
    RTMP,
    HTTPFLV,
    RTSP,
    WebRTC,
    MoQ,
    Custom(String),
}

#[derive(Debug)]
pub(crate) struct StreamSource {
    pub(crate) identifier: StreamIdentifier,
    pub(crate) publish_start_time: SystemTime,

    data_receiver: mpsc::Receiver<MediaFrame>,
    subscribers: HashMap<SubscriptionId, SubscribeHandler>,
    timeline: Timeline,
    signal_receiver: mpsc::Receiver<StreamSignal>,
    subscriber_control_receiver: mpsc::Receiver<StreamControl>,
    publisher_control_sender: mpsc::Sender<StreamControl>,
    last_keyframe_request: Option<Instant>,
    last_layer_keyframe_request: HashMap<String, Instant>,
    mix_queue: MixQueue,
    obs: StreamSourceObs,
}

impl StreamSource {
    pub fn new(
        identifier: StreamIdentifier,
        data_receiver: mpsc::Receiver<MediaFrame>,
        signal_receiver: mpsc::Receiver<StreamSignal>,
        subscriber_control_receiver: mpsc::Receiver<StreamControl>,
        publisher_control_sender: mpsc::Sender<StreamControl>,
        snapshot: TrackSnapshot,
        obs: StreamSourceObs,
    ) -> Self {
        Self {
            identifier,
            publish_start_time: SystemTime::now(),
            data_receiver,
            subscribers: HashMap::new(),
            timeline: Timeline::new(snapshot),
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            last_keyframe_request: None,
            last_layer_keyframe_request: HashMap::new(),
            mix_queue: MixQueue::new(600, 50)
                .with_drain_timeout(Duration::from_millis(500))
                .with_av_sync_tolerance(Duration::from_millis(80)),
            obs,
        }
    }

    pub fn with_simulcast_rids(mut self, rids: Vec<String>) -> Self {
        self.timeline.layers.declare(rids);
        self
    }

    fn send_layer_keyframe_request(&mut self, layer_id: &str, force: bool) {
        let now = Instant::now();
        if !force
            && let Some(&last) = self.last_layer_keyframe_request.get(layer_id)
            && now.duration_since(last) < KEYFRAME_REQUEST_COOLDOWN
        {
            self.obs.on_keyframe_request(true);
            return;
        }
        self.last_layer_keyframe_request
            .insert(layer_id.to_owned(), now);
        self.obs.on_keyframe_request(false);
        let _ = self
            .publisher_control_sender
            .try_send(StreamControl::RequestLayerKeyFrame {
                layer_id: layer_id.to_owned(),
            });
    }

    fn handle_select_layer(
        &mut self,
        subscribe_id: SubscriptionId,
        target_layer: Option<String>,
    ) -> StreamCenterResult<LayerSelectionResult> {
        let handler = self
            .subscribers
            .get_mut(&subscribe_id)
            .ok_or(StreamCenterError::SubscriberNotFound(subscribe_id))?;
        if !handler.options.tracks().video() {
            return Err(StreamCenterError::TrackUnavailable);
        }
        let result = handler
            .layer_state
            .select(&self.timeline, target_layer, Instant::now())?;
        if let Some(pending) = handler.layer_state.pending_layer.clone() {
            self.send_layer_keyframe_request(&pending, true);
        }
        Ok(result)
    }

    pub async fn run(&mut self) -> StreamCenterResult<()> {
        tracing::info!("stream is running, stream id: {:?}", self.identifier);
        loop {
            let deadline = self.mix_queue.poll_timeout();
            tokio::select! {
                signal = self.signal_receiver.recv() => match signal {
                    Some(StreamSignal::Stop) | None => {
                        // Server shutdown can race ingress. Drain all accepted frames
                        // even if Stop won the select.
                        self.data_receiver.close();
                        while let Some(frame) = self.data_receiver.recv().await {
                            self.ingest(frame)?;
                        }
                        break;
                    }
                    Some(StreamSignal::Describe { preferred_layer, responder }) => {
                        if !responder.is_closed() {
                            let _ = responder.send(self.describe(preferred_layer.as_deref()));
                        }
                    }
                    Some(StreamSignal::Unsubscribe(id)) => {
                        if self.subscribers.remove(&id).is_some() {
                            self.obs.on_subscriber_left(id, &self.subscribers);
                        }
                    }
                    Some(StreamSignal::Subscribe { handler, responder }) => {
                        if responder.is_closed() { continue; }
                        let result = self.subscribe(*handler);
                        let _ = responder.send(result);
                    }
                    Some(StreamSignal::Validate { subscribe_id, audio, video, responder }) => {
                        let result = self.subscribers.get(&subscribe_id)
                            .ok_or(StreamCenterError::SubscriberNotFound(subscribe_id))
                            .and_then(|handler| {
                                if !video && handler.options.preferred_layer().is_some() {
                                    return Err(StreamCenterError::TrackUnavailable);
                                }
                                let plan = handler.negotiation.as_ref().ok_or(StreamCenterError::NegotiationStale)?;
                                let layer = &handler.layer_state;
                                let selected = layer.active_layer.as_deref().or(layer.pending_layer.as_deref());
                                plan.validate_subset(audio, video, &self.timeline.snapshot, selected)
                            });
                        let _ = responder.send(result);
                    }
                    Some(StreamSignal::SelectLayer { subscribe_id, target_layer, responder }) => {
                        let res = self.handle_select_layer(subscribe_id, target_layer);
                        let _ = responder.send(res);
                    }
                },
                Some(control) = self.subscriber_control_receiver.recv() => self.on_subscriber_control(control),
                frame = self.data_receiver.recv() => match frame {
                    Some(frame) => self.ingest(frame)?,
                    None => break,
                },
                _ = async { tokio::time::sleep_until(deadline.unwrap().into()).await }, if deadline.is_some() => {
                    let ready = self.mix_queue.drain_ready(tokio::time::Instant::now().into_std());
                    self.dispatch(ready);
                }
            }
        }
        let pending = self.mix_queue.flush();
        self.dispatch(pending);
        Ok(())
    }

    fn dispatch(&mut self, frames: Vec<MediaFrame>) {
        self.obs.on_mix_queue_dump(&self.mix_queue);
        for frame in frames {
            self.on_media_frame(frame);
        }
    }

    fn ingest(&mut self, frame: MediaFrame) -> StreamCenterResult<()> {
        if frame.is_sequence_header() {
            let changes = self.timeline.changes_decoder(&frame);
            // Config timestamps may be zero. Complete the preceding DTS window before
            // changing decoder state, without discarding another track's buffered data.
            if changes {
                let pending = self.mix_queue.flush_before_config(&frame);
                self.dispatch(pending);
            }
        } else if frame.is_audio() || frame.is_video() {
            let now = tokio::time::Instant::now().into_std();
            self.mix_queue.push(frame, now)?;
            let ready = self.mix_queue.drain_ready(now);
            self.dispatch(ready);
            return Ok(());
        }
        self.on_media_frame(frame);
        Ok(())
    }

    fn on_subscriber_control(&mut self, control: StreamControl) {
        match &control {
            StreamControl::RequestKeyFrame => {
                let now = Instant::now();
                if let Some(last) = self.last_keyframe_request
                    && now.duration_since(last) < KEYFRAME_REQUEST_COOLDOWN
                {
                    self.obs.on_keyframe_request(true);
                    tracing::trace!(
                        "throttled duplicate keyframe request for stream {:?}",
                        self.identifier
                    );
                    return;
                }
                self.last_keyframe_request = Some(now);
                self.obs.on_keyframe_request(false);
            }
            StreamControl::RequestLayerKeyFrame { layer_id } => {
                let lid = layer_id.clone();
                self.send_layer_keyframe_request(&lid, false);
                return;
            }
            StreamControl::Opaque(opaque) => {
                tracing::trace!(
                    "forwarding opaque control (domain={}) to publisher of {:?}",
                    opaque.domain,
                    self.identifier
                );
            }
        }

        // Ignore Closed/Full errors gracefully: publishers that don't support reverse
        // control (e.g., RTMP) may drop their control_receiver.
        let _ = self.publisher_control_sender.try_send(control);
    }

    fn on_media_frame(&mut self, frame: MediaFrame) {
        let now = Instant::now();
        let Some(update) = self.timeline.record(&frame, now) else {
            self.obs.on_non_keyframe_dropped();
            return;
        };
        if update.primary {
            self.obs.on_frame_arrived(&frame, now);
        }
        if let Some(metadata) = self.timeline.synthesize_metadata() {
            self.obs.on_synthesized_metadata(metadata);
        }
        let ingest_q_len = self.data_receiver.len();
        let ingest_q_cap = self.data_receiver.max_capacity();
        let sub_max_backlog = {
            self.subscribers
                .values()
                .map(|h| {
                    h.data_sender
                        .max_capacity()
                        .saturating_sub(h.data_sender.capacity())
                })
                .max()
                .unwrap_or(0)
        };
        self.obs.on_gop_cache_updated(
            &self.timeline.shared,
            &self.mix_queue,
            ingest_q_len,
            ingest_q_cap,
            sub_max_backlog,
            now,
        );

        if self.subscribers.is_empty() {
            return;
        }
        let mut pending_pli_layers = Vec::new();
        let prior = self.subscribers.len();
        self.subscribers.retain(|_, handler| {
            handler.forward(
                &self.identifier,
                &frame,
                &self.timeline,
                &update,
                now,
                &mut pending_pli_layers,
            )
        });
        for rid in pending_pli_layers {
            self.send_layer_keyframe_request(&rid, false);
        }
        if self
            .obs
            .should_refresh_topology(now, self.subscribers.len() != prior)
        {
            self.obs.refresh_topology(&self.subscribers);
        }
    }

    fn describe(
        &self,
        preferred_layer: Option<&str>,
    ) -> StreamCenterResult<StreamSourceDynamicInfo> {
        let view = self.timeline.select(preferred_layer, Instant::now())?;
        Ok(StreamSourceDynamicInfo {
            snapshot: view.snapshot(),
            selected_layer: view.rid.map(str::to_owned),
            subscribers: self
                .subscribers
                .iter()
                .map(|(id, handler)| (*id, handler.into()))
                .collect(),
            video_config: view.video.video_config.clone(),
            audio_config: view
                .shared
                .audio_config
                .as_ref()
                .map(|(cfg, _)| cfg.clone()),
        })
    }

    /// The source serializes registration with ingest. Replay precedes all later live
    /// frames, including when the publisher is quiet. No shared lock is needed.
    fn subscribe(
        &mut self,
        mut handler: SubscribeHandler,
    ) -> StreamCenterResult<(TrackSnapshot, Option<String>)> {
        let now = Instant::now();
        let view = if !handler.options.tracks().video() {
            self.timeline.view(None)
        } else {
            match self
                .timeline
                .select(handler.layer_state.preferred_layer.as_deref(), now)
            {
                Err(StreamCenterError::InvalidLayer(_)) if handler.negotiation.is_some() => {
                    return Err(StreamCenterError::NegotiationStale);
                }
                result => result?,
            }
        };
        let snapshot = view.snapshot();
        let rid = view.rid.map(str::to_owned);
        if let Some(plan) = &handler.negotiation {
            plan.validate(&snapshot, view.rid)?;
        }
        view.replay(&self.identifier, &mut handler, now)?;
        if handler.data_sender.is_closed() {
            return Err(StreamCenterError::Closed);
        }
        handler.layer_state.codec = rid.as_ref().and_then(|_| snapshot.video.codec());
        if handler.stat.first_key_frame_sent {
            handler.layer_state.active_layer = rid.clone();
        } else {
            handler.layer_state.pending_layer = rid.clone();
        }
        if let Some(pending) = &handler.layer_state.pending_layer {
            self.send_layer_keyframe_request(pending, false);
        }
        let id = handler.id;
        self.subscribers.insert(id, handler);
        let joined = &self.subscribers[&id];
        self.obs.on_subscriber_joined(
            id,
            &joined.play_protocol,
            &joined.endpoint,
            &self.subscribers,
        );
        Ok((snapshot, rid))
    }
}
