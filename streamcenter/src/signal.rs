use tokio::sync::oneshot;
use uuid::Uuid;

use crate::{errors::StreamCenterResult, events::LayerSelectionResult};

#[derive(Debug)]
pub enum StreamSignal {
    Stop,
    SelectLayer {
        subscribe_id: Uuid,
        /// `None` resets to automatic highest-active-layer selection; `Some(rid)` pins `rid`.
        target_layer: Option<String>,
        responder: oneshot::Sender<StreamCenterResult<LayerSelectionResult>>,
    },
}
