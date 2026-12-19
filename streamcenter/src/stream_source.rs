use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use tokio::sync::{Semaphore, mpsc};

use stream_types::StreamIdentifier;

use crate::{
    control::StreamControl,
    delivery::{Account, MediaBudget},
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        IngressFrame, LayerSelectionResult, PublicationKey, PublishRequest, SubscriptionId,
        TrackSnapshot,
    },
    gop::MediaFrame,
    mix_queue::MixQueue,
    obs::StreamSourceObs,
    stream_center::SourceCommand,
};

mod feedback;
mod registration;
mod replay;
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
    Custom(String),
}

#[derive(Debug)]
pub(crate) struct StreamSource {
    pub(crate) identifier: StreamIdentifier,
    pub(crate) publish_start_time: SystemTime,

    request: PublishRequest,
    data_receiver: mpsc::Receiver<IngressFrame>,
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
        data_receiver: mpsc::Receiver<IngressFrame>,
        signal_receiver: mpsc::Receiver<SourceCommand>,
        publisher_control_sender: mpsc::Sender<StreamControl>,
        obs: StreamSourceObs,
        pools: crate::delivery::MediaPools,
        reply_bytes: Arc<Semaphore>,
        limits: crate::stream_center::CenterLimits,
    ) -> Self {
        let (subscriber_control_sender, subscriber_control_receiver) = mpsc::channel(64);
        let mut timeline = Timeline::new(
            TrackSnapshot::published(&request.track_ids),
            limits.gop_max_duration_ms,
            limits.gop_max_frames,
            limits.simulcast_gop_max_frames,
        );
        timeline
            .layers
            .declare(request.track_ids.simulcast_rids.clone());
        let media = MediaBudget::new(pools.delivery);
        Self {
            identifier: request.stream_id.clone(),
            request,
            sequence: 0,
            clean_exit: false,
            cache: MediaBudget::new(pools.cache).account(),
            reply_bytes,
            media,
            publish_start_time: SystemTime::now(),
            data_receiver,
            subscribers: HashMap::new(),
            timeline,
            signal_receiver,
            subscriber_control_sender,
            subscriber_control_receiver,
            publisher_control_sender,
            feedback: Default::default(),
            mix_queue: MixQueue::new(
                limits.mix_queue_capacity,
                limits.mix_queue_pure_av_max_frames,
            )
            .with_drain_timeout(limits.mix_queue_drain_timeout)
            .with_av_sync_tolerance(limits.mix_queue_av_sync_tolerance),
            obs,
        }
    }

    pub fn key(&self) -> PublicationKey {
        PublicationKey {
            stream_id: self.identifier.clone(),
            id: self.timeline.snapshot.publication_id,
        }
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
                    Some(SourceCommand::Describe{preferred_layer,responder,_permit})=>{
                        if !responder.is_closed(){
                            let _=responder.send(self.describe(preferred_layer.as_deref()));
                        }
                    }
                    Some(SourceCommand::Unsubscribe{id,_ticket})=>{
                        if self.subscribers.remove(&id).is_some(){self.obs.on_subscriber_left(id,&self.subscribers);}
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

    fn on_timer(&mut self, now: Instant) {
        let mut evicted = Vec::new();
        self.subscribers.retain(|&id, handler| {
            let keep = handler.data_sender.expire(now);
            if !keep {
                evicted.push((
                    id,
                    handler.play_protocol.clone(),
                    handler.endpoint.session_id.clone(),
                ));
            }
            keep
        });
        for (id, proto, sid) in evicted {
            self.obs
                .on_subscriber_kicked(id, "expired", &proto, sid.as_deref(), &self.subscribers);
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
        if frame.is_video_key_frame() {
            self.feedback.received(frame.video_layer());
        }
        if update.primary {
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
        let mut evicted = Vec::new();
        self.subscribers.retain(|&id, handler| {
            handler.sequence = self.sequence;
            let keep = handler.forward(
                &self.identifier,
                &frame,
                &self.timeline,
                &update,
                now,
                &mut pending_pli_layers,
            );
            if !keep {
                evicted.push((
                    id,
                    handler.play_protocol.clone(),
                    handler.endpoint.session_id.clone(),
                ));
            }
            keep
        });
        for rid in pending_pli_layers {
            self.request_keyframe(Some(rid));
        }
        let had_eviction = !evicted.is_empty();
        for (id, proto, sid) in evicted {
            self.obs.on_subscriber_kicked(
                id,
                "send_fail",
                &proto,
                sid.as_deref(),
                &self.subscribers,
            );
        }
        if self.obs.should_refresh_topology(now, had_eviction) {
            self.obs.refresh_topology(&self.subscribers);
        }
        self.request_recovery();
        Ok(())
    }
}
impl Drop for StreamSource {
    fn drop(&mut self) {
        if !self.clean_exit {
            for handler in self.subscribers.values() {
                handler.data_sender.failed();
                handler.owner.lifetime.finish(false);
            }
        }
    }
}
