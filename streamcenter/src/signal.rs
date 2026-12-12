use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{errors::StreamCenterResult, events::LayerSelectionResult};

#[derive(Debug)]
pub enum StreamSignal {
    Stop,
    Describe {
        responder: oneshot::Sender<crate::stream_center::StreamSourceDynamicInfo>,
    },
    Unsubscribe {
        uuid: Uuid,
        result_sender: Option<oneshot::Sender<StreamCenterResult<()>>>,
    },
    Subscribe {
        handler: Box<crate::stream_source::SubscribeHandler>,
        responder:
            oneshot::Sender<StreamCenterResult<(crate::events::TrackSnapshot, Option<String>)>>,
    },
    SelectLayer {
        subscribe_id: Uuid,
        /// `None` resets to automatic highest-active-layer selection; `Some(rid)` pins `rid`.
        target_layer: Option<String>,
        responder: oneshot::Sender<StreamCenterResult<LayerSelectionResult>>,
    },
}
