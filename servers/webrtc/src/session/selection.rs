//! Serialize layer changes without suspending the session's transport loop.

use std::{collections::VecDeque, future::pending, time::Duration};

use server_utils::contracts::webrtc::{WebRtcSelectLayerResponse, WebRtcSignalingError};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{LayerSelectionResult, StreamCenterEvent},
};
use tokio::{sync::oneshot, time};

use super::{StreamHandle, WebRtcSession};

#[cfg(test)]
mod tests;

const MAX_WAITING: usize = 8;
const SELECTION_TIMEOUT: Duration = Duration::from_secs(5);

type Responder = oneshot::Sender<Result<WebRtcSelectLayerResponse, WebRtcSignalingError>>;
type SelectionResult = Result<LayerSelectionResult, WebRtcSignalingError>;

struct Request {
    target: Option<String>,
    responder: Responder,
    deadline: time::Instant,
}

struct InFlight {
    result: oneshot::Receiver<StreamCenterResult<LayerSelectionResult>>,
    responder: Option<Responder>,
    deadline: time::Instant,
}

#[derive(Default)]
pub(super) struct LayerSelections {
    active: Option<InFlight>,
    waiting: VecDeque<Request>,
}

impl LayerSelections {
    pub(super) fn enqueue(
        &mut self,
        session: &WebRtcSession,
        target: Option<String>,
        responder: Responder,
    ) {
        if !matches!(session.stream_handle, StreamHandle::Subscribe(_)) {
            let _ = responder.send(Err(WebRtcSignalingError::BadRequest(
                "layer selection is only supported on WHEP playback sessions".into(),
            )));
            return;
        }
        if !session.engine.has_whep_video() {
            let _ = responder.send(Err(no_video()));
            return;
        }
        self.waiting
            .retain(|request| !request.responder.is_closed());
        if self.waiting.len() >= MAX_WAITING
            || self.active.as_ref().is_some_and(|a| a.responder.is_none())
        {
            let _ = responder.send(Err(WebRtcSignalingError::Internal(
                "layer selection is busy".into(),
            )));
            return;
        }
        self.waiting.push_back(Request {
            target,
            responder,
            deadline: time::Instant::now() + SELECTION_TIMEOUT,
        });
        self.start_next(session);
    }

    fn start_next(&mut self, session: &WebRtcSession) {
        let StreamHandle::Subscribe(sub) = &session.stream_handle else {
            return;
        };
        if self.active.is_some() {
            return;
        }
        while let Some(request) = self.waiting.pop_front() {
            if request.responder.is_closed() {
                continue;
            }
            if !session.engine.has_whep_video() {
                let _ = request.responder.send(Err(no_video()));
                continue;
            }
            if time::Instant::now() >= request.deadline {
                let _ = request.responder.send(Err(timed_out()));
                continue;
            }
            let (result_sender, result) = oneshot::channel();
            if session
                .stream_center_tx
                .send(StreamCenterEvent::SelectLayer {
                    stream_id: session.stream_id.clone(),
                    subscribe_id: sub.subscribe_id,
                    target_layer: request.target,
                    result_sender,
                })
                .is_err()
            {
                let _ = request.responder.send(Err(WebRtcSignalingError::Internal(
                    "stream center channel closed".into(),
                )));
                continue;
            }
            self.active = Some(InFlight {
                result,
                responder: Some(request.responder),
                deadline: request.deadline,
            });
            break;
        }
    }

    // Only borrow the receiver while waiting. Losing a select! race must neither
    // discard the request nor reset its absolute deadline.
    pub(super) async fn next(&mut self) -> Option<SelectionResult> {
        let Some(active) = &mut self.active else {
            return pending().await;
        };
        let reply = if active.responder.is_some() {
            time::timeout_at(active.deadline, &mut active.result)
                .await
                .ok()?
        } else {
            (&mut active.result).await
        };
        Some(match reply {
            Ok(result) => result.map_err(map_error),
            Err(_) => Err(WebRtcSignalingError::Internal(
                "stream center dropped response".into(),
            )),
        })
    }

    pub(super) fn complete(&mut self, session: &mut WebRtcSession, reply: Option<SelectionResult>) {
        let Some(reply) = reply else {
            // StreamCenter may still apply a timed-out change. Keep just its receiver
            // so we can reconcile a late reply without piling up more events.
            self.fail_all(timed_out());
            return;
        };
        let active = self
            .active
            .take()
            .expect("reply requires an active selection");
        let response = reply.and_then(|result| {
            if !session.engine.has_whep_video() {
                return Err(no_video());
            }
            Ok(session.engine.apply_selected_layer_result(&result))
        });
        if let Some(responder) = active.responder {
            let _ = responder.send(response);
        }
        self.start_next(session);
    }

    pub(super) fn fail_all(&mut self, error: WebRtcSignalingError) {
        if let Some(responder) = self.active.as_mut().and_then(|a| a.responder.take()) {
            let _ = responder.send(Err(error.clone()));
        }
        for request in self.waiting.drain(..) {
            let _ = request.responder.send(Err(error.clone()));
        }
    }
}

fn no_video() -> WebRtcSignalingError {
    WebRtcSignalingError::BadRequest("layer selection requires a WHEP video track".into())
}

fn timed_out() -> WebRtcSignalingError {
    WebRtcSignalingError::Internal("layer selection timed out".into())
}

fn map_error(err: StreamCenterError) -> WebRtcSignalingError {
    match err {
        StreamCenterError::InvalidLayer(l) => {
            WebRtcSignalingError::BadRequest(format!("invalid simulcast encodingId: {l}"))
        }
        StreamCenterError::StreamNotFound(id) => {
            WebRtcSignalingError::NotFound(format!("stream not found: {id}"))
        }
        StreamCenterError::SubscriberNotFound(id) => {
            WebRtcSignalingError::NotFound(format!("subscriber not found: {id}"))
        }
        other => WebRtcSignalingError::Internal(other.to_string()),
    }
}
