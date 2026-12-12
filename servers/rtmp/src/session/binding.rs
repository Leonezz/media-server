//! Translation between engine events, authorization and StreamCenter roles.
use std::{collections::HashMap, time::Instant};

use server_utils::auth::{AuthAction, AuthCredential, AuthDecision, AuthProtocol, AuthRequest};
use stream_center::{
    events::{EndpointInfo, MediaReceiver},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{EGRESS_BATCH_CAP, RtmpSession};
use crate::{
    engine::{RtmpEngineEvent, RtmpPublishReply},
    errors::{RtmpServerError, RtmpServerResult},
};

#[derive(Debug)]
pub(super) enum ActiveStreamRole {
    Idle,
    Publishing {
        stream_id: StreamIdentifier,
        frame_sender: mpsc::Sender<MediaFrame>,
    },
    Playing {
        play_id: Uuid,
        frame_receiver: MediaReceiver,
    },
}

impl ActiveStreamRole {
    pub(super) async fn recv_play_batch(&mut self, dst: &mut Vec<MediaFrame>) -> usize {
        match self {
            ActiveStreamRole::Playing { frame_receiver, .. } => {
                dst.clear();
                frame_receiver.recv_many(dst, EGRESS_BATCH_CAP).await
            }
            _ => std::future::pending().await,
        }
    }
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
                let _ = self.teardown_active_role().await;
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
                let _ = self.teardown_active_role().await;
                self.obs.on_stream_deleted();
            }
            RtmpEngineEvent::IngressMediaFrames(frames) => {
                let ActiveStreamRole::Publishing { frame_sender, .. } = &self.role else {
                    return Ok(());
                };
                for frame in frames {
                    self.obs.on_ingress_frame(&frame);
                    frame_sender.send(frame).await.map_err(|err| {
                        tracing::error!("send media frame to stream center failed: {:?}", err);
                        RtmpServerError::ChannelSendFailed {
                            backtrace: std::backtrace::Backtrace::capture(),
                        }
                    })?;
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

        let _ = self.teardown_active_role().await;
        match StreamCenter::publish_with_endpoint(
            &self.stream_center_event_sender,
            PublishProtocol::RTMP,
            &stream_id,
            self.endpoint(),
            &context,
        )
        .await
        {
            Ok(response) => {
                self.obs.on_publish_started(&stream_id.to_string());
                self.role = ActiveStreamRole::Publishing {
                    stream_id,
                    frame_sender: response.frame_sender,
                };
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
            let _ = self.engine.reject_play_auth(Instant::now(), &reason);
            return Err(RtmpServerError::AuthDenied(reason));
        }

        let _ = self.teardown_active_role().await;
        match StreamCenter::subscribe_with_endpoint(
            &self.stream_center_event_sender,
            PlayProtocol::RTMP,
            &stream_id,
            self.endpoint(),
            &context,
        )
        .await
        {
            Ok(response) => {
                self.obs
                    .on_play_started(&stream_id.to_string(), response.subscribe_id);
                self.role = ActiveStreamRole::Playing {
                    play_id: response.subscribe_id,
                    frame_receiver: response.media_receiver,
                };
                self.engine.accept_play(Instant::now())
            }
            Err(err) => {
                tracing::warn!(%stream_id, ?err, "rtmp subscribe failed");
                self.engine.reject_play_not_found(Instant::now())
            }
        }
    }

    pub(super) async fn teardown_active_role(&mut self) -> RtmpServerResult<()> {
        let role = std::mem::replace(&mut self.role, ActiveStreamRole::Idle);
        if let ActiveStreamRole::Publishing { stream_id, .. } = role {
            StreamCenter::unpublish(&self.stream_center_event_sender, &stream_id).await?;
        }
        Ok(())
    }
}
