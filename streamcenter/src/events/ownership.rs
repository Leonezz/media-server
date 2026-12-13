use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};
use stream_types::{EndpointInfo, PlaybackOptions, PublicAttributes, StreamIdentifier};

use super::NegotiationSnapshot;
use tokio::sync::mpsc;

use crate::{
    control::StreamControl,
    errors::{StreamCenterError, StreamCenterResult},
    gop::MediaFrame,
    stream_center::{StreamCenterEvent, request},
    stream_source::{PlayProtocol, PublishProtocol},
};

use super::{
    LayerSelectionResult, PublicationId, PublicationKey, StreamTrackIds, SubscribeCondition,
    SubscriptionId, TrackSnapshot, TrackState,
};

type Center = mpsc::WeakUnboundedSender<StreamCenterEvent>;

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

#[derive(Debug)]
pub struct SubscribeRequest {
    pub(crate) protocol: PlayProtocol,
    pub endpoint: EndpointInfo,
    pub attributes: PublicAttributes,
    pub(crate) condition: SubscribeCondition,
}

impl SubscribeRequest {
    fn bind(protocol: PlayProtocol, condition: SubscribeCondition) -> Self {
        Self {
            protocol,
            condition,
            endpoint: Default::default(),
            attributes: Default::default(),
        }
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

#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("publication queue is full")]
    Full(Box<MediaFrame>),
    #[error("publication is closed")]
    Closed(Box<MediaFrame>),
}

/// Sole owner of the ingress sender. Cancellation or Drop closes ingress by EOF.
#[must_use = "dropping a publication ends the source"]
#[derive(Debug)]
pub struct Publication {
    pub(crate) key: PublicationKey,
    pub(crate) center: Center,
    pub(crate) frames: mpsc::Sender<MediaFrame>,
    pub(crate) control: mpsc::Receiver<StreamControl>,
    pub(crate) clean_exit: Arc<AtomicBool>,
}

impl Publication {
    pub fn key(&self) -> &PublicationKey {
        &self.key
    }
    pub fn id(&self) -> PublicationId {
        self.key.id
    }
    pub fn is_closed(&self) -> bool {
        self.frames.is_closed()
    }

    pub async fn send(&self, frame: MediaFrame) -> Result<(), PublishError> {
        self.frames
            .send(frame)
            .await
            .map_err(|e| PublishError::Closed(Box::new(e.0)))
    }

    pub fn try_send(&self, frame: MediaFrame) -> Result<(), PublishError> {
        self.frames.try_send(frame).map_err(|e| match e {
            mpsc::error::TrySendError::Full(frame) => PublishError::Full(Box::new(frame)),
            mpsc::error::TrySendError::Closed(frame) => PublishError::Closed(Box::new(frame)),
        })
    }

    pub async fn recv_control(&mut self) -> Option<StreamControl> {
        self.control.recv().await
    }

    pub fn ignore_control(&mut self) {
        self.control.close();
    }

    /// The registry holds the name until it has joined the source and closed its probe.
    pub async fn close(self) -> StreamCenterResult<()> {
        let center = self.center.upgrade().ok_or(StreamCenterError::Closed)?;
        request(&center, |result_sender| StreamCenterEvent::Unpublish {
            key: self.key,
            writer: self.frames,
            result_sender,
        })?
        .await?;
        // A failed source can be reaped before this command reaches the registry.
        // Its name may already identify a different publication by then.
        if !self.clean_exit.load(Ordering::Acquire) {
            return Err(StreamCenterError::SourceFailed);
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TryRecvError {
    #[error("no frame available yet")]
    Empty,
    #[error(transparent)]
    Failed(#[from] StreamCenterError),
}

/// Created before the subscribe request leaves the registry. Even a dropped
/// oneshot response or a cancelled reply task owns this cleanup.
#[derive(Debug)]
pub(crate) struct Registration {
    pub(crate) removed: tokio_util::sync::CancellationToken,
    pub(crate) key: PublicationKey,
    pub(crate) id: SubscriptionId,
    pub(crate) center: Center,
    pub(crate) active: bool,
}

impl Registration {
    fn remove(&mut self) -> StreamCenterResult<()> {
        if !std::mem::take(&mut self.active) || self.removed.is_cancelled() {
            return Ok(());
        }
        let center = self.center.upgrade().ok_or(StreamCenterError::Closed)?;
        center
            .send(StreamCenterEvent::Unsubscribe {
                key: self.key.clone(),
                id: self.id,
            })
            .map_err(|_| StreamCenterError::Closed)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// One subscription owns its queue, controls and registration for their entire lifetime.
#[derive(Debug)]
#[must_use = "dropping a subscription unregisters it"]
pub struct Subscription {
    pub(crate) registration: Registration,
    pub(crate) frames: mpsc::Receiver<MediaFrame>,
    pub(crate) control: mpsc::Sender<StreamControl>,
    pub(crate) snapshot: TrackSnapshot,
    pub(crate) selected_layer: Option<String>,
    pub(crate) available_layers: Vec<String>,
    pub(crate) clean_exit: Arc<AtomicBool>,
    pub(crate) finished: bool,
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
    pub fn has_audio(&self) -> bool {
        self.snapshot.audio != TrackState::Absent
    }
    pub fn has_video(&self) -> bool {
        self.snapshot.video != TrackState::Absent
    }
    pub fn selected_layer(&self) -> Option<&str> {
        self.selected_layer.as_deref()
    }
    pub fn available_layers(&self) -> &[String] {
        &self.available_layers
    }
    pub fn len(&self) -> usize {
        self.frames.len()
    }
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    fn eof(&mut self) -> StreamCenterResult<Option<MediaFrame>> {
        if !std::mem::replace(&mut self.finished, true) && !self.clean_exit.load(Ordering::Acquire)
        {
            return Err(StreamCenterError::SourceFailed);
        }
        Ok(None)
    }

    pub async fn recv(&mut self) -> StreamCenterResult<Option<MediaFrame>> {
        std::future::poll_fn(|cx| self.poll_recv(cx)).await
    }

    pub async fn recv_many(
        &mut self,
        dst: &mut Vec<MediaFrame>,
        limit: usize,
    ) -> StreamCenterResult<usize> {
        let count = self.frames.recv_many(dst, limit).await;
        if count == 0 && limit != 0 {
            self.eof()?;
        }
        Ok(count)
    }

    pub fn try_recv(&mut self) -> Result<Option<MediaFrame>, TryRecvError> {
        match self.frames.try_recv() {
            Ok(frame) => Ok(Some(frame)),
            Err(mpsc::error::TryRecvError::Empty) => Err(TryRecvError::Empty),
            Err(mpsc::error::TryRecvError::Disconnected) => Ok(self.eof()?),
        }
    }

    pub fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<StreamCenterResult<Option<MediaFrame>>> {
        match self.frames.poll_recv(cx) {
            Poll::Ready(None) => Poll::Ready(self.eof()),
            other => other.map(Ok),
        }
    }

    pub fn request_keyframe(&self) -> StreamCenterResult<()> {
        self.try_control(StreamControl::RequestKeyFrame)
    }

    pub fn try_control(&self, control: StreamControl) -> StreamCenterResult<()> {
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
        self.registration.remove()?;
        self.registration.removed.cancelled().await;
        Ok(())
    }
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
