//! Route operations into each source's FIFO before waiting for its response.
//! The registry stays available to other publications during replay and lookup.
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use stream_types::StreamIdentifier;

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{StreamCenter, StreamSourceHandles};
use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        PublicationKey, Registration, StreamDescription, SubscribeCondition, SubscribeRequest,
        Subscription, SubscriptionId, TrackState,
    },
    signal::StreamSignal,
    stream_source::{SubscribeHandler, SubscriberLayerState},
};

const MAX_PENDING_REPLIES: usize = 256;

#[derive(Debug, Default, Clone)]
pub(super) struct Removals(Arc<Mutex<VecDeque<SubscriptionId>>>);

impl Removals {
    fn is_empty(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }

    // Exactly one waiter per congested publication. Leave the head in place
    // until the source accepts it so a later Describe cannot skip a removal.
    async fn drain(self, signals: mpsc::Sender<StreamSignal>) {
        loop {
            let Ok(permit) = signals.reserve().await else {
                self.0.lock().unwrap().clear();
                return;
            };
            let mut queue = self.0.lock().unwrap();
            let id = queue.pop_front().expect("one removal per wait");
            permit.send(StreamSignal::Unsubscribe(id));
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
            return Err(StreamCenterError::Busy);
        }
        self.reserve(id)
    }

    fn reserve(&self, id: &StreamIdentifier) -> StreamCenterResult<mpsc::Permit<'_, StreamSignal>> {
        if !self.closing.is_empty() {
            return Err(StreamCenterError::StreamNotFound(id.clone()));
        }
        if !self.removals.is_empty() {
            return Err(StreamCenterError::Busy);
        }
        // Leave the final slot for Unsubscribe / Stop, which cannot be shed.
        match self.signal_sender.try_reserve() {
            Ok(permit) if self.signal_sender.capacity() > 0 => Ok(permit),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(StreamCenterError::StreamNotFound(id.clone()))
            }
            _ => Err(StreamCenterError::Busy),
        }
    }
}

impl StreamCenter {
    pub(super) fn process_unsubscribe_event(&mut self, id: SubscriptionId, key: PublicationKey) {
        let Some(stream) = self
            .streams
            .get(&key.stream_id)
            .filter(|s| s.publication_id == key.id && s.closing.is_empty())
        else {
            return;
        };
        let mut queue = stream.removals.0.lock().unwrap();
        if queue.is_empty() {
            match stream.signal_sender.try_reserve() {
                Ok(permit) => {
                    permit.send(StreamSignal::Unsubscribe(id));
                    return;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(_)) => {}
            }
        }
        // Each registration releases at most once. While the FIFO is
        // nonempty no more subscriptions can be admitted on this source.
        queue.push_back(id);
        if queue.len() == 1 {
            self.replies
                .spawn(stream.removals.clone().drain(stream.signal_sender.clone()));
        }
    }

    pub(super) fn route_control<T>(
        &self,
        key: PublicationKey,
        result_sender: oneshot::Sender<StreamCenterResult<T>>,
        signal: impl FnOnce(oneshot::Sender<StreamCenterResult<T>>) -> StreamSignal,
    ) {
        let permit = self
            .streams
            .get(&key.stream_id)
            .ok_or_else(|| StreamCenterError::StreamNotFound(key.stream_id.clone()))
            .and_then(|stream| {
                if stream.publication_id != key.id {
                    return Err(StreamCenterError::PublicationChanged);
                }
                stream.reserve(&key.stream_id)
            });
        match permit {
            Ok(permit) => permit.send(signal(result_sender)),
            Err(err) => {
                let _ = result_sender.send(Err(err));
            }
        }
    }

    pub(super) fn process_describe_event(
        &mut self,
        stream_id: StreamIdentifier,
        preferred_layer: Option<String>,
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
        permit.send(StreamSignal::Describe {
            preferred_layer,
            responder,
        });
        let publish_protocol = stream.publish_protocol.clone();
        let publisher_endpoint = stream.publisher_endpoint.clone();
        let track_ids = stream.track_ids.clone();
        let publisher_attributes = stream.publisher_attributes.clone();
        let publish_start_time = stream.publish_start_time;
        self.replies.spawn(async move {
            let info = tokio::select! {
                _ = result_sender.closed() => return,
                result = ready => result,
            };
            let result = info
                .unwrap_or_else(|_| Err(StreamCenterError::StreamNotFound(stream_id.clone())))
                .map(|info| StreamDescription {
                    has_video: info.snapshot.video != TrackState::Absent,
                    has_audio: info.snapshot.audio != TrackState::Absent,
                    snapshot: info.snapshot,
                    selected_layer: info.selected_layer,
                    publish_protocol,
                    publisher_endpoint,
                    publisher_attributes,
                    track_ids,
                    stream_id,
                    video_config: info.video_config,
                    audio_config: info.audio_config,
                    publish_start_time,
                    subscribers: info.subscribers,
                });
            let _ = result_sender.send(result);
        });
    }

    pub(super) fn process_subscribe_event(
        &mut self,
        request: SubscribeRequest,
        mut result_sender: oneshot::Sender<StreamCenterResult<Subscription>>,
    ) {
        if result_sender.is_closed() {
            return;
        }
        let stream_id = request.stream_id().clone();
        let SubscribeRequest {
            protocol,
            endpoint,
            attributes,
            condition,
        } = request;
        let Some(stream) = self.streams.get(&stream_id) else {
            let _ = result_sender.send(Err(StreamCenterError::StreamNotFound(stream_id)));
            return;
        };
        let key = PublicationKey {
            stream_id: stream_id.clone(),
            id: stream.publication_id,
        };
        let (options, negotiation) = match condition {
            SubscribeCondition::Current(_, options) => (options, None),
            SubscribeCondition::SamePublication(expected, options) if expected == key => {
                (options, None)
            }
            SubscribeCondition::Negotiated(snapshot, plan) if snapshot.key == key => {
                (plan.options(), Some(*snapshot))
            }
            _ => {
                let _ = result_sender.send(Err(StreamCenterError::PublicationChanged));
                return;
            }
        };
        let available_layers = stream.track_ids.simulcast_rids.clone();
        let permit = match stream.reserve_reply(&stream_id, self.replies.len()) {
            Ok(permit) => permit,
            Err(error) => {
                let _ = result_sender.send(Err(error));
                return;
            }
        };
        let (tx, rx) = mpsc::channel(100_000);
        let id = SubscriptionId::new();
        let removed = CancellationToken::new();
        let registration = Registration {
            removed: removed.clone(),
            active: true,
            center: self.event_sender.downgrade(),
            id,
            key,
        };
        let handler = SubscribeHandler {
            _on_remove: removed.drop_guard(),
            id,
            endpoint,
            attributes,
            play_protocol: protocol,
            layer_state: SubscriberLayerState {
                preferred_layer: options.preferred_layer().map(str::to_owned),
                ..Default::default()
            },
            options,
            negotiation,
            data_sender: tx,
            stat: Default::default(),
        };
        let (responder, ready) = oneshot::channel();
        permit.send(StreamSignal::Subscribe {
            handler: Box::new(handler),
            responder,
        });
        let control = stream.subscriber_control_sender.clone();
        let clean_exit = stream.clean_exit.clone();
        self.replies.spawn(async move {
            let result = tokio::select! {
                // Dropping the receiver enqueues Unsubscribe behind Subscribe.
                _ = result_sender.closed() => return,
                reply = ready => reply.unwrap_or(Err(StreamCenterError::StreamNotFound(stream_id))),
            };

            let response = result.map(|(snapshot, selected_layer)| Subscription {
                snapshot,
                available_layers,
                selected_layer,
                registration,
                frames: rx,
                control,
                clean_exit,
                finished: false,
            });
            let _ = result_sender.send(response);
        });
    }
}
