//! Describe and Subscribe execute at one serialized source position. The
//! original reply sender travels with the command through both mailboxes.
use super::{PlayStat, StreamSource, SubscribeHandler, SubscriberLayerState};
use crate::{
    delivery::{self, ReplayCursor},
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        Registration, ResourceOwner, StreamDescription, SubscribeCondition, SubscribeRequest,
        Subscription,
    },
    stream_center::{CleanupTicket, Dispatch},
};
use std::sync::{Arc, Weak};
use stream_types::{SubscriptionId, TrackState};

impl StreamSource {
    pub(super) fn describe(
        &self,
        preferred_layer: Option<&str>,
    ) -> StreamCenterResult<(StreamDescription, tokio::sync::OwnedSemaphorePermit)> {
        let view = self
            .timeline
            .select(preferred_layer, tokio::time::Instant::now().into_std())?;
        // Retain the charge in the oneshot itself. Cancelling the waiter
        // before or after send therefore releases the same permit exactly once.
        let bytes = (64 * 1024usize)
            .saturating_add(view.video.video_config_bytes())
            .saturating_add(view.shared.audio_config_bytes());
        let charge = self
            .reply_bytes
            .clone()
            .try_acquire_many_owned(
                u32::try_from(bytes).map_err(|_| StreamCenterError::RequestTooLarge)?,
            )
            .map_err(|_| StreamCenterError::Busy)?;
        let snapshot = view.snapshot();
        Ok((
            StreamDescription {
                has_video: snapshot.video != TrackState::Absent,
                has_audio: snapshot.audio != TrackState::Absent,
                snapshot,
                selected_layer: view.rid.map(str::to_owned),
                publish_protocol: self.request.protocol.clone(),
                publisher_endpoint: self.request.endpoint.clone(),
                publisher_attributes: self.request.attributes.clone(),
                track_ids: self.request.track_ids.clone(),
                stream_id: self.key.stream_id.clone(),
                publish_start_time: self.publish_start_time,
                subscriber_count: self.subscribers.len(),
                #[cfg(any(test, feature = "test-support"))]
                subscribers: self
                    .subscribers
                    .iter()
                    .map(|(id, h)| (*id, h.into()))
                    .collect(),
                video_config: view.video.video_config.clone(),
                audio_config: view
                    .shared
                    .audio_config
                    .as_ref()
                    .map(|(config, _)| config.clone()),
            },
            charge,
        ))
    }

    pub(super) fn subscribe(
        &mut self,
        request: SubscribeRequest,
        center: Weak<Dispatch>,
        ticket: Arc<CleanupTicket>,
    ) -> StreamCenterResult<Subscription> {
        let key = self.key().clone();
        let (options, negotiation) = match request.condition {
            SubscribeCondition::Current(_, options) => (options, None),
            SubscribeCondition::SamePublication(expected, options) if expected == key => {
                (options, None)
            }
            SubscribeCondition::Negotiated(snapshot, plan) if snapshot.key == key => {
                (plan.options(), Some(*snapshot))
            }
            _ => return Err(StreamCenterError::PublicationChanged),
        };
        let now = tokio::time::Instant::now().into_std();
        let view = if !options.tracks().video() {
            self.timeline.view(None)
        } else {
            match self.timeline.select(options.preferred_layer(), now) {
                Err(StreamCenterError::InvalidLayer(_)) if negotiation.is_some() => {
                    return Err(StreamCenterError::NegotiationStale);
                }
                result => result?,
            }
        };
        let snapshot = view.snapshot();
        let rid = view.rid.map(str::to_owned);
        if let Some(plan) = &negotiation {
            plan.validate(&snapshot, view.rid)?;
        }
        let mut replay = ReplayCursor::new(self.sequence);
        view.replay(&options, &mut replay)?;
        let started = replay.has_keyframe();
        let video = options.tracks().video() && snapshot.video != TrackState::Absent;
        let announced_video = video && (rid.is_some() || snapshot.video.codec().is_some());
        let (data_sender, frames) = delivery::channel(
            request
                .delivery
                .unwrap_or_else(|| delivery::default_policy(&request.protocol)),
            video,
            announced_video,
            replay,
            &self.media,
            now,
        )?;
        let id = SubscriptionId::from(uuid::Uuid::now_v7());
        let registration = Registration {
            key,
            id,
            center: center.clone(),
            cleanup_center: center,
            lifetime: ticket.lifetime.clone(),
            ticket: Arc::downgrade(&ticket),
            data_hub: self.data_hub.clone(),
        };
        let handler = SubscribeHandler {
            owner: ResourceOwner::new(ticket),
            events: self.obs.events.clone(),
            id,
            sequence: self.sequence,
            endpoint: request.endpoint,
            #[cfg(any(test, feature = "test-support"))]
            attributes: request.attributes,
            play_protocol: request.protocol,
            layer_state: SubscriberLayerState {
                preferred_layer: options.preferred_layer().map(str::to_owned),
                active_layer: rid.clone().filter(|_| started),
                pending_layer: rid.clone().filter(|_| !started),
                codec: rid.as_ref().and_then(|_| snapshot.video.codec()),
                ..Default::default()
            },
            options,
            negotiation,
            data_sender,
            stat: PlayStat {
                joined_at: now,
                first_key_frame_sent: started,
                ..Default::default()
            },
        };
        self.subscribers.insert(id, handler);
        let joined = &self.subscribers[&id];
        self.events.subscribed(
            &self.key,
            id,
            (&joined.play_protocol).into(),
            self.subscribers.len(),
        );
        self.obs.on_subscriber_joined(
            id,
            &joined.play_protocol,
            &joined.endpoint,
            &self.subscribers,
        );
        if announced_video && !started {
            self.request_keyframe(rid.clone());
        }
        let data_rx = self
            .data_hub
            .subscribe(id, crate::events::SlowDataSubscriberPolicy::default());
        Ok(Subscription {
            publication_trace: self.obs.publication_trace.clone(),
            registration,
            frames,
            data_rx,
            prefer_data_next: false,
            data_closed: false,
            control: self.subscriber_control_sender.clone(),
            tracks: self.observe_tracks(),
            snapshot,
            selected_layer: rid,
            available_layers: if self.request.track_ids.simulcast_rids.is_empty() {
                let layers = self.timeline.layers.ordered();
                if layers.len() > 1 { layers } else { Vec::new() }
            } else {
                self.request.track_ids.simulcast_rids.clone()
            },
        })
    }
}
