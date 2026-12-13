//! The task owner removes routes even on panic. Delete acknowledgements
//! additionally wait for the exact media resource to be released.
use super::{
    opening::{self, PendingOpens, SessionFactory},
    routes::SessionRoutes,
};
use crate::session::SessionCommand;
use futures::{FutureExt, future::BoxFuture, stream::FuturesUnordered};
use server_utils::auth::ResourceAction;
use std::collections::HashMap;
use stream_center::events::ResourceLifetime;
use stream_types::LayerSelection;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use webrtc_signaling::{
    WebRtcDeleteSessionResponse, WebRtcSignalingError,
    server::{Command, Responder},
};

const MAX_SESSIONS: usize = 2048;

type DeleteReply = Responder<WebRtcDeleteSessionResponse>;
type SessionExit = Result<(tokio::task::Id, ()), tokio::task::JoinError>;

#[derive(Default)]
pub(super) struct Sessions {
    pub(super) tasks: JoinSet<()>,
    active: HashMap<tokio::task::Id, (String, ResourceLifetime)>,
    cancel: HashMap<String, CancellationToken>,
    deleting: HashMap<String, DeleteReply>,
    pub(super) cleanup: FuturesUnordered<BoxFuture<'static, ()>>,
}

impl Sessions {
    pub(super) fn dispatch<'a>(
        &mut self,
        command: Command,
        routes: &mut SessionRoutes,
        pending_opens: &mut PendingOpens<'a>,
        factory: &'a SessionFactory<'_>,
        shutdown: &CancellationToken,
    ) {
        let full = self.active.len() + pending_opens.len() >= MAX_SESSIONS;
        match command {
            Command::Publish(call) if full => {
                let _ = call.responder.send(Err(WebRtcSignalingError::Unavailable));
            }
            Command::Play(call) if full => {
                let _ = call.responder.send(Err(WebRtcSignalingError::Unavailable));
            }
            Command::Publish(call) => pending_opens.start(
                routes,
                call,
                |req, tag| factory.publish(req, tag),
                |r| r.answer_sdp.len(),
                shutdown.clone(),
            ),
            Command::Play(call) => pending_opens.start(
                routes,
                call,
                |req, tag| factory.play(req, tag),
                |r| r.sdp.len(),
                shutdown.clone(),
            ),
            Command::Patch(call) => {
                let (req, responder) = (call.request, call.responder);
                if responder.is_closed() {
                    return;
                }
                let action = if matches!(
                    req.payload,
                    webrtc_signaling::WebRtcPatchPayload::TrickleIceSdpFrag(_)
                ) && req.authorization.payload().action
                    == ResourceAction::RestartIce
                {
                    ResourceAction::RestartIce
                } else {
                    ResourceAction::Patch
                };
                let session_id = match routes.authorized_session(req.authorization, action) {
                    Ok(id) => id,
                    Err(err) => {
                        let _ = responder.send(Err(err));
                        return;
                    }
                };
                routes.control(&session_id, responder, |responder| SessionCommand::Patch {
                    restart_allowed: action == ResourceAction::RestartIce,
                    if_match: req.if_match,
                    payload: req.payload,
                    responder,
                });
            }
            Command::SelectLayer(call) => {
                let (req, responder) = (call.request, call.responder);
                if responder.is_closed() {
                    return;
                }
                let (action, encoding_id) = match req.layer {
                    LayerSelection::Auto => (ResourceAction::ResetLayer, None),
                    LayerSelection::Fixed(id) => {
                        (ResourceAction::SelectLayer, Some(id.as_str().to_owned()))
                    }
                };
                let session_id = match routes.authorized_session(req.authorization, action) {
                    Ok(id) => id,
                    Err(err) => {
                        let _ = responder.send(Err(err));
                        return;
                    }
                };
                routes.control(&session_id, responder, |responder| {
                    SessionCommand::SelectLayer {
                        encoding_id,
                        responder,
                    }
                });
            }
            Command::Delete(call) => {
                if call.responder.is_closed() {
                    return;
                }
                match routes.authorized_session(call.request.authorization, ResourceAction::Delete)
                {
                    Ok(id) => self.delete(routes, id, call.responder),
                    Err(error) => {
                        let _ = call.responder.send(Err(error));
                    }
                }
            }
        }
    }

    // The first media packet or control can be readable in the same turn
    // as its HTTP claim. Register all acknowledged routes before dispatch.
    pub(super) fn install_ready(
        &mut self,
        routes: &mut SessionRoutes,
        pending: &mut PendingOpens<'_>,
        shutdown: &CancellationToken,
    ) {
        while pending.len() != 0
            && let Some((tag, ready)) = pending.next().now_or_never()
        {
            self.install(routes, tag, ready, shutdown.clone());
        }
    }

    pub(super) fn install(
        &mut self,
        routes: &mut SessionRoutes,
        tag: u32,
        ready: Box<opening::ReadySession>,
        shutdown: CancellationToken,
    ) {
        self.cancel
            .insert(ready.session_id.clone(), ready.session.cancel.clone());
        let state = (ready.session_id.clone(), ready.session.lifetime());
        routes.register(
            tag,
            ready.session_id,
            ready.local_ufrag,
            ready.grant.subject.clone(),
            ready.cmd_tx,
        );
        self.active.insert(
            self.tasks
                .spawn(ready.session.run_until(shutdown, ready.grant.expires_at))
                .id(),
            state,
        );
    }

    fn delete(&mut self, routes: &mut SessionRoutes, id: String, reply: DeleteReply) {
        if !reply.begin_mutation() {
            return;
        }
        if routes.delete(&id)
            && let Some(cancel) = self.cancel.remove(&id)
        {
            cancel.cancel();
            self.deleting.insert(id, reply);
        } else {
            let _ = reply.send(Ok(WebRtcDeleteSessionResponse { deleted: false }));
        }
    }

    pub(super) fn ended(&mut self, routes: &mut SessionRoutes, result: SessionExit) {
        let task = match result {
            Ok((id, ())) => id,
            Err(err) => {
                tracing::warn!(%err,"WebRTC session failed");
                err.id()
            }
        };
        let Some((id, lifetime)) = self.active.remove(&task) else {
            return;
        };
        self.cancel.remove(&id);
        routes.ended(&id);
        if let Some(reply) = self.deleting.remove(&id) {
            self.cleanup.push(Box::pin(async move {
                let result =
                    match tokio::time::timeout_at(reply.deadline(), lifetime.released()).await {
                        Ok(Ok(())) => Ok(WebRtcDeleteSessionResponse { deleted: true }),
                        _ => Err(WebRtcSignalingError::OutcomeUnknown),
                    };
                let _ = reply.send(result);
            }));
        }
    }
}
