//! Translation between engine events, authorization and StreamCenter roles.
use std::{collections::HashMap, time::Instant};

use server_utils::auth::{AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{
        EndpointInfo, Publication, PublishRequest, SubscribeCondition, SubscribeRequest,
        Subscription,
    },
    gop::MediaFrame,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};

use super::{EGRESS_BATCH_CAP, RtmpSession};
use crate::{
    engine::{RtmpEngineEvent, RtmpPublishReply, RtmpSessionEngine},
    errors::{RtmpServerError, RtmpServerResult},
};

#[derive(Debug)]
pub(super) enum ActiveStreamRole {
    Idle,
    Publishing(Publication),
    Playing(Subscription),
}

impl ActiveStreamRole {
    pub(super) async fn recv_play_batch(
        &mut self,
        dst: &mut Vec<MediaFrame>,
    ) -> StreamCenterResult<usize> {
        match self {
            ActiveStreamRole::Playing(subscription) => {
                dst.clear();
                subscription.recv_many(dst, EGRESS_BATCH_CAP).await
            }
            _ => std::future::pending().await,
        }
    }
}

pub(super) fn reject_subscription(
    engine: &mut RtmpSessionEngine,
    error: StreamCenterError,
) -> RtmpServerResult<()> {
    let now = Instant::now();
    let reason = match error {
        StreamCenterError::StreamNotFound(_) => return engine.reject_play_not_found(now),
        StreamCenterError::Busy => "stream service is busy",
        StreamCenterError::Closed => "stream service is unavailable",
        _ => "could not subscribe to stream",
    };
    engine.reject_play(now, reason)
}

impl RtmpSession {
    pub(super) async fn handle_engine_event(
        &mut self,
        event: RtmpEngineEvent,
    ) -> RtmpServerResult<()> {
        match event {
            RtmpEngineEvent::HandshakeCompleted { mode } => {
                tracing::debug!("rtmp handshake completed ({:?})", mode);
                self.obs.on_handshake_done();
            }
            RtmpEngineEvent::Connected(info) => {
                self.obs.on_connected(&info);
                tracing::info!("rtmp connect done: {:?}", info);
            }
            RtmpEngineEvent::PublishRequested {
                app,
                stream_name,
                stream_context,
                reply,
            } => {
                self.handle_publish_requested(
                    StreamIdentifier { app, stream_name },
                    stream_context,
                    reply,
                )
                .await?;
            }
            RtmpEngineEvent::UnpublishRequested { .. } => {
                self.teardown_active_role().await?;
            }
            RtmpEngineEvent::PlayRequested {
                app,
                stream_name,
                stream_context,
                ..
            } => {
                self.handle_play_requested(StreamIdentifier { app, stream_name }, stream_context)
                    .await?;
            }
            RtmpEngineEvent::StreamDeleted { .. } => {
                self.teardown_active_role().await?;
                self.obs.on_stream_deleted();
            }
            RtmpEngineEvent::IngressMediaFrames(frames) => {
                let ActiveStreamRole::Publishing(publication) = &self.role else {
                    return Ok(());
                };
                for frame in frames {
                    self.obs.on_ingress_frame(&frame);
                    publication.send(frame).await?;
                }
            }
        }
        Ok(())
    }

    async fn authorize(
        &self,
        action: AuthAction,
        id: &StreamIdentifier,
        context: &HashMap<String, String>,
    ) -> Result<(), String> {
        let request = AuthRequest::new(AuthProtocol::Rtmp, action)
            .with_stream(id.app.clone(), id.stream_name.clone())
            .with_peer_addr(self.peer_addr)
            .with_credential(AuthCredential::from_query_params(context))
            .with_query_params(context.clone());

        match self.auth.authenticate(&request).await {
            AuthDecision::Allow => Ok(()),
            AuthDecision::Unauthorized { reason, .. } | AuthDecision::Forbidden { reason } => {
                Err(reason)
            }
        }
    }

    fn endpoint(&self) -> EndpointInfo {
        EndpointInfo::new(Some(self.obs.session_id().to_owned()), self.peer_addr)
    }

    async fn handle_publish_requested(
        &mut self,
        stream_id: StreamIdentifier,
        context: HashMap<String, String>,
        reply: RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        if let Err(reason) = self
            .authorize(AuthAction::Publish, &stream_id, &context)
            .await
        {
            let _ = self.engine.reject_publish(Instant::now(), &reply, &reason);
            return Err(RtmpServerError::AuthDenied(reason));
        }

        self.teardown_active_role().await?;
        let request = PublishRequest {
            protocol: PublishProtocol::RTMP,
            stream_id,
            endpoint: self.endpoint(),
            track_ids: Default::default(),
        };
        match self.center.publish(request).await {
            Ok(mut publication) => {
                publication.ignore_control();
                self.obs
                    .on_publish_started(&publication.key().stream_id.to_string());
                self.role = ActiveStreamRole::Publishing(publication);
                self.engine.accept_publish(Instant::now(), &reply)
            }
            Err(err) => {
                let reason = err.to_string();
                self.engine
                    .reject_publish(Instant::now(), &reply, &reason)?;
                if matches!(reply, RtmpPublishReply::Call { .. }) {
                    // Preserve legacy `releaseStream` / `FCPublish` behavior where call errors
                    // return `_error` without tearing down the TCP connection immediately.
                    Ok(())
                } else {
                    Err(err.into())
                }
            }
        }
    }

    async fn handle_play_requested(
        &mut self,
        stream_id: StreamIdentifier,
        context: HashMap<String, String>,
    ) -> RtmpServerResult<()> {
        if let Err(reason) = self.authorize(AuthAction::Play, &stream_id, &context).await {
            let _ = self.engine.reject_play(Instant::now(), &reason);
            return Err(RtmpServerError::AuthDenied(reason));
        }

        self.teardown_active_role().await?;
        let request = SubscribeRequest {
            protocol: PlayProtocol::RTMP,
            stream_id: stream_id.clone(),
            endpoint: self.endpoint(),
            context,
            condition: SubscribeCondition::Current,
        };
        match self.center.subscribe(request).await {
            Ok(subscription) => {
                self.obs
                    .on_play_started(&stream_id.to_string(), subscription.id());
                self.role = ActiveStreamRole::Playing(subscription);
                self.engine.accept_play(Instant::now())
            }
            Err(err) => {
                tracing::warn!(%stream_id, ?err, "rtmp subscribe failed");
                reject_subscription(&mut self.engine, err)
            }
        }
    }

    pub(super) async fn teardown_active_role(&mut self) -> RtmpServerResult<()> {
        let role = std::mem::replace(&mut self.role, ActiveStreamRole::Idle);
        match role {
            ActiveStreamRole::Publishing(publication) => publication.close().await?,
            ActiveStreamRole::Playing(subscription) => subscription.close().await?,
            ActiveStreamRole::Idle => {}
        }
        Ok(())
    }
}
