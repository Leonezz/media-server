use tokio::sync::{mpsc, oneshot};

use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        LayerSelectionResult, Publication, PublicationKey, PublishRequest, StreamDescription,
        SubscribeRequest, Subscription, SubscriptionId,
    },
    stream_source::StreamIdentifier,
};

type Reply<T> = oneshot::Sender<StreamCenterResult<T>>;

#[derive(Debug)]
pub enum StreamCenterEvent {
    Publish {
        request: PublishRequest,
        result_sender: Reply<Publication>,
    },
    Unpublish {
        key: PublicationKey,
        writer: mpsc::Sender<crate::gop::MediaFrame>,
        result_sender: Reply<()>,
    },
    Subscribe {
        request: SubscribeRequest,
        result_sender: Reply<Subscription>,
    },
    Unsubscribe {
        key: PublicationKey,
        id: SubscriptionId,
    },
    Describe {
        stream_id: StreamIdentifier,
        preferred_layer: Option<String>,
        result_sender: Reply<StreamDescription>,
    },
    SelectLayer {
        key: PublicationKey,
        subscribe_id: SubscriptionId,
        target_layer: Option<String>,
        result_sender: Reply<LayerSelectionResult>,
    },
    Validate {
        key: PublicationKey,
        subscribe_id: SubscriptionId,
        audio: bool,
        video: bool,
        result_sender: Reply<()>,
    },
}

pub(crate) fn request<T: Send + 'static, F: FnOnce(Reply<T>) -> StreamCenterEvent>(
    tx: &mpsc::UnboundedSender<StreamCenterEvent>,
    command: F,
) -> StreamCenterResult<impl Future<Output = StreamCenterResult<T>> + Send + 'static + use<T, F>> {
    let (result_sender, rx) = oneshot::channel();
    tx.send(command(result_sender))
        .map_err(|_| StreamCenterError::Closed)?;
    Ok(async move { rx.await.map_err(|_| StreamCenterError::Closed)? })
}

#[derive(Debug, Clone)]
pub struct StreamCenterHandle(pub(super) mpsc::UnboundedSender<StreamCenterEvent>);

impl StreamCenterHandle {
    pub async fn publish(&self, request_data: PublishRequest) -> StreamCenterResult<Publication> {
        request(&self.0, |result_sender| StreamCenterEvent::Publish {
            request: request_data,
            result_sender,
        })?
        .await
    }

    pub async fn subscribe(
        &self,
        request_data: SubscribeRequest,
    ) -> StreamCenterResult<Subscription> {
        request(&self.0, |result_sender| StreamCenterEvent::Subscribe {
            request: request_data,
            result_sender,
        })?
        .await
    }

    pub async fn describe(
        &self,
        stream_id: &StreamIdentifier,
    ) -> StreamCenterResult<StreamDescription> {
        self.describe_layer(stream_id, None).await
    }

    /// Read the selected RID's configuration and revision from one source view.
    pub async fn describe_layer(
        &self,
        stream_id: &StreamIdentifier,
        preferred_layer: Option<&str>,
    ) -> StreamCenterResult<StreamDescription> {
        request(&self.0, |result_sender| StreamCenterEvent::Describe {
            stream_id: stream_id.clone(),
            preferred_layer: preferred_layer.map(str::to_owned),
            result_sender,
        })?
        .await
    }
}

/// Controlled interleaving for protocol integration tests. Production callers
/// never need access to the registry's mailbox.
#[cfg(feature = "test-support")]
pub mod test_support {
    pub use super::StreamCenterEvent;
    use super::{StreamCenterError, StreamCenterHandle, StreamCenterResult, Subscription, mpsc};

    pub fn channel() -> (
        StreamCenterHandle,
        mpsc::UnboundedReceiver<StreamCenterEvent>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        (StreamCenterHandle(tx), rx)
    }

    pub fn forward(
        handle: &StreamCenterHandle,
        event: StreamCenterEvent,
    ) -> StreamCenterResult<()> {
        handle.0.send(event).map_err(|_| StreamCenterError::Closed)
    }

    pub fn override_center(sub: &mut Subscription, handle: &StreamCenterHandle) {
        sub.registration.center = handle.0.downgrade();
    }
}
