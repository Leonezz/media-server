//! Route operations into each source's FIFO before waiting for its response.
//! The registry stays available to other publications during replay and lookup.
use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{Arc, Mutex},
};

use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::{StreamCenter, StreamSourceHandles};
use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        EndpointInfo, LayerSelectionResult, MediaReceiver, StreamDescription, SubscribeResponse,
        TrackState,
    },
    signal::StreamSignal,
    stream_source::{
        ParsedContext, PlayProtocol, StreamIdentifier, SubscribeHandler, SubscriberLayerState,
    },
};

const MAX_PENDING_REPLIES: usize = 256;

fn busy() -> StreamCenterError {
    io::Error::new(io::ErrorKind::WouldBlock, "stream control queue full").into()
}

type Reply = oneshot::Sender<StreamCenterResult<()>>;

#[derive(Debug)]
struct Removal {
    uuid: Uuid,
    result_sender: Option<Reply>,
}

#[derive(Debug, Default, Clone)]
pub(super) struct Removals(Arc<Mutex<VecDeque<Removal>>>);

impl Removals {
    fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }

    // Exactly one waiter per congested publication. Leave the head in place
    // until the source accepts it so a later Describe cannot skip a removal.
    async fn drain(self, signals: mpsc::Sender<StreamSignal>) {
        loop {
            let permit = signals.reserve().await;
            let mut queue = self.0.lock().unwrap();
            let Removal {
                uuid,
                result_sender,
            } = queue.pop_front().expect("one removal per wait");
            match permit {
                Ok(permit) => permit.send(StreamSignal::Unsubscribe {
                    uuid,
                    result_sender,
                }),
                Err(_) => {
                    if let Some(reply) = result_sender {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
            if queue.is_empty() {
                return;
            }
        }
    }
}

impl StreamSourceHandles {
    fn reserve_reply(
        &self,
        id: &StreamIdentifier,
        pending: usize,
    ) -> StreamCenterResult<mpsc::Permit<'_, StreamSignal>> {
        if pending >= MAX_PENDING_REPLIES {
            return Err(busy());
        }
        self.reserve(id)
    }

    fn reserve(&self, id: &StreamIdentifier) -> StreamCenterResult<mpsc::Permit<'_, StreamSignal>> {
        if !self.removals.is_empty() {
            return Err(busy());
        }
        // Leave the final slot for Unsubscribe / Stop, which cannot be shed.
        match self.signal_sender.try_reserve() {
            Ok(permit) if self.signal_sender.capacity() > 0 => Ok(permit),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(StreamCenterError::StreamNotFound(id.clone()))
            }
            _ => Err(busy()),
        }
    }
}

impl StreamCenter {
    pub(super) fn process_unsubscribe_event(
        &mut self,
        uuid: Uuid,
        stream_id: StreamIdentifier,
        result_sender: Option<Reply>,
    ) {
        let Some(stream) = self.streams.get(&stream_id) else {
            if let Some(reply) = result_sender {
                let _ = reply.send(Ok(()));
            }
            return;
        };
        let mut queue = stream.removals.0.lock().unwrap();
        if queue.is_empty() {
            match stream.signal_sender.try_reserve() {
                Ok(permit) => {
                    permit.send(StreamSignal::Unsubscribe {
                        uuid,
                        result_sender,
                    });
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    if let Some(reply) = result_sender {
                        let _ = reply.send(Ok(()));
                    }
                    return;
                }
                Err(mpsc::error::TrySendError::Full(_)) => {}
            }
        }
        // Automatic removals come once per live MediaReceiver. No new
        // subscriptions are admitted to the source while its queue is backed up.
        if queue.len() >= stream.signal_sender.max_capacity()
            && let Some(reply) = result_sender
        {
            let _ = reply.send(Err(busy()));
            return;
        }
        queue.push_back(Removal {
            uuid,
            result_sender,
        });
        if queue.len() == 1 {
            self.replies
                .spawn(stream.removals.clone().drain(stream.signal_sender.clone()));
        }
    }

    pub(super) fn process_select_layer_event(
        &self,
        stream_id: &StreamIdentifier,
        subscribe_id: Uuid,
        target_layer: Option<String>,
        result_sender: oneshot::Sender<StreamCenterResult<LayerSelectionResult>>,
    ) {
        let Some(stream) = self.streams.get(stream_id) else {
            let _ = result_sender.send(Err(StreamCenterError::StreamNotFound(stream_id.clone())));
            return;
        };
        match stream.reserve(stream_id) {
            Ok(permit) => permit.send(StreamSignal::SelectLayer {
                subscribe_id,
                target_layer,
                responder: result_sender,
            }),
            Err(error) => {
                let _ = result_sender.send(Err(error));
            }
        }
    }

    pub(super) fn process_describe_event(
        &mut self,
        stream_id: StreamIdentifier,
        mut result_sender: oneshot::Sender<StreamCenterResult<StreamDescription>>,
    ) {
        let Some(stream) = self.streams.get(&stream_id) else {
            let _ = result_sender.send(Err(StreamCenterError::StreamNotFound(stream_id)));
            return;
        };
        let permit = match stream.reserve_reply(&stream_id, self.replies.len()) {
            Ok(permit) => permit,
            Err(error) => {
                let _ = result_sender.send(Err(error));
                return;
            }
        };
        let (responder, ready) = oneshot::channel();
        permit.send(StreamSignal::Describe { responder });
        let publish_protocol = stream.publish_protocol.clone();
        let publisher_endpoint = stream.publisher_endpoint.clone();
        let track_ids = stream.track_ids.clone();
        let publish_start_time = stream.publish_start_time;
        self.replies.spawn(async move {
            let info = tokio::select! {
                _ = result_sender.closed() => return,
                result = ready => result,
            };
            let result = info
                .map(|info| StreamDescription {
                    has_video: info.snapshot.video != TrackState::Absent,
                    has_audio: info.snapshot.audio != TrackState::Absent,
                    snapshot: info.snapshot,
                    publish_protocol,
                    publisher_endpoint,
                    track_ids,
                    stream_id: stream_id.clone(),
                    video_config: info.video_config,
                    audio_config: info.audio_config,
                    publish_start_time,
                    subscribers: info.subscribers,
                })
                .map_err(|_| StreamCenterError::StreamNotFound(stream_id));
            let _ = result_sender.send(result);
        });
    }

    pub(super) fn process_subscribe_event(
        &mut self,
        stream_id: StreamIdentifier,
        protocol: PlayProtocol,
        endpoint: EndpointInfo,
        mut result_sender: oneshot::Sender<StreamCenterResult<SubscribeResponse>>,
        context: HashMap<String, String>,
    ) {
        let Some(stream) = self.streams.get(&stream_id) else {
            let _ = result_sender.send(Err(StreamCenterError::StreamNotFound(stream_id)));
            return;
        };
        let parsed_context = ParsedContext::from(&context);
        let available_layers = stream.track_ids.simulcast_rids.clone();
        if let Some(layer) = &parsed_context.preferred_layer
            && !available_layers.is_empty()
            && !available_layers.contains(layer)
        {
            let _ = result_sender.send(Err(StreamCenterError::InvalidLayer(layer.clone())));
            return;
        }
        let permit = match stream.reserve_reply(&stream_id, self.replies.len()) {
            Ok(permit) => permit,
            Err(error) => {
                let _ = result_sender.send(Err(error));
                return;
            }
        };
        let (tx, rx) = mpsc::channel(100_000);
        let id = Uuid::now_v7();
        let media_receiver = MediaReceiver {
            inner: rx,
            center: self.event_sender.downgrade(),
            id,
            stream_id: stream_id.clone(),
        };
        let handler = SubscribeHandler {
            id,
            endpoint,
            context,
            play_protocol: protocol,
            layer_state: SubscriberLayerState {
                preferred_layer: parsed_context.preferred_layer.clone(),
                ..Default::default()
            },
            parsed_context,
            data_sender: tx,
            stat: Default::default(),
        };
        let (responder, ready) = oneshot::channel();
        permit.send(StreamSignal::Subscribe {
            handler: Box::new(handler),
            responder,
        });
        let control_sender = stream.subscriber_control_sender.clone();
        self.replies.spawn(async move {
            let result = tokio::select! {
                // Dropping the receiver enqueues Unsubscribe behind Subscribe.
                _ = result_sender.closed() => return,
                reply = ready => reply.unwrap_or(Err(StreamCenterError::StreamNotFound(stream_id))),
            };
            let response = result.map(|(snapshot, selected_layer)| SubscribeResponse {
                subscribe_id: id,
                has_audio: snapshot.audio != TrackState::Absent,
                has_video: snapshot.video != TrackState::Absent,
                snapshot,
                available_layers,
                selected_layer,
                media_receiver,
                control_sender,
            });
            let _ = result_sender.send(response);
        });
    }
}
