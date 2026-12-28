use std::{
    sync::Weak,
    task::{Context, Poll},
};
use stream_types::{
    EndpointInfo, LayerId, PlaybackOptions, PublicAttributes, PublicationId, PublicationKey,
    StreamIdentifier, SubscriptionId, TrackState,
};

use super::{
    DataChannelHub, IngressSender, NegotiationSnapshot, PublishDataError, ResourceLifetime,
    TimedDataMessage,
};
use crate::{
    delivery::MediaReceiver,
    stream_center::{Cleanup, CleanupTicket, Dispatch},
};
use media_core::delivery::DeliveryPolicy;
use tokio::sync::{mpsc, watch};

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    gop::MediaFrame,
    stream_center::{StreamCenterEvent, request},
    stream_source::{PlayProtocol, PublishProtocol},
};

use super::{
    AppliedTracks, LayerSelectionResult, PrimaryCodecs, StreamTrackIds, SubscribeCondition,
    TrackSnapshot,
};

type Center = Weak<Dispatch>;

#[derive(Debug)]
pub struct PublishRequest {
    pub protocol: PublishProtocol,
    pub stream_id: StreamIdentifier,
    pub endpoint: EndpointInfo,
    pub track_ids: StreamTrackIds,
    pub attributes: PublicAttributes,
}

impl PublishRequest {
    pub fn new(protocol: PublishProtocol, stream_id: StreamIdentifier) -> Self {
        Self {
            protocol,
            stream_id,
            endpoint: Default::default(),
            track_ids: Default::default(),
            attributes: Default::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubscribeRequest {
    pub(crate) protocol: PlayProtocol,
    pub endpoint: EndpointInfo,
    pub attributes: PublicAttributes,
    pub(crate) condition: SubscribeCondition,
    pub(crate) delivery: Option<DeliveryPolicy>,
}

impl SubscribeRequest {
    fn bind(protocol: PlayProtocol, condition: SubscribeCondition) -> Self {
        Self {
            protocol,
            condition,
            delivery: None,
            endpoint: Default::default(),
            attributes: Default::default(),
        }
    }
    pub fn with_delivery(mut self, policy: DeliveryPolicy) -> Self {
        self.delivery = Some(policy);
        self
    }
    pub fn current(
        protocol: PlayProtocol,
        stream: StreamIdentifier,
        options: PlaybackOptions,
    ) -> Self {
        Self::bind(protocol, SubscribeCondition::Current(stream, options))
    }
    pub fn same_publication(
        protocol: PlayProtocol,
        key: PublicationKey,
        options: PlaybackOptions,
    ) -> Self {
        Self::bind(protocol, SubscribeCondition::SamePublication(key, options))
    }
    pub fn negotiated(
        protocol: PlayProtocol,
        snapshot: NegotiationSnapshot,
        options: PlaybackOptions,
        audio: bool,
        video: bool,
    ) -> StreamCenterResult<Self> {
        Ok(Self::bind(protocol, snapshot.bind(options, audio, video)?))
    }
    pub fn stream_id(&self) -> &StreamIdentifier {
        match &self.condition {
            SubscribeCondition::Current(id, _) => id,
            SubscribeCondition::SamePublication(key, _) => &key.stream_id,
            SubscribeCondition::Negotiated(snapshot, _) => &snapshot.key.stream_id,
        }
    }
}

#[derive(thiserror::Error)]
pub enum PublishError {
    #[error("publication queue is full")]
    Full(Box<MediaFrame>),
    #[error("frame exceeds publication budget")]
    FrameTooLarge(Box<MediaFrame>),
    #[error("publication is closed")]
    Closed(Box<MediaFrame>),
}

impl PublishError {
    pub fn reason(&self) -> yams_diagnostics::Reason {
        match self {
            Self::Full(_) => yams_diagnostics::reason!("publication.full"),
            Self::FrameTooLarge(_) => yams_diagnostics::reason!("publication.frame_too_large"),
            Self::Closed(_) => yams_diagnostics::reason!("publication.closed"),
        }
    }
}

// Ownership of rejected frames is returned for retries. Formatting an error
// must never dump their encoded bytes, metadata or codec configuration.
impl std::fmt::Debug for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Read-only state of a single publication. Holding a receiver does not keep
/// the source alive or expose the watch lock to a caller's predicate.
#[derive(Clone, Debug)]
pub struct PublicationTracks(pub(crate) watch::Receiver<AppliedTracks>);

impl PublicationTracks {
    pub fn current(&self) -> Option<AppliedTracks> {
        // A closed timeline must not satisfy a late waiter with its last value.
        self.0.has_changed().ok()?;
        Some(self.0.borrow().clone())
    }

    pub async fn wait_for(
        &self,
        mut accept: impl FnMut(&AppliedTracks) -> bool,
    ) -> Option<AppliedTracks> {
        let mut updates = self.0.clone();
        loop {
            let current = updates.borrow_and_update().clone();
            if updates.has_changed().is_err() {
                return None;
            }
            if accept(&current) {
                return Some(current);
            }
            if updates.changed().await.is_err() {
                return None; // No successor can publish into this receiver.
            }
        }
    }
}

/// Sole owner of the ingress sender. Cancellation or Drop closes ingress by EOF.
#[must_use = "dropping a publication ends the source"]
#[derive(Debug)]
pub struct Publication {
    pub(crate) key: PublicationKey,
    pub(crate) center: Center,
    pub(crate) frames: IngressSender,
    pub(crate) tracks: PublicationTracks,
    pub(crate) data_hub: DataChannelHub,
    pub(crate) lifetime: ResourceLifetime,
    pub(crate) ticket: Weak<CleanupTicket>,
    pub(crate) control: mpsc::Receiver<StreamControl>,
}

impl Publication {
    /// Ingress acceptance precedes mixing and timeline application.
    pub fn observe_tracks(&self) -> PublicationTracks {
        self.tracks.clone()
    }

    pub fn key(&self) -> &PublicationKey {
        &self.key
    }
    pub fn id(&self) -> PublicationId {
        self.key.id
    }
    pub fn is_closed(&self) -> bool {
        self.frames.is_closed()
    }

    pub fn lifetime(&self) -> ResourceLifetime {
        self.lifetime.clone()
    }

    pub async fn recv_control(&mut self) -> Option<StreamControl> {
        self.control.recv().await
    }

    pub fn ignore_control(&mut self) {
        self.control.close();
    }

    /// Fan out a bounded timed DataChannel message without entering `GopQueue` or blocking A/V.
    pub fn send_data_message(&self, msg: TimedDataMessage) -> Result<usize, PublishDataError> {
        self.data_hub.publish(std::time::Instant::now(), msg)
    }

    /// The registry holds the name until it has joined the source and closed its probe.
    pub async fn close(self) -> StreamCenterResult<()> {
        self.lifetime.begin_close();
        self.data_hub.close();
        if let (Some(center), Some(ticket)) = (self.center.upgrade(), self.ticket.upgrade()) {
            center.cleanup(Cleanup::Stop(self.key, self.frames), ticket);
        } else {
            drop(self.frames);
        }
        self.lifetime.released().await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TryRecvError {
    #[error("no frame available yet")]
    Empty,
    #[error("media subscription failed")]
    Failed(#[from] StreamCenterError),
}

impl yams_diagnostics::Diagnostic for TryRecvError {
    fn diagnostic(&self) -> Option<yams_diagnostics::Reason> {
        match self {
            Self::Empty => None,
            Self::Failed(error) => Some(error.reason()),
        }
    }
}

/// One responsibility shared by explicit close, cancelled replies and Drop.
#[derive(Debug)]
pub(crate) struct Registration {
    pub(crate) lifetime: ResourceLifetime,
    pub(crate) key: PublicationKey,
    pub(crate) id: SubscriptionId,
    pub(crate) center: Center,
    pub(crate) cleanup_center: Center,
    pub(crate) ticket: Weak<CleanupTicket>,
    pub(crate) data_hub: DataChannelHub,
}
impl Registration {
    fn remove(&mut self) {
        self.lifetime.begin_close();
        self.data_hub.unsubscribe(self.id);
        if let (Some(ticket), Some(center)) = (
            std::mem::take(&mut self.ticket).upgrade(),
            self.cleanup_center.upgrade(),
        ) {
            center.cleanup(Cleanup::Unsubscribe(self.key.clone(), self.id), ticket);
        }
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.remove();
    }
}

/// A successful fixed selection resolves to exactly the requested RID. An
/// automatic choice may resolve to a RID without pinning future switches.
#[derive(Debug)]
pub(crate) enum RegistrationLayer {
    Auto(Option<String>),
    Fixed(LayerId),
}

impl RegistrationLayer {
    pub(crate) fn resolved(&self) -> Option<&str> {
        match self {
            Self::Auto(rid) => rid.as_deref(),
            Self::Fixed(rid) => Some(rid.as_str()),
        }
    }
}

/// One subscription owns its queue, controls and registration for their entire lifetime.
#[derive(Debug)]
#[must_use = "dropping a subscription unregisters it"]
pub struct Subscription {
    pub(crate) publication_trace: observability::PublicationTrace,
    pub(crate) registration: Registration,
    pub(crate) frames: MediaReceiver,
    pub(crate) data_rx: mpsc::Receiver<TimedDataMessage>,
    pub(crate) prefer_data_next: bool,
    pub(crate) data_closed: bool,
    pub(crate) control: mpsc::Sender<StreamControl>,
    pub(crate) tracks: PublicationTracks,
    pub(crate) snapshot: TrackSnapshot,
    pub(crate) initial_layer: RegistrationLayer,
    pub(crate) available_layers: Vec<String>,
}

impl Subscription {
    pub fn id(&self) -> SubscriptionId {
        self.registration.id
    }
    pub fn publication(&self) -> &PublicationKey {
        &self.registration.key
    }
    pub fn snapshot(&self) -> &TrackSnapshot {
        &self.snapshot
    }
    /// Observe this publication even for tracks excluded by negotiation.
    /// Check the current value first to cover changes since describe. The
    /// predicate never holds the watch lock, and the source owns the sender.
    pub fn wait_for_codecs<F>(
        &self,
        mut accept: F,
    ) -> impl Future<Output = Option<PrimaryCodecs>> + Send + use<F>
    where
        F: FnMut(PrimaryCodecs) -> bool + Send,
    {
        let tracks = self.tracks.clone();
        async move {
            tracks
                .wait_for(|t| accept(t.codecs))
                .await
                .map(|t| t.codecs)
        }
    }
    pub fn has_audio(&self) -> bool {
        self.snapshot.audio != TrackState::Absent
    }
    pub fn has_video(&self) -> bool {
        self.snapshot.video != TrackState::Absent
    }
    /// Apply an accepted subset after the signaling transaction commits.
    /// A failed or cancelled validation must leave the original queue intact.
    pub fn restrict_tracks(&mut self, audio: bool, video: bool) {
        self.frames.restrict_tracks(audio, video);
    }
    /// RID resolved for the registration snapshot, including automatic selection.
    pub fn selected_layer(&self) -> Option<&str> {
        self.initial_layer.resolved()
    }
    /// The fixed target at registration, or None for automatic selection.
    /// Subsequent selections only change the source's live subscriber state.
    pub fn initial_target_layer(&self) -> Option<&str> {
        match &self.initial_layer {
            RegistrationLayer::Auto(_) => None,
            RegistrationLayer::Fixed(rid) => Some(rid.as_str()),
        }
    }
    pub fn available_layers(&self) -> &[String] {
        &self.available_layers
    }
    pub fn delivery_stats(&self) -> super::DeliveryStats {
        self.frames.stats()
    }
    pub fn len(&self) -> usize {
        self.frames.len()
    }
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn lifetime(&self) -> ResourceLifetime {
        self.registration.lifetime.clone()
    }

    pub async fn recv(&mut self) -> StreamCenterResult<Option<MediaFrame>> {
        std::future::poll_fn(|cx| self.poll_recv(cx)).await
    }
    pub async fn recv_many(
        &mut self,
        dst: &mut Vec<MediaFrame>,
        limit: usize,
    ) -> StreamCenterResult<usize> {
        if limit == 0 {
            return Ok(0);
        }
        let Some(frame) = self.recv().await? else {
            return Ok(0);
        };
        dst.push(frame);
        let mut count = 1;
        while count < limit
            && let Some(frame) = self.frames.pop()
        {
            dst.push(frame);
            count += 1;
        }
        Ok(count)
    }
    pub fn try_recv(&mut self) -> Result<Option<MediaFrame>, TryRecvError> {
        self.frames.try_recv()
    }
    pub fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<StreamCenterResult<Option<MediaFrame>>> {
        self.frames.poll_recv(cx)
    }

    /// Receive the next timed DataChannel message on this subscription's sidecar queue.
    pub async fn recv_data(&mut self) -> Option<TimedDataMessage> {
        self.data_rx.recv().await
    }

    pub fn try_recv_data(&mut self) -> Result<TimedDataMessage, mpsc::error::TryRecvError> {
        self.data_rx.try_recv()
    }

    /// Receive either a media frame or a sidecar DataChannel message fairly.
    pub async fn recv_media_or_data(&mut self) -> SubscriptionEvent {
        std::future::poll_fn(|cx| {
            let prefer_data = self.prefer_data_next;
            let poll_data = |this: &mut Self, cx: &mut Context<'_>| {
                if this.data_closed {
                    return None;
                }
                match this.data_rx.poll_recv(cx) {
                    Poll::Ready(Some(msg)) => {
                        this.prefer_data_next = false;
                        Some(SubscriptionEvent::Data(msg))
                    }
                    Poll::Ready(None) => {
                        this.data_closed = true;
                        this.prefer_data_next = false;
                        Some(SubscriptionEvent::DataClosed)
                    }
                    Poll::Pending => None,
                }
            };
            let poll_media = |this: &mut Self, cx: &mut Context<'_>| match this.frames.poll_recv(cx)
            {
                Poll::Ready(res) => {
                    this.prefer_data_next = !this.data_closed;
                    Some(SubscriptionEvent::Media(res))
                }
                Poll::Pending => None,
            };
            if prefer_data {
                if let Some(ev) = poll_data(self, cx) {
                    return Poll::Ready(ev);
                }
                if let Some(ev) = poll_media(self, cx) {
                    return Poll::Ready(ev);
                }
            } else {
                if let Some(ev) = poll_media(self, cx) {
                    return Poll::Ready(ev);
                }
                if let Some(ev) = poll_data(self, cx) {
                    return Poll::Ready(ev);
                }
            }
            Poll::Pending
        })
        .await
    }

    pub fn request_keyframe(&self) -> StreamCenterResult<()> {
        self.try_control(StreamControl::RequestKeyFrame)
    }

    pub fn try_control(&self, control: StreamControl) -> StreamCenterResult<()> {
        if !self.registration.lifetime.is_active() {
            return Err(StreamCenterError::Closed);
        }
        if matches!(&control,StreamControl::RequestLayerKeyFrame{layer_id} if layer_id.is_empty() || layer_id.len()>256)
        {
            return Err(StreamCenterError::RequestTooLarge);
        }
        if !self.frames.expects_video() {
            return Err(StreamCenterError::TrackUnavailable);
        }
        if let StreamControl::RequestLayerKeyFrame { layer_id } = &control
            && !self.snapshot.layers.contains_key(layer_id)
            && !self.available_layers.contains(layer_id)
        {
            return Err(StreamCenterError::InvalidLayer(layer_id.clone()));
        }
        self.control.try_send(control).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => StreamCenterError::Busy,
            mpsc::error::TrySendError::Closed(_) => StreamCenterError::Closed,
        })
    }

    pub fn begin_select_layer(
        &self,
        target_layer: Option<String>,
    ) -> StreamCenterResult<
        impl Future<Output = StreamCenterResult<LayerSelectionResult>> + Send + use<>,
    > {
        let center = self
            .registration
            .center
            .upgrade()
            .ok_or(StreamCenterError::Closed)?;
        let key = self.publication().clone();
        let subscribe_id = self.id();
        request(&center, move |result_sender| {
            StreamCenterEvent::SelectLayer {
                key,
                subscribe_id,
                target_layer,
                result_sender,
            }
        })
    }

    pub async fn select_layer(
        &self,
        target_layer: Option<String>,
    ) -> StreamCenterResult<LayerSelectionResult> {
        self.begin_select_layer(target_layer)?.await
    }

    /// Check the accepted subset on the original source, without registering again.
    pub fn begin_validate(
        &self,
        audio: bool,
        video: bool,
    ) -> StreamCenterResult<impl Future<Output = StreamCenterResult<()>> + Send + use<>> {
        let center = self
            .registration
            .center
            .upgrade()
            .ok_or(StreamCenterError::Closed)?;
        let key = self.publication().clone();
        let subscribe_id = self.id();
        request(&center, move |result_sender| StreamCenterEvent::Validate {
            key,
            subscribe_id,
            audio,
            video,
            result_sender,
        })
    }

    pub async fn close(mut self) -> StreamCenterResult<()> {
        self.registration.remove();
        self.registration.lifetime.released().await
    }
}

/// Result of waiting concurrently on media frames and sidecar DataChannel messages.
#[derive(Debug)]
pub enum SubscriptionEvent {
    Media(StreamCenterResult<Option<MediaFrame>>),
    Data(TimedDataMessage),
    DataClosed,
}

impl futures::Stream for Subscription {
    type Item = StreamCenterResult<MediaFrame>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.poll_recv(cx).map(Result::transpose)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::SlowDataSubscriberPolicy;
    use crate::stream_center::StreamCenter;
    use crate::stream_source::PublishProtocol;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use stream_types::PlaybackOptions;
    use tokio_util::bytes::Bytes;

    fn vp8_frame(ts_ms: u64) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A]),
            },
        }
    }

    #[tokio::test]
    async fn recv_media_or_data_is_fair_and_reports_data_closure_once() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let stream = StreamIdentifier::new("live".into(), "fair_dc".into()).unwrap();
        let mut pub_handle = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, stream.clone()))
            .await
            .unwrap();
        pub_handle.ignore_control();
        let mut sub = handle
            .subscribe(SubscribeRequest::current(
                crate::stream_source::PlayProtocol::WebRTC,
                stream,
                PlaybackOptions::default(),
            ))
            .await
            .unwrap();

        for i in 0..4u32 {
            pub_handle.send(vp8_frame(u64::from(i) * 33)).await.unwrap();
            pub_handle
                .send_data_message(TimedDataMessage {
                    label: "meta".into(),
                    protocol: String::new(),
                    payload: super::super::TimedDataPayload::Text(format!("d{i}")),
                    timestamp_ms: u64::from(i * 33),
                })
                .unwrap();
        }
        // Wait until StreamCenter forwards all 4 media frames so both queues are simultaneously ready.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while sub.len() < 4 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for media frames in subscription queue"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }

        let mut seen = Vec::new();
        for _ in 0..8 {
            match sub.recv_media_or_data().await {
                SubscriptionEvent::Media(Ok(Some(_))) => seen.push("M"),
                SubscriptionEvent::Data(_) => seen.push("D"),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        // With both queues continuously ready, polling must alternate rather than starving data.
        assert_eq!(seen, vec!["M", "D", "M", "D", "M", "D", "M", "D"]);

        // Simulate data_rx closure (as happens under SlowDataSubscriberPolicy::CloseSubscription).
        let hub = DataChannelHub::new();
        let closed_rx = hub.subscribe(
            SubscriptionId::from(uuid::Uuid::now_v7()),
            SlowDataSubscriberPolicy::CloseSubscription,
        );
        hub.close();
        sub.data_rx = closed_rx;
        sub.data_closed = false;

        assert!(matches!(
            sub.recv_media_or_data().await,
            SubscriptionEvent::DataClosed
        ));
        assert!(sub.data_closed);

        // Subsequent polls continue delivering media without busy-spinning on DataClosed.
        pub_handle.send(vp8_frame(200)).await.unwrap();
        assert!(matches!(
            sub.recv_media_or_data().await,
            SubscriptionEvent::Media(Ok(Some(_)))
        ));

        drop(sub);
        pub_handle.close().await.unwrap();
        task.abort();
    }
}
