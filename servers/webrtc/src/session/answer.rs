//! Keep PATCH answer validation off the transport loop. An unanswered offer
//! owns at most one candidate, and cancellation leaves the offer untouched.

use std::{
    future::pending,
    time::{Duration, Instant},
};
use webrtc_signaling::{WebRtcPatchSessionResponse, WebRtcSignalingError};

use futures::future::BoxFuture;
use stream_center::errors::StreamCenterResult;
use tokio::time;

use super::{StreamHandle, WebRtcSession};
use crate::{errors::signaling_error, negotiate::NegotiatedSession};

type Responder = webrtc_signaling::server::Responder<WebRtcPatchSessionResponse>;

pub(super) struct PendingAnswer {
    candidate: NegotiatedSession,
    validation: BoxFuture<'static, StreamCenterResult<()>>,
    deadline: time::Instant,
    expires_at: Option<time::Instant>,
    responder: Responder,
}

impl PendingAnswer {
    pub(super) fn start(
        slot: &mut Option<Self>,
        session: &WebRtcSession,
        if_match: Option<&str>,
        answer: &str,
        expires_at: Option<time::Instant>,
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
            expires_at,
            validation: Box::pin(validation),
            deadline: responder
                .deadline()
                .min(time::Instant::now() + Duration::from_secs(5)),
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
                result.map_err(|_| WebRtcSignalingError::Unavailable)?
                    .map_err(signaling_error)
            }
        }
    }

    pub(super) fn complete(
        self,
        session: &mut WebRtcSession,
        result: Result<(), WebRtcSignalingError>,
    ) {
        if session.cancel.is_cancelled() {
            let _ = self
                .responder
                .send(Err(WebRtcSignalingError::NotFound("session closed".into())));
            return;
        }
        if self
            .expires_at
            .is_some_and(|deadline| time::Instant::now() >= deadline)
        {
            let _ = self.responder.send(Err(WebRtcSignalingError::Forbidden));
            return;
        }
        if result.is_err() || self.responder.begin_mutation() {
            let tracks = (
                self.candidate.audio.is_some(),
                self.candidate.video.is_some(),
            );
            let reply =
                result.and_then(|()| session.engine.commit_answer(Instant::now(), self.candidate));
            if reply.is_ok()
                && let StreamHandle::Subscribe(sub) = &mut session.stream_handle
            {
                sub.restrict_tracks(tracks.0, tracks.1);
            }
            let _ = self.responder.send(reply);
        }
    }
}
