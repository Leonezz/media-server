use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};
use stream_types::{EndpointInfo, StreamIdentifier};

use codec_common::{audio::AudioConfig, video::VideoConfig};
use observability::ObservabilityHub;
use tokio::{
    sync::{mpsc, oneshot},
    task::{Id, JoinError, JoinSet},
};

pub(crate) mod handle;
mod requests;

pub use handle::StreamCenterHandle;
pub(crate) use handle::{StreamCenterEvent, request};

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        Publication, PublicationId, PublicationKey, PublishRequest, StreamTrackIds, SubscriberInfo,
        SubscriptionId, TrackSnapshot,
    },
    obs::StreamCenterObs,
    signal::StreamSignal,
    stream_source::{PublishProtocol, StreamSource},
};

#[derive(Debug)]
pub(crate) struct StreamSourceDynamicInfo {
    pub snapshot: TrackSnapshot,
    pub selected_layer: Option<String>,
    pub subscribers: HashMap<SubscriptionId, SubscriberInfo>,
    pub video_config: Option<VideoConfig>,
    pub audio_config: Option<AudioConfig>,
}

type CloseReply = oneshot::Sender<StreamCenterResult<()>>;

#[derive(Debug)]
struct StreamSourceHandles {
    signal_sender: mpsc::Sender<StreamSignal>,
    removals: requests::Removals,
    subscriber_control_sender: mpsc::Sender<StreamControl>,
    task_id: Id,
    clean_exit: Arc<AtomicBool>,
    closing: Vec<CloseReply>,
    publication_id: PublicationId,
    publish_protocol: PublishProtocol,
    publisher_endpoint: EndpointInfo,
    publisher_attributes: stream_types::PublicAttributes,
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
    sources: JoinSet<StreamCenterResult<()>>,
    /// Keep the key outside the task so a panic or abort can be reaped too.
    source_keys: HashMap<Id, PublicationKey>,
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
            sources: JoinSet::new(),
            source_keys: HashMap::new(),
        }
    }

    pub fn handle(&self) -> StreamCenterHandle {
        StreamCenterHandle(self.event_sender.clone())
    }

    pub async fn run(&mut self) -> StreamCenterResult<()> {
        self.run_until(std::future::pending()).await
    }

    pub async fn run_until(&mut self, stop: impl Future<Output = ()>) -> StreamCenterResult<()> {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                Some(result) = self.sources.join_next_with_id(), if !self.sources.is_empty() => {
                    self.finish_source(result, false);
                }
                Some(result) = self.replies.join_next(), if !self.replies.is_empty() => {
                    if let Err(error) = result {
                        tracing::warn!(%error, "stream reply task failed");
                    }
                }
                event = self.event_receiver.recv() => match event {
                    None => break,
                    Some(event) => self.process_event(event),
                },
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
        for handles in self.streams.values() {
            let _ = handles.signal_sender.send(StreamSignal::Stop).await;
        }
        while let Some(result) = self.sources.join_next_with_id().await {
            self.finish_source(result, true);
        }
    }

    fn finish_source(
        &mut self,
        result: Result<(Id, StreamCenterResult<()>), JoinError>,
        shutdown: bool,
    ) {
        let (id, success) = match result {
            Ok((id, Ok(()))) => (id, true),
            Ok((id, Err(error))) => {
                tracing::error!(%error, "stream source failed");
                (id, false)
            }
            Err(error) => {
                tracing::error!(%error, "stream source task failed");
                (error.id(), false)
            }
        };
        let Some(key) = self.source_keys.remove(&id) else {
            return;
        };
        let Entry::Occupied(entry) = self.streams.entry(key.stream_id) else {
            return;
        };
        if entry.get().publication_id != key.id || entry.get().task_id != id {
            return;
        }
        let handles = entry.remove();
        let reason = if !success {
            "source_failed"
        } else if !handles.closing.is_empty() {
            "unpublished"
        } else if shutdown {
            "shutdown"
        } else {
            "source_ended"
        };
        handles.obs.close(reason);
        for reply in handles.closing {
            let _ = reply.send(if success {
                Ok(())
            } else {
                Err(StreamCenterError::SourceFailed)
            });
        }
    }

    fn process_event(&mut self, event: StreamCenterEvent) {
        match event {
            StreamCenterEvent::Publish {
                request,
                result_sender,
            } => {
                self.process_publish_event(request, result_sender);
            }
            StreamCenterEvent::Unpublish {
                key,
                writer,
                result_sender,
            } => {
                // Register the close before releasing the only writer. EOF can
                // then drain accepted frames without racing the close reason.
                if let Some(stream) = self.streams.get_mut(&key.stream_id)
                    && stream.publication_id == key.id
                {
                    stream.closing.push(result_sender);
                } else {
                    let _ = result_sender.send(Ok(()));
                }
                drop(writer);
            }
            StreamCenterEvent::Subscribe {
                request,
                result_sender,
            } => {
                self.process_subscribe_event(request, result_sender);
            }
            StreamCenterEvent::Unsubscribe { key, id } => {
                self.process_unsubscribe_event(id, key);
            }
            StreamCenterEvent::Describe {
                stream_id,
                preferred_layer,
                result_sender,
            } => {
                self.process_describe_event(stream_id, preferred_layer, result_sender);
            }
            StreamCenterEvent::SelectLayer {
                key,
                subscribe_id,
                target_layer,
                result_sender,
            } => {
                self.route_control(key, result_sender, |responder| StreamSignal::SelectLayer {
                    subscribe_id,
                    target_layer,
                    responder,
                });
            }
            StreamCenterEvent::Validate {
                key,
                subscribe_id,
                audio,
                video,
                result_sender,
            } => {
                self.route_control(key, result_sender, |responder| StreamSignal::Validate {
                    subscribe_id,
                    audio,
                    video,
                    responder,
                });
            }
        }
    }

    fn process_publish_event(
        &mut self,
        request: PublishRequest,
        result_sender: oneshot::Sender<StreamCenterResult<Publication>>,
    ) {
        if result_sender.is_closed() {
            return;
        }
        let PublishRequest {
            protocol,
            stream_id,
            endpoint,
            track_ids,
            attributes,
        } = request;
        if self.streams.contains_key(&stream_id) {
            let _ = result_sender.send(Err(StreamCenterError::DuplicateStream(stream_id)));
            return;
        }
        let (frames, frame_receiver) = mpsc::channel(256);
        let (signal_sender, signal_receiver) = mpsc::channel(64);
        let (subscriber_control_sender, subscriber_control_receiver) = mpsc::channel(64);
        let (publisher_control_sender, control) = mpsc::channel(64);
        let snapshot = TrackSnapshot::published(&track_ids);
        let key = PublicationKey {
            stream_id: stream_id.clone(),
            id: snapshot.publication_id,
        };
        let (obs, source_obs) =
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
        let clean_exit = Arc::new(AtomicBool::new(false));
        let completed = clean_exit.clone();
        let task_id = self
            .sources
            .spawn(async move {
                let result = source.run().await;
                // Publish terminal status before dropping the subscriber senders.
                completed.store(result.is_ok(), Ordering::Release);
                result
            })
            .id();
        self.source_keys.insert(task_id, key.clone());
        self.streams.insert(
            stream_id,
            StreamSourceHandles {
                signal_sender,
                removals: Default::default(),
                subscriber_control_sender,
                task_id,
                clean_exit: clean_exit.clone(),
                closing: Vec::new(),
                publication_id: key.id,
                publish_protocol: protocol,
                publisher_endpoint: endpoint,
                publisher_attributes: attributes,
                track_ids,
                publish_start_time,
                obs,
            },
        );

        // A failed send and an unread response both drop the unique ingress
        // sender. The same join path releases the name in either case.
        let _ = result_sender.send(Ok(Publication {
            key,
            center: self.event_sender.downgrade(),
            frames,
            control,
            clean_exit,
        }));
    }
}

impl Default for StreamCenter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
