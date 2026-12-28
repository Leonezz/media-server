use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use media_core::delivery::DeliveryError;
use media_event_dispatch::{Reporter, StateReader, StateWriter};
use media_events::{SourceState, SubscriptionEnd};
use stream_types::{LayerId, PublicationKey, SubscriptionId};
use tokio::sync::{Semaphore, mpsc};

use crate::{
    control::StreamControl,
    delivery::{Account, MediaBudget, SubscriberRetention},
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        IngressFrame, LayerSelectionResult, PublicationTracks, PublishRequest, TrackSnapshot,
    },
    gop::MediaFrame,
    mix_queue::MixQueue,
    obs::StreamSourceObs,
    stream_center::SourceCommand,
};

mod feedback;
mod registration;
mod replay;
mod reporting;
mod simulcast;
mod subscriber;
mod timeline;

pub use subscriber::PlayStat;
pub(crate) use subscriber::{SubscribeHandler, SubscriberLayerState};
use timeline::Timeline;

const KEYFRAME_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);

/// Recoverable rejection of one frame. Other layers continue independently.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FrameDrop {
    #[error("waiting for the first decodable keyframe")]
    BeforeKeyframe,
    #[error("invalid video layer identifier ({bytes} bytes)")]
    InvalidLayer {
        bytes: usize,
        source: stream_types::InvalidStreamValue,
    },
    #[error("video layer limit reached ({limit})")]
    LayerLimit { limit: usize },
}

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub enum PublishProtocol {
    RTMP,
    RTSP,
    WebRTC,
    MoQ,
    CmafIngest,
    SRT,
    RIST,
    Gb28181,
    Relay(media_events::relay::Session),
    Custom(String),
}

#[derive(Debug, Hash, Clone, PartialEq, Eq)]
pub enum PlayProtocol {
    RTMP,
    HTTPFLV,
    HTTPFMP4,
    /// Internal subscriber feeding one CMAF window shared by HLS and DASH.
    CmafPackager,
    RTSP,
    WebRTC,
    MoQ,
    SRT,
    RIST,
    Relay(media_events::relay::Session),
    Custom(String),
}

#[derive(Debug)]
pub(crate) struct StreamSource {
    key: PublicationKey,
    state: StateWriter<SourceState>,
    pub(crate) publish_start_time: SystemTime,

    request: PublishRequest,
    data_receiver: mpsc::Receiver<IngressFrame>,
    data_hub: crate::events::DataChannelHub,
    sequence: u64,
    clean_exit: bool,
    media: MediaBudget,
    reply_bytes: Arc<Semaphore>,
    cache: Account,
    subscribers: HashMap<SubscriptionId, SubscribeHandler>,
    timeline: Timeline,
    signal_receiver: mpsc::Receiver<SourceCommand>,
    subscriber_control_sender: mpsc::Sender<StreamControl>,
    subscriber_control_receiver: mpsc::Receiver<StreamControl>,
    publisher_control_sender: mpsc::Sender<StreamControl>,
    feedback: feedback::Feedback,
    mix_queue: MixQueue,
    obs: StreamSourceObs,
}

impl StreamSource {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        request: PublishRequest,
        declared: Vec<LayerId>,
        data_receiver: mpsc::Receiver<IngressFrame>,
        data_hub: crate::events::DataChannelHub,
        signal_receiver: mpsc::Receiver<SourceCommand>,
        publisher_control_sender: mpsc::Sender<StreamControl>,
        obs: StreamSourceObs,
        events: Reporter,
        pools: crate::delivery::MediaPools,
        reply_bytes: Arc<Semaphore>,
    ) -> Self {
        let (subscriber_control_sender, subscriber_control_receiver) = mpsc::channel(64);
        let timeline = Timeline::new(TrackSnapshot::published(&request.track_ids), declared);
        let media = MediaBudget::new(pools.delivery);
        Self {
            key: PublicationKey {
                stream_id: request.stream_id.clone(),
                id: timeline.snapshot.publication_id,
            },
            state: StateWriter::new(
                SourceState {
                    tracks: timeline.primary_tracks(),
                    layers: Arc::new(timeline.snapshot.layers.clone()),
                    subscriptions: 0,
                },
                events,
            ),
            request,
            sequence: 0,
            clean_exit: false,
            cache: MediaBudget::new(pools.cache).account(),
            reply_bytes,
            media,
            publish_start_time: SystemTime::now(),
            data_receiver,
            data_hub,
            subscribers: HashMap::new(),
            timeline,
            signal_receiver,
            subscriber_control_sender,
            subscriber_control_receiver,
            publisher_control_sender,
            feedback: Default::default(),
            mix_queue: MixQueue::new(600, 50)
                .with_drain_timeout(Duration::from_millis(500))
                .with_av_sync_tolerance(Duration::from_millis(80)),
            obs,
        }
    }

    pub(crate) fn observe_tracks(&self) -> PublicationTracks {
        PublicationTracks(self.timeline.tracks.subscribe())
    }

    pub(crate) fn key(&self) -> &PublicationKey {
        &self.key
    }

    pub(crate) fn state_reader(&self) -> StateReader<SourceState> {
        self.state.reader()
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
        let result = handler.layer_state.select(
            &self.timeline,
            target_layer,
            tokio::time::Instant::now().into_std(),
        )?;
        if let Some(pending) = handler.layer_state.pending_layer.clone() {
            self.request_keyframe(Some(pending));
        }
        Ok(result)
    }

    pub async fn run(&mut self) -> StreamCenterResult<()> {
        tracing::info!(operation = "stream.source", publication_id = %self.timeline.snapshot.publication_id, "Stream source started");
        loop {
            let deadline = self
                .mix_queue
                .poll_timeout()
                .into_iter()
                .chain(self.feedback.deadline())
                .chain(self.timeline.selection_deadline)
                .chain(
                    self.subscribers
                        .values()
                        .filter_map(|handler| handler.data_sender.deadline()),
                )
                .min();
            tokio::select! {
                signal=self.signal_receiver.recv()=>match signal {
                    Some(SourceCommand::Stop{writer,..})=>{
                        self.data_receiver.close();
                        drop(writer);
                        while let Some(frame)=self.data_receiver.recv().await{self.ingest(frame.frame)?;}
                        break;
                    }
                    None=>return Err(StreamCenterError::Closed),
                    Some(SourceCommand::Subscriptions { responder, _permit }) => {
                        if !responder.is_closed() {
                            let _ = responder.send(self.subscription_list());
                        }
                    }
                    Some(SourceCommand::Describe{preferred_layer,responder,_permit})=>{
                        if !responder.is_closed(){
                            let _=responder.send(self.describe(preferred_layer.as_deref()));
                        }
                    }
                    Some(SourceCommand::Unsubscribe{id,..})=>{
                        if let Some(handler) = self.remove_subscriber(id, None) {
                            self.obs.on_subscriber_left(id, &self.subscribers);
                            drop(handler);
                        }
                    }
                    Some(SourceCommand::Subscribe{pending,_permit})=>{
                        if pending.responder.is_closed(){continue}
                        let crate::stream_center::NewSubscription{request,center,ticket,responder}=*pending;
                        let result=self.subscribe(request,center,ticket);
                        let _=responder.send(result);
                    }
                    Some(SourceCommand::Validate { subscribe_id, audio, video, responder, _permit }) => {
                        let result = self.subscribers.get(&subscribe_id)
                            .ok_or(StreamCenterError::SubscriberNotFound(subscribe_id))
                            .and_then(|handler| {
                                if !video && handler.options.preferred_layer().is_some() {
                                    return Err(StreamCenterError::TrackUnavailable);
                                }
                                let plan = handler.negotiation.as_ref().ok_or(StreamCenterError::NegotiationStale)?;
                                let layer = &handler.layer_state;
                                plan.validate_subset(audio, video, &self.timeline.snapshot,
                                    layer.active_layer.as_deref(), layer.pending_layer.as_deref())
                            });
                        let _ = responder.send(result);
                    }
                    Some(SourceCommand::SelectLayer { subscribe_id, target_layer, responder, _permit }) => {
                        let res = self.handle_select_layer(subscribe_id, target_layer);
                        let _ = responder.send(res);
                    }
                },
                Some(control) = self.subscriber_control_receiver.recv() => self.on_subscriber_control(control),
                frame = self.data_receiver.recv() => match frame {
                    Some(frame) => self.ingest(frame.frame)?,
                    None => break,
                },
                _ = async { tokio::time::sleep_until(deadline.unwrap().into()).await }, if deadline.is_some() => {
                    let now=tokio::time::Instant::now().into_std();
                    self.on_timer(now);
                    let ready = self.mix_queue.drain_ready(now);
                    self.dispatch(ready)?;
                }
            }
        }
        let pending = self.mix_queue.flush();
        self.dispatch(pending)?;
        self.clean_exit = true;
        Ok(())
    }

    fn dispatch(&mut self, frames: Vec<MediaFrame>) -> StreamCenterResult<()> {
        self.obs.on_mix_queue_dump(&self.mix_queue);
        for frame in frames {
            self.on_media_frame(frame)?;
        }
        Ok(())
    }

    fn ingest(&mut self, frame: MediaFrame) -> StreamCenterResult<()> {
        if frame.is_sequence_header() {
            let changes = self.timeline.changes_decoder(&frame);
            // Config timestamps may be zero. Complete the preceding DTS window before
            // changing decoder state, without discarding another track's buffered data.
            if changes {
                let pending = self.mix_queue.flush_before_config(&frame);
                self.dispatch(pending)?;
            }
        } else if frame.is_audio() || frame.is_video() {
            let now = tokio::time::Instant::now().into_std();
            self.mix_queue.push(frame, now)?;
            let ready = self.mix_queue.drain_ready(now);
            self.dispatch(ready)?;
            return Ok(());
        }
        self.on_media_frame(frame)
    }

    /// Record the actual removal once, before the ownership guard acknowledges
    /// cleanup. Unpublished invalidates any children still held at source exit.
    fn remove_subscriber(
        &mut self,
        id: SubscriptionId,
        eviction: Option<DeliveryError>,
    ) -> Option<SubscribeHandler> {
        let handler = self.subscribers.remove(&id)?;
        let reason = match eviction {
            None => SubscriptionEnd::Released,
            Some(DeliveryError::FrameTooLarge) => SubscriptionEnd::FrameTooLarge,
            Some(DeliveryError::Overloaded) => SubscriptionEnd::Overloaded,
            Some(DeliveryError::RecoveryTimeout) => SubscriptionEnd::RecoveryTimeout,
            Some(DeliveryError::MissingVideoDependency) => SubscriptionEnd::MissingVideoDependency,
        };
        self.commit_subscriptions(|commit, count| {
            commit.unsubscribed(&self.key, id, reason, count)
        });
        Some(handler)
    }

    fn remove_subscribers(
        &mut self,
        removed: Vec<(SubscriptionId, Option<DeliveryError>)>,
    ) -> Vec<(SubscribeHandler, Option<DeliveryError>)> {
        if removed.is_empty() {
            return Vec::new();
        }
        let mut handlers = Vec::with_capacity(removed.len());
        for (id, eviction) in removed {
            if let Some(handler) = self.remove_subscriber(id, eviction) {
                handlers.push((handler, eviction));
            }
        }
        handlers
    }

    fn emit_removed_subscribers(&self, removed: &[(SubscribeHandler, Option<DeliveryError>)]) {
        for (handler, eviction) in removed {
            match eviction {
                Some(reason) => self.obs.on_subscriber_kicked(
                    handler.id,
                    &handler.play_protocol,
                    handler.endpoint.session_id.as_deref(),
                    *reason,
                ),
                None => self.obs.emit_subscriber_left(handler.id),
            }
        }
    }

    fn on_timer(&mut self, now: Instant) {
        if self.timeline.expire_primary(now) {
            self.commit_tracks();
        }
        let mut removed_ids = Vec::new();
        for (&id, handler) in &mut self.subscribers {
            match handler.data_sender.expire(now) {
                SubscriberRetention::Keep => {}
                SubscriberRetention::Disconnected => removed_ids.push((id, None)),
                SubscriberRetention::Evicted(reason) => removed_ids.push((id, Some(reason))),
            }
        }
        if !removed_ids.is_empty() {
            let removed_handlers = self.remove_subscribers(removed_ids);
            self.obs.refresh_topology(&self.subscribers);
            self.emit_removed_subscribers(&removed_handlers);
            drop(removed_handlers);
        }
        self.request_recovery();
        self.retry_feedback(now);
    }

    fn on_media_frame(&mut self, frame: MediaFrame) -> StreamCenterResult<()> {
        let now = tokio::time::Instant::now().into_std();
        self.sequence += 1;
        let update = self.timeline.record(&frame, now);
        if let Some(metadata) = self.timeline.synthesize_metadata() {
            self.obs.on_synthesized_metadata(metadata);
        }
        self.timeline.fit_cache(&mut self.cache);
        let update = match update {
            Ok(update) => update,
            Err(reason) => {
                self.obs.on_frame_dropped(reason, self.sequence);
                return Ok(());
            }
        };
        if self.timeline.commit(update, now) {
            self.commit_tracks();
        }
        if frame.is_video_key_frame() {
            self.feedback.received(frame.video_layer());
        }
        if frame
            .video_layer()
            .is_none_or(|rid| Some(rid) == self.timeline.primary_rid())
        {
            self.obs.on_frame_arrived(&frame, now);
        }
        let ingest_q_len = self.data_receiver.len();
        let ingest_q_cap = self.data_receiver.max_capacity();
        let sub_max_backlog = || {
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
            return Ok(());
        }
        let mut pending_pli_layers = Vec::new();
        let mut removed_ids = Vec::new();
        for (&id, handler) in &mut self.subscribers {
            handler.sequence = self.sequence;
            match handler.forward(
                &self.key.stream_id,
                &frame,
                &self.timeline,
                now,
                &mut pending_pli_layers,
            ) {
                SubscriberRetention::Keep => {}
                SubscriberRetention::Disconnected => removed_ids.push((id, None)),
                SubscriberRetention::Evicted(reason) => removed_ids.push((id, Some(reason))),
            }
        }
        let removed_handlers = self.remove_subscribers(removed_ids);
        for rid in pending_pli_layers {
            self.request_keyframe(Some(rid));
        }
        if self
            .obs
            .should_refresh_topology(now, !removed_handlers.is_empty())
        {
            self.obs.refresh_topology(&self.subscribers);
        }
        self.emit_removed_subscribers(&removed_handlers);
        drop(removed_handlers);
        self.request_recovery();
        Ok(())
    }
}
impl Drop for StreamSource {
    fn drop(&mut self) {
        self.data_hub.close();
        if !self.clean_exit {
            for handler in self.subscribers.values_mut() {
                handler.data_sender.failed();
                handler.owner.fail();
            }
        }
    }
}
