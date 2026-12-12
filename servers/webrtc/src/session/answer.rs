//! Keep PATCH answer validation off the transport loop. An unanswered offer
//! owns at most one candidate, and cancellation leaves the offer untouched.

use std::{
    future::pending,
    time::{Duration, Instant},
};

use futures::future::BoxFuture;
use server_utils::contracts::webrtc::{WebRtcPatchSessionResponse, WebRtcSignalingError};
use stream_center::errors::StreamCenterResult;
use tokio::{sync::oneshot, time};

use super::{StreamHandle, WebRtcSession};
use crate::{engine::WebRtcPeerEngine, errors::signaling_error, negotiate::NegotiatedSession};

type Responder = oneshot::Sender<Result<WebRtcPatchSessionResponse, WebRtcSignalingError>>;

pub(super) struct PendingAnswer {
    candidate: NegotiatedSession,
    validation: BoxFuture<'static, StreamCenterResult<()>>,
    deadline: time::Instant,
    responder: Responder,
}

impl PendingAnswer {
    pub(super) fn start(
        slot: &mut Option<Self>,
        session: &WebRtcSession,
        if_match: Option<&str>,
        answer: &str,
        responder: Responder,
    ) {
        if responder.is_closed() {
            return;
        }
        if slot.is_some() {
            let _ = responder.send(Err(WebRtcSignalingError::Conflict(
                "an SDP answer is already being validated".into(),
            )));
            return;
        }
        let StreamHandle::Subscribe(subscription) = &session.stream_handle else {
            let _ = responder.send(Err(WebRtcSignalingError::BadRequest(
                "session does not expect an SDP answer".into(),
            )));
            return;
        };
        let candidate = match session.engine.prepare_answer(if_match, answer) {
            Ok(candidate) => candidate,
            Err(error) => {
                let _ = responder.send(Err(error));
                return;
            }
        };
        let validation = match subscription
            .begin_validate(candidate.audio.is_some(), candidate.video.is_some())
        {
            Ok(validation) => validation,
            Err(error) => {
                let _ = responder.send(Err(signaling_error(error)));
                return;
            }
        };
        *slot = Some(Self {
            candidate,
            validation: Box::pin(validation),
            deadline: time::Instant::now() + Duration::from_secs(5),
            responder,
        });
    }

    pub(super) async fn wait(slot: &mut Option<Self>) -> Result<(), WebRtcSignalingError> {
        let Some(answer) = slot else {
            return pending().await;
        };
        tokio::select! {
            biased;
            _ = answer.responder.closed() => Err(WebRtcSignalingError::NotFound("PATCH cancelled".into())),
            result = time::timeout_at(answer.deadline, &mut answer.validation) => {
                result.map_err(|_| WebRtcSignalingError::Internal("answer validation timed out".into()))?
                    .map_err(signaling_error)
            }
        }
    }

    pub(super) fn complete(
        self,
        engine: &mut WebRtcPeerEngine,
        result: Result<(), WebRtcSignalingError>,
    ) {
        if !self.responder.is_closed() {
            let reply = result.and_then(|()| engine.commit_answer(Instant::now(), self.candidate));
            let _ = self.responder.send(reply);
        }
    }
}
