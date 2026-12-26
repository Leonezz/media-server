//! The task owner removes routes even on panic. Delete acknowledgements
//! additionally wait for the exact media resource to be released.
use super::{
    opening::{self, PendingOpens, SessionFactory},
    routes::SessionRoutes,
};
use crate::session::{ReleaseError, SessionCommand, settle_release};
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
type Release = (String, Result<(), ReleaseError>);
type SessionExit = Result<(tokio::task::Id, Result<(), ReleaseError>), tokio::task::JoinError>;

#[derive(Default)]
pub(super) struct Sessions {
    pub(super) tasks: JoinSet<Result<(), ReleaseError>>,
    active: HashMap<tokio::task::Id, (String, ResourceLifetime)>,
    cancel: HashMap<String, CancellationToken>,
    deleting: HashMap<String, Vec<DeleteReply>>,
    pub(super) cleanup: FuturesUnordered<BoxFuture<'static, Release>>,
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
        let full = self.active.len() + self.cleanup.len() + pending_opens.len() >= MAX_SESSIONS;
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
                let session_id =
                    match routes.authorized_session(&req.authorization, ResourceAction::Patch) {
                        Ok(id) => id,
                        Err(err) => {
                            let _ = responder.send(Err(err));
                            return;
                        }
                    };
                routes.control(&session_id, responder, |responder| SessionCommand::Patch {
                    authorization: Box::new(req.authorization),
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
                let session_id = match routes.authorized_session(&req.authorization, action) {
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
                match routes.authorized_session(&call.request.authorization, ResourceAction::Delete)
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
        if let Some(waiters) = self.deleting.get_mut(&id) {
            waiters.retain(|reply| !reply.is_closed());
            waiters.push(reply);
        } else if let Some(cancel) = self.cancel.remove(&id) {
            cancel.cancel();
            routes.delete(&id);
            self.deleting.insert(id, vec![reply]);
        } else {
            let _ = reply.send(Ok(WebRtcDeleteSessionResponse { deleted: false }));
        }
    }

    pub(super) fn ended(&mut self, routes: &mut SessionRoutes, result: SessionExit) {
        let (task, release) = match result {
            Ok((task, release)) => (task, Some(release)),
            Err(err) => {
                yams_diagnostics::log_task_exit!("webrtc.session", &err);
                (err.id(), None)
            }
        };
        let Some((id, lifetime)) = self.active.remove(&task) else {
            return;
        };
        self.cancel.remove(&id);
        if let Some(result) = release {
            self.released(routes, (id, result));
        } else if self.deleting.contains_key(&id) {
            // A panicked or aborted task only had its synchronous Drop path.
            self.cleanup.push(Box::pin(async move {
                (id, settle_release(lifetime.released()).await)
            }));
        } else {
            routes.ended(&id);
        }
    }

    pub(super) fn released(&mut self, routes: &mut SessionRoutes, (id, released): Release) {
        routes.ended(&id);
        if let Err(error) = &released {
            yams_diagnostics::log_failure!(
                WARN,
                "webrtc.release",
                error,
                yams_diagnostics::reason!("webrtc.release_failed"),
                "Failed to release WebRTC stream",
                session_id = id.as_str()
            );
        }
        if let Some(waiters) = self.deleting.remove(&id) {
            for reply in waiters {
                let result = if released.is_ok() {
                    Ok(WebRtcDeleteSessionResponse { deleted: true })
                } else {
                    Err(WebRtcSignalingError::OutcomeUnknown)
                };
                let _ = reply.send(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_release_is_reported_once_across_cancelled_and_live_delete_waiters() {
        use stream_center::errors::StreamCenterError;
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let mut sessions = Sessions::default();
        let mut routes = SessionRoutes::default();
        sessions
            .cancel
            .insert("session".into(), CancellationToken::new());
        let (a, first) = webrtc_signaling::server::test_reply();
        let (b, cancelled) = webrtc_signaling::server::test_reply();
        let (c, last) = webrtc_signaling::server::test_reply();
        for reply in [a, b, c] {
            sessions.delete(&mut routes, "session".into(), reply);
        }
        drop(cancelled);
        let cause = settle_release(async { Err(StreamCenterError::SourceFailed) })
            .await
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<StreamCenterError>(&cause),
            Some(StreamCenterError::SourceFailed)
        ));
        sessions.released(&mut routes, ("session".into(), Err(cause)));
        for reply in [first, last] {
            assert!(matches!(
                reply.await.unwrap(),
                Err(WebRtcSignalingError::OutcomeUnknown)
            ));
        }
        let text = logs.contents();
        assert_eq!(
            text.matches("operation=\"webrtc.release\"").count(),
            1,
            "{text}"
        );
        assert!(text.contains("stream.source_failed"), "{text}");
        assert!(sessions.deleting.is_empty());
    }

    #[tokio::test]
    async fn concurrent_deletes_wait_for_the_same_resource_release() {
        let mut sessions = Sessions::default();
        let mut routes = SessionRoutes::default();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        routes.register(
            1,
            "session".into(),
            "ufrag".into(),
            server_utils::auth::Subject::Internal("owner".into()),
            tx,
        );
        let cancel = CancellationToken::new();
        sessions.cancel.insert("session".into(), cancel.clone());
        let (a, mut first) = webrtc_signaling::server::test_reply();
        let (b, mut second) = webrtc_signaling::server::test_reply();
        sessions.delete(&mut routes, "session".into(), a);
        sessions.delete(&mut routes, "session".into(), b);
        assert!(cancel.is_cancelled());
        assert!(first.try_recv().is_err() && second.try_recv().is_err());
        sessions.released(&mut routes, ("session".into(), Ok(())));
        assert!(first.await.unwrap().unwrap().deleted);
        assert!(second.await.unwrap().unwrap().deleted);
    }
}
