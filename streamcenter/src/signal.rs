use tokio::sync::oneshot;

use crate::{
    errors::StreamCenterResult,
    events::{LayerSelectionResult, SubscriptionId},
};

#[derive(Debug)]
pub(crate) enum StreamSignal {
    Stop,
    Describe {
        preferred_layer: Option<String>,
        responder:
            oneshot::Sender<StreamCenterResult<crate::stream_center::StreamSourceDynamicInfo>>,
    },
    Unsubscribe(SubscriptionId),
    Subscribe {
        handler: Box<crate::stream_source::SubscribeHandler>,
        responder:
            oneshot::Sender<StreamCenterResult<(crate::events::TrackSnapshot, Option<String>)>>,
    },
    Validate {
        subscribe_id: SubscriptionId,
        audio: bool,
        video: bool,
        responder: oneshot::Sender<StreamCenterResult<()>>,
    },
    SelectLayer {
        subscribe_id: SubscriptionId,
        /// `None` resets to automatic highest-active-layer selection; `Some(rid)` pins `rid`.
        target_layer: Option<String>,
        responder: oneshot::Sender<StreamCenterResult<LayerSelectionResult>>,
    },
}
