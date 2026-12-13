//! Translation between engine events, authorization and StreamCenter roles.
use std::time::Instant;

use server_utils::auth::{
    AuthCredential, AuthProtocol, PlayIntent, PublishIntent, RequestMeta, authorize,
};
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::{Publication, PublishRequest, SubscribeRequest, Subscription},
    gop::MediaFrame,
    stream_source::{PlayProtocol, PublishProtocol},
};

use stream_types::EndpointInfo;

use super::{EGRESS_BATCH_CAP, RtmpSession};
use crate::{
    engine::{RtmpEngineEvent, RtmpPublishReply, RtmpSessionEngine},
    errors::RtmpServerResult,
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
            }
            RtmpEngineEvent::PublishRequested {
                intent,
                credential,
                reply,
            } => {
                self.handle_publish_requested(intent, credential, reply)
                    .await?;
            }
            RtmpEngineEvent::UnpublishRequested => {
                self.teardown_active_role().await?;
            }
            RtmpEngineEvent::PlayRequested {
                intent, credential, ..
            } => {
                self.handle_play_requested(intent, credential).await?;
            }
            RtmpEngineEvent::StreamDeleted => {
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

    fn request_meta(&self) -> RequestMeta {
        RequestMeta::new(
            AuthProtocol::Rtmp,
            self.peer_addr,
            Some(self.obs.session_id().to_owned()),
        )
    }

    async fn handle_publish_requested(
        &mut self,
        intent: PublishIntent,
        credential: AuthCredential,
        reply: RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        let authorized = match authorize(&self.auth, self.request_meta(), intent, &credential).await
        {
            Ok(request) => request,
            Err(error) => {
                self.engine
                    .reject_publish(Instant::now(), &reply, &error.to_string())?;
                return Err(error.into());
            }
        };
        let (meta, intent, grant) = authorized.into_parts();
        self.teardown_active_role().await?;
        let mut request = PublishRequest::new(PublishProtocol::RTMP, intent.stream);
        request.endpoint = EndpointInfo::new(meta.session_id, meta.peer_addr);
        request.attributes = grant.attributes;
        match self.center.publish(request).await {
            Ok(mut publication) => {
                publication.ignore_control();
                self.obs
                    .on_publish_started(&publication.key().stream_id.to_string());
                self.role = ActiveStreamRole::Publishing(publication);
                self.engine.accept_publish(Instant::now(), &reply)
            }
            Err(err) => {
                let reason = match err {
                    StreamCenterError::DuplicateStream(_) => "stream already published",
                    StreamCenterError::Busy => "stream service is busy",
                    _ => "could not publish stream",
                };
                self.engine.reject_publish(Instant::now(), &reply, reason)?;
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
        intent: PlayIntent,
        credential: AuthCredential,
    ) -> RtmpServerResult<()> {
        let authorized = match authorize(&self.auth, self.request_meta(), intent, &credential).await
        {
            Ok(request) => request,
            Err(error) => {
                self.engine
                    .reject_play(Instant::now(), &error.to_string())?;
                return Err(error.into());
            }
        };
        let (meta, intent, grant) = authorized.into_parts();
        self.teardown_active_role().await?;
        let mut request =
            SubscribeRequest::current(PlayProtocol::RTMP, intent.stream, intent.options);
        request.endpoint = EndpointInfo::new(meta.session_id, meta.peer_addr);
        request.attributes = grant.attributes;
        match self.center.subscribe(request).await {
            Ok(subscription) => {
                self.obs.on_play_started(
                    &subscription.publication().stream_id.to_string(),
                    subscription.id(),
                );
                self.role = ActiveStreamRole::Playing(subscription);
                self.engine.accept_play(Instant::now())
            }
            Err(err) => reject_subscription(&mut self.engine, err),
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
