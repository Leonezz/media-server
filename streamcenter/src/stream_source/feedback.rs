//! At most one pending request per layer. Only accepted requests cool down.
use super::{KEYFRAME_REQUEST_COOLDOWN, StreamSource};
use crate::control::StreamControl;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

#[derive(Debug, Default)]
pub(super) struct Feedback {
    pending: HashMap<Option<String>, Instant>,
    cooldown: HashMap<Option<String>, Instant>,
}
impl Feedback {
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.values().copied().min()
    }
    pub(super) fn received(&mut self, rid: Option<&str>) {
        self.pending.remove(&rid.map(str::to_owned));
        if rid.is_some() {
            self.pending.remove(&None);
        }
    }
}

impl StreamSource {
    pub(super) fn on_subscriber_control(&mut self, control: StreamControl) {
        self.request_keyframe(match control {
            StreamControl::RequestKeyFrame => None,
            StreamControl::RequestLayerKeyFrame { layer_id }
                if self.timeline.layers.id(&layer_id).is_some() =>
            {
                Some(layer_id)
            }
            StreamControl::RequestLayerKeyFrame { .. } => return,
        });
    }
    pub(super) fn request_keyframe(&mut self, rid: Option<String>) {
        if self.publisher_control_sender.is_closed() {
            return;
        }
        self.feedback
            .cooldown
            .retain(|_, due| *due > tokio::time::Instant::now().into_std());
        if self.feedback.cooldown.len() + self.feedback.pending.len() >= 64
            && !self.feedback.cooldown.contains_key(&rid)
        {
            return;
        }
        let now = tokio::time::Instant::now().into_std();
        if self.feedback.pending.contains_key(&rid) {
            self.obs.on_keyframe_request(true);
            return;
        }
        if let Some(due) = self
            .feedback
            .cooldown
            .get(&rid)
            .copied()
            .filter(|due| *due > now)
        {
            self.feedback.pending.insert(rid, due);
            self.obs.on_keyframe_request(true);
            return;
        }
        self.submit_feedback(rid, now);
    }
    fn submit_feedback(&mut self, rid: Option<String>, now: Instant) {
        let control = match rid.clone() {
            None => StreamControl::RequestKeyFrame,
            Some(layer_id) => StreamControl::RequestLayerKeyFrame { layer_id },
        };
        match self.publisher_control_sender.try_send(control) {
            Ok(()) => {
                self.feedback
                    .cooldown
                    .insert(rid, now + KEYFRAME_REQUEST_COOLDOWN);
                self.obs.on_keyframe_request(false);
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.feedback
                    .pending
                    .insert(rid, now + Duration::from_millis(25));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => self.feedback.pending.clear(),
        }
    }
    pub(super) fn retry_feedback(&mut self, now: Instant) {
        let due: Vec<_> = self
            .feedback
            .pending
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(rid, _)| rid.clone())
            .collect();
        for rid in due {
            self.feedback.pending.remove(&rid);
            self.submit_feedback(rid, now);
        }
    }
    pub(super) fn request_recovery(&mut self) {
        let requests: Vec<_> = self
            .subscribers
            .values()
            .filter(|h| h.data_sender.take_feedback())
            .map(|h| {
                h.layer_state
                    .active_layer
                    .clone()
                    .or_else(|| h.layer_state.pending_layer.clone())
            })
            .collect();
        for rid in requests {
            self.request_keyframe(rid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        events::{IngressSender, PublishRequest},
        obs::StreamCenterObs,
        stream_source::PublishProtocol,
    };
    use std::sync::Arc;
    use stream_types::StreamIdentifier;
    use tokio::sync::Semaphore;

    #[tokio::test(start_paused = true)]
    async fn full_control_queue_retries_once_then_cools_down_until_a_matching_keyframe() {
        let request = PublishRequest::new(
            PublishProtocol::WebRTC,
            StreamIdentifier::new("live".into(), "feedback".into()).unwrap(),
        );
        let (_, obs) = StreamCenterObs::register(
            &observability::ObservabilityHub::noop(),
            &request.stream_id,
            &request.protocol,
            &request.endpoint,
        );
        let (control, mut replies) = mpsc::channel(1);
        control.try_send(StreamControl::RequestKeyFrame).unwrap();
        let mut source = StreamSource::new(
            request,
            Vec::new(),
            IngressSender::channel().1,
            crate::events::DataChannelHub::new(),
            mpsc::channel(1).1,
            control,
            obs,
            media_event_dispatch::Reporter::default(),
            crate::delivery::MediaPools::new(1024),
            Arc::new(Semaphore::new(1024)),
        );
        let layer = Some("low".to_owned());
        source.request_keyframe(layer.clone());
        source.request_keyframe(layer.clone());
        assert_eq!(source.feedback.pending.len(), 1);
        assert!(source.feedback.cooldown.is_empty());
        assert_eq!(replies.try_recv().unwrap(), StreamControl::RequestKeyFrame);
        tokio::time::advance(Duration::from_millis(25)).await;
        source.retry_feedback(tokio::time::Instant::now().into_std());
        assert_eq!(
            replies.try_recv().unwrap(),
            StreamControl::RequestLayerKeyFrame {
                layer_id: "low".into()
            }
        );
        source.request_keyframe(layer.clone());
        assert!(source.feedback.pending.contains_key(&layer));
        source.feedback.received(Some("high"));
        assert!(source.feedback.pending.contains_key(&layer));
        source.feedback.received(Some("low"));
        tokio::time::advance(KEYFRAME_REQUEST_COOLDOWN).await;
        source.retry_feedback(tokio::time::Instant::now().into_std());
        assert!(replies.try_recv().is_err());
        drop(replies);
        source.request_keyframe(layer);
        assert!(source.feedback.pending.is_empty());
    }
}
