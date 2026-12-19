//! Serialize layer changes without suspending the session's transport loop.

use std::{collections::VecDeque, future::pending, time::Duration};
use webrtc_signaling::{WebRtcSelectLayerResponse, WebRtcSignalingError};

use futures::future::BoxFuture;
use stream_center::{errors::StreamCenterResult, events::LayerSelectionResult};
use tokio::time;
use yams_diagnostics::{ResultExt, frame, reason};

use super::{SessionFailure, StreamHandle, WebRtcSession};
use crate::errors::signaling_error;

#[cfg(test)]
mod tests;

const MAX_WAITING: usize = 8;
const SELECTION_TIMEOUT: Duration = Duration::from_secs(5);

type Responder = webrtc_signaling::server::Responder<WebRtcSelectLayerResponse>;
type SelectionResult = Result<LayerSelectionResult, WebRtcSignalingError>;

struct Request {
    target: Option<String>,
    responder: Responder,
    deadline: time::Instant,
}

struct InFlight {
    result: BoxFuture<'static, StreamCenterResult<LayerSelectionResult>>,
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
        // The packetizer can already be warming up. A switch would change the
        // subscription's pending RID while PATCH is still validating the offer.
        if session.engine.expects_whep_answer() {
            let _ = responder.send(Err(WebRtcSignalingError::Conflict(
                "layer selection requires a committed WHEP answer".into(),
            )));
            return;
        }
        self.waiting
            .retain(|request| !request.responder.is_closed());
        if self.waiting.len() >= MAX_WAITING
            || self.active.as_ref().is_some_and(|a| a.responder.is_none())
        {
            let _ = responder.send(Err(WebRtcSignalingError::Unavailable));
            return;
        }
        self.waiting.push_back(Request {
            target,
            deadline: responder
                .deadline()
                .min(time::Instant::now() + SELECTION_TIMEOUT),
            responder,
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
        if session.cancel.is_cancelled() {
            self.fail_all(|| WebRtcSignalingError::NotFound("session closed".into()));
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
                let _ = request
                    .responder
                    .send(Err(WebRtcSignalingError::Unavailable));
                continue;
            }
            if !request.responder.begin_mutation() {
                continue;
            }
            let result = match sub.begin_select_layer(request.target) {
                Ok(result) => result,
                Err(err) => {
                    let _ = request.responder.send(Err(signaling_error(err)));
                    continue;
                }
            };
            self.active = Some(InFlight {
                result: Box::pin(result),
                responder: Some(request.responder),
                deadline: request.deadline,
            });
            break;
        }
    }

    // Only borrow the pending result while waiting. Losing a select! race must neither
    // discard the request nor reset its absolute deadline.
    pub(super) async fn next(&mut self) -> Result<SelectionResult, time::error::Elapsed> {
        let Some(active) = &mut self.active else {
            return pending().await;
        };
        let deadline = if active.responder.is_some() {
            active.deadline
        } else {
            active.deadline + SELECTION_TIMEOUT
        };
        time::timeout_at(deadline, &mut active.result)
            .await
            .map(|reply| reply.map_err(signaling_error))
    }

    pub(super) fn complete(
        &mut self,
        session: &mut WebRtcSession,
        reply: Result<SelectionResult, time::error::Elapsed>,
    ) -> Result<(), SessionFailure> {
        if session.cancel.is_cancelled() {
            self.fail_all(|| WebRtcSignalingError::NotFound("session closed".into()));
            return Ok(());
        }
        let reply = match reply {
            Ok(reply) => reply,
            Err(elapsed) => {
                // StreamCenter may still apply a timed-out change. Keep its future
                // while reconciling a late reply, without piling up more events.
                if let Some(responder) = self.active.as_mut().and_then(|a| a.responder.take()) {
                    let _ = responder.send(Err(WebRtcSignalingError::OutcomeUnknown));
                    self.fail_all(|| WebRtcSignalingError::Unavailable);
                    return Ok(());
                }
                // After the second deadline the source and session can disagree.
                self.active = None;
                return Err(elapsed).ctx(SessionFailure::LayerReconciliation, |_| {
                    frame!(
                        "whep.reconcile_layer",
                        grace_seconds = SELECTION_TIMEOUT.as_secs()
                    )
                    .with_reason(reason!("whep.layer_reconciliation_timeout"))
                });
            }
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
        Ok(())
    }

    pub(super) fn fail_all(&mut self, error: fn() -> WebRtcSignalingError) {
        if let Some(responder) = self.active.as_mut().and_then(|a| a.responder.take()) {
            let _ = responder.send(Err(error()));
        }
        for request in self.waiting.drain(..) {
            let _ = request.responder.send(Err(error()));
        }
    }
}

fn no_video() -> WebRtcSignalingError {
    WebRtcSignalingError::BadRequest("layer selection requires a WHEP video track".into())
}
