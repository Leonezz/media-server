use std::{backtrace::Backtrace, collections::HashMap, time::SystemTime};

use codec_common::{audio::AudioConfig, video::VideoConfig};
use observability::ObservabilityHub;
use tokio::sync::{
    mpsc::{self, UnboundedSender},
    oneshot,
};
use tokio::task::JoinSet;
use uuid::Uuid;

mod requests;

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        EndpointInfo, PublishResponse, StreamCenterEvent, StreamDescription, StreamTrackIds,
        SubscribeResponse, SubscriberInfo, TrackSnapshot,
    },
    obs::StreamCenterObs,
    signal::StreamSignal,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier, StreamSource},
};

#[derive(Debug)]
pub struct StreamSourceDynamicInfo {
    pub snapshot: TrackSnapshot,
    pub subscribers: HashMap<Uuid, SubscriberInfo>,
    pub video_config: Option<VideoConfig>,
    pub audio_config: Option<AudioConfig>,
}

#[derive(Debug)]
struct StreamSourceHandles {
    signal_sender: mpsc::Sender<StreamSignal>,
    removals: requests::Removals,
    subscriber_control_sender: mpsc::Sender<StreamControl>,
    task: tokio_util::task::AbortOnDropHandle<StreamCenterResult<()>>,

    publication_id: Uuid,
    publish_protocol: PublishProtocol,
    publisher_endpoint: EndpointInfo,
    track_ids: StreamTrackIds,
    publish_start_time: SystemTime,
    obs: StreamCenterObs,
}

#[derive(Debug)]
pub struct StreamCenter {
    streams: HashMap<StreamIdentifier, StreamSourceHandles>,
    event_receiver: mpsc::UnboundedReceiver<StreamCenterEvent>,
    event_sender: mpsc::UnboundedSender<StreamCenterEvent>,
    obs_hub: ObservabilityHub,
    replies: JoinSet<()>,
}

impl StreamSourceHandles {
    async fn stop(self, reason: &'static str) {
        let _ = self.signal_sender.send(StreamSignal::Stop).await;
        match self.task.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::error!("stream source failed: {err}"),
            Err(err) => tracing::error!("stream source task failed: {err}"),
        }
        self.obs.close(reason);
    }
}

impl StreamCenter {
    pub fn new() -> Self {
        Self::with_observability(ObservabilityHub::noop())
    }

    pub fn with_observability(obs_hub: ObservabilityHub) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            streams: HashMap::new(),
            event_receiver: rx,
            event_sender: tx,
            obs_hub,
            replies: JoinSet::new(),
        }
    }

    pub fn get_event_sender(&self) -> mpsc::UnboundedSender<StreamCenterEvent> {
        self.event_sender.clone()
    }

    pub async fn run(&mut self) -> StreamCenterResult<()> {
        self.run_until(std::future::pending()).await
    }

    /// Observe shutdown only between events. An in-flight unpublish owns its source
    /// until the source has finished flushing and cannot be cancelled mid-drain.
    pub async fn run_until(&mut self, stop: impl Future<Output = ()>) -> StreamCenterResult<()> {
        tokio::pin!(stop);
        tracing::info!("stream center is running");
        loop {
            let event = tokio::select! {
                biased;
                _ = &mut stop => break,
                Some(result) = self.replies.join_next(), if !self.replies.is_empty() => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "stream reply task failed");
                    }
                    continue;
                }
                event = self.event_receiver.recv() => event,
            };
            let Some(event) = event else { break };
            if let Err(err) = self.process_event(event).await {
                tracing::error!("stream center event failed: {err}");
            }
        }
        self.shutdown().await;
        Ok(())
    }

    /// Stop accepting work, flush already accepted input and join every source.
    pub async fn shutdown(&mut self) {
        self.event_receiver.close();
        while self.event_receiver.try_recv().is_ok() {}
        self.replies.shutdown().await;
        for (_, handles) in self.streams.drain() {
            handles.stop("shutdown").await;
        }
    }

    async fn process_event(&mut self, event: StreamCenterEvent) -> StreamCenterResult<()> {
        tracing::info!("process event: {:?}", event);
        match event {
            StreamCenterEvent::Publish {
                protocol,
                stream_id,
                endpoint,
                track_ids,
                context,
                result_sender,
            } => self.process_publish_event(
                protocol,
                stream_id,
                endpoint,
                *track_ids,
                context,
                result_sender,
            )?,
            StreamCenterEvent::SourceEnded {
                stream_id,
                publication_id,
            } => {
                if let std::collections::hash_map::Entry::Occupied(entry) =
                    self.streams.entry(stream_id)
                    && entry.get().publication_id == publication_id
                {
                    entry.remove().stop("source_ended").await;
                }
            }
            StreamCenterEvent::Unpublish {
                stream_id,
                result_sender,
            } => {
                self.process_unpublish_event(stream_id, result_sender)
                    .await?
            }
            StreamCenterEvent::Subscribe {
                stream_id,
                protocol,
                endpoint,
                result_sender,
                context,
            } => {
                self.process_subscribe_event(stream_id, protocol, endpoint, result_sender, context);
            }
            StreamCenterEvent::Unsubscribe {
                stream_id,
                uuid,
                result_sender,
            } => {
                self.process_unsubscribe_event(uuid, stream_id, result_sender);
            }
            StreamCenterEvent::Describe {
                stream_id,
                result_sender,
            } => {
                self.process_describe_event(stream_id, result_sender);
            }
            StreamCenterEvent::SelectLayer {
                stream_id,
                subscribe_id,
                target_layer,
                result_sender,
            } => {
                self.process_select_layer_event(
                    &stream_id,
                    subscribe_id,
                    target_layer,
                    result_sender,
                );
            }
        }
        Ok(())
    }

    fn process_publish_event(
        &mut self,
        protocol: PublishProtocol,
        stream_id: StreamIdentifier,
        endpoint: EndpointInfo,
        track_ids: StreamTrackIds,
        context: HashMap<String, String>,
        result_sender: oneshot::Sender<StreamCenterResult<PublishResponse>>,
    ) -> StreamCenterResult<()> {
        if self.streams.contains_key(&stream_id) {
            return result_sender
                .send(Err(StreamCenterError::DuplicateStream(stream_id.clone())))
                .map_err(|err| {
                    tracing::error!("deliver publish fail result to caller failed, {:?}", err);
                    StreamCenterError::ChannelSendFailed {
                        backtrace: Backtrace::capture(),
                    }
                });
        }

        let (frame_sender, frame_receiver) = mpsc::channel(256);
        let (signal_sender, signal_receiver) = mpsc::channel(64);
        let (subscriber_control_sender, subscriber_control_receiver) = mpsc::channel(64);
        let (publisher_control_sender, publisher_control_receiver) = mpsc::channel(64);
        let snapshot = TrackSnapshot::published(&track_ids);
        let publication_id = snapshot.publication_id;

        let (center_obs, source_obs) =
            StreamCenterObs::register(&self.obs_hub, &stream_id, &protocol, &endpoint);

        let mut source = StreamSource::new(
            stream_id.clone(),
            frame_receiver,
            signal_receiver,
            subscriber_control_receiver,
            publisher_control_sender,
            snapshot,
            source_obs,
        )
        .with_simulcast_rids(track_ids.simulcast_rids.clone());

        let publish_start_time = source.publish_start_time;
        let center = self.event_sender.downgrade();
        let task = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let result = source.run().await;
            // Even a publisher that disappears without Unpublish must release its name.
            if let Some(center) = center.upgrade() {
                let _ = center.send(StreamCenterEvent::SourceEnded {
                    stream_id: source.identifier.clone(),
                    publication_id,
                });
            }
            result
        }));
        self.streams.insert(
            stream_id.clone(),
            StreamSourceHandles {
                signal_sender,
                removals: Default::default(),
                subscriber_control_sender,
                task,
                publication_id,
                publish_protocol: protocol,
                publisher_endpoint: endpoint,
                track_ids,
                publish_start_time,
                obs: center_obs,
            },
        );

        if result_sender
            .send(Ok(PublishResponse {
                frame_sender,
                control_receiver: publisher_control_receiver,
            }))
            .is_err()
        {
            if let Some(handles) = self.streams.remove(&stream_id) {
                handles.obs.close("publish_cancelled");
            }
            return Ok(());
        }

        tracing::info!(
            "publish new stream success, stream_name: {}, app: {}, context: {:?}. total stream count: {}",
            &stream_id.stream_name,
            &stream_id.app,
            context,
            self.streams.len()
        );

        Ok(())
    }

    async fn process_unpublish_event(
        &mut self,
        stream_id: StreamIdentifier,
        result_sender: oneshot::Sender<StreamCenterResult<()>>,
    ) -> StreamCenterResult<()> {
        let result = if let Some(handles) = self.streams.remove(&stream_id) {
            handles.stop("unpublished").await;
            Ok(())
        } else {
            Err(StreamCenterError::StreamNotFound(stream_id))
        };
        let _ = result_sender.send(result);
        Ok(())
    }

    pub async fn publish(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PublishProtocol,
        stream_id: &StreamIdentifier,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<PublishResponse> {
        Self::publish_with_endpoint(
            stream_center_event_sender,
            protocol,
            stream_id,
            EndpointInfo::from_context(context),
            context,
        )
        .await
    }

    pub async fn publish_with_endpoint(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PublishProtocol,
        stream_id: &StreamIdentifier,
        endpoint: EndpointInfo,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<PublishResponse> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "publish",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );
        stream_center_event_sender
            .send(StreamCenterEvent::Publish {
                protocol,
                stream_id: stream_id.clone(),
                endpoint,
                track_ids: Box::default(),
                context: context.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!(
                    "send publish event to stream center failed, {:?}. stream_name: {}, app: {}",
                    err,
                    stream_id.stream_name,
                    stream_id.app,
                );
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;

        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive publish result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("publish to stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(sender)) => {
                let _ = span.enter();
                tracing::info!("publish to stream center success");
                Ok(sender)
            }
        }
    }

    pub async fn unpublish(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<()> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "unpublish",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Unpublish {
                stream_id: stream_id.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send unpublish event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;

        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to received unpublish result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("stream unpublish from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(())) => {
                let _ = span.enter();
                tracing::info!("unpublish from stream center success");
                Ok(())
            }
        }
    }

    pub async fn subscribe(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PlayProtocol,
        stream_id: &StreamIdentifier,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<SubscribeResponse> {
        Self::subscribe_with_endpoint(
            stream_center_event_sender,
            protocol,
            stream_id,
            EndpointInfo::from_context(context),
            context,
        )
        .await
    }

    pub async fn subscribe_with_endpoint(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        protocol: PlayProtocol,
        stream_id: &StreamIdentifier,
        endpoint: EndpointInfo,
        context: &HashMap<String, String>,
    ) -> StreamCenterResult<SubscribeResponse> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "subscribe",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Subscribe {
                stream_id: stream_id.clone(),
                protocol,
                endpoint,
                context: context.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send subscribe event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;
        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying receive subscribe event");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("subscribe from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(response)) => {
                let _ = span.enter();
                tracing::info!(
                    "subscribe from stream center succeed, reponse: {:?}",
                    response
                );
                Ok(response)
            }
        }
    }

    pub async fn unsubscribe(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        uuid: Uuid,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<()> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "unsubscribe",
            uuid = %uuid,
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Unsubscribe {
                stream_id: stream_id.clone(),
                uuid,
                result_sender: Some(tx),
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send unsubscribe event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;
        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive unsubscribe result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("unsubscribe from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(())) => {
                let _ = span.enter();
                tracing::info!("unsubscribe from stream center success");
                Ok(())
            }
        }
    }

    pub async fn describe(
        stream_center_event_sender: &UnboundedSender<StreamCenterEvent>,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<StreamDescription> {
        let (tx, rx) = oneshot::channel();
        let span = tracing::trace_span!(
            "describe",
            app = stream_id.app,
            stream_name = stream_id.stream_name
        );

        stream_center_event_sender
            .send(StreamCenterEvent::Describe {
                stream_id: stream_id.clone(),
                result_sender: tx,
            })
            .map_err(|err| {
                let _ = span.enter();
                tracing::error!("send describe event to stream center failed: {}", err);
                StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                }
            })?;
        match rx.await {
            Err(_err) => {
                let _ = span.enter();
                tracing::error!("channel closed while trying to receive describe result");
                Err(StreamCenterError::ChannelSendFailed {
                    backtrace: Backtrace::capture(),
                })
            }
            Ok(Err(err)) => {
                let _ = span.enter();
                tracing::error!("describe from stream center failed: {}", err);
                Err(err)
            }
            Ok(Ok(res)) => {
                let _ = span.enter();
                tracing::info!("describe from stream center success: {:?}", res);
                Ok(res)
            }
        }
    }
}

impl Default for StreamCenter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
