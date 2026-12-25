//! Resolve, authorize and pin the first successful stream for this connection.
//! A session may publish and subscribe to the same stream, with independent tracks.

use std::{net::SocketAddr, time::Instant};

use moq_adapter::{egress::MoqStandardTrackKind, errors::MoqAdapterError};
use moq_formats::{
    primitives::{RequestId, TrackNamespace},
    transport::{
        data_streams::ObjectStatus, error_codes::RequestErrorCode, params::MessageParameter,
    },
};
use moq_proto::moqt_engine::{MoqtSessionEngine, MoqtSessionEvent};
use server_utils::auth::{AdmissionService, AuthError, Grant};
use server_utils::playback::Playback;
use stream_center::{
    errors::{StreamCenterError, StreamCenterResult},
    events::PublicationKey,
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
};
use stream_types::StreamIdentifier;
use uuid::Uuid;
use yams_diagnostics::{ContextError, ContextFrame, FailureCount, frame, log_failure, reason};

use super::{
    UNSUPPORTED_AUDIO,
    egress::{Egress, SourceNeed},
    ingest::Ingest,
};
use crate::obs::{MoqSessionObs, MoqSessionRole};

type RequestResult<T> = Result<T, Rejection>;

// Only the code and a reviewed static phrase cross the wire. A source, if
// present, is retained until the session owner has decided whether to log.
#[derive(Debug, thiserror::Error)]
#[error("{phrase}")]
pub(super) struct Rejection {
    code: RequestErrorCode,
    phrase: &'static str,
    source: Option<ContextError>,
}

impl Rejection {
    fn new(code: RequestErrorCode, phrase: &'static str) -> Self {
        Self {
            code,
            phrase,
            source: None,
        }
    }

    #[track_caller]
    fn caused_by(
        mut self,
        error: impl std::error::Error + Send + Sync + 'static,
        frame: ContextFrame,
    ) -> Self {
        self.source = Some(ContextError::with_frame(error, frame));
        self
    }

    #[track_caller]
    fn center(self, error: StreamCenterError, stage: &'static str) -> Self {
        let frame = ContextFrame::new(stage).with_reason(error.reason());
        self.caused_by(error, frame)
    }

    #[track_caller]
    fn subscription(error: StreamCenterError, stage: &'static str) -> Self {
        let code = match error {
            StreamCenterError::StreamNotFound(_)
            | StreamCenterError::PublicationChanged
            | StreamCenterError::TrackUnavailable => RequestErrorCode::TrackDoesNotExist,
            StreamCenterError::Closed => RequestErrorCode::GoingAway,
            _ => RequestErrorCode::InternalError,
        };
        Self::new(code, "subscription failed").center(error, stage)
    }
}

mod admission;
pub(super) use admission::Admissions;
use admission::{Admission, Prepared, request, standard_track};

struct BoundStream {
    publication: PublicationKey,
    ingest: Option<Ingest>,
    egress: Option<Egress>,
}

impl BoundStream {
    fn new(publication: PublicationKey) -> Self {
        Self {
            publication,
            ingest: None,
            egress: None,
        }
    }
}

pub(super) struct SessionBindings {
    pub(super) session_id: String,
    pub(super) peer_addr: SocketAddr,
    pub(super) obs: Option<MoqSessionObs>,
    center: StreamCenterHandle,
    auth: AdmissionService,
    playback: Playback,
    bound: Option<BoundStream>,
    failures: FailureCount,
    rejections: FailureCount,
}

impl SessionBindings {
    pub(super) fn new(
        peer_addr: SocketAddr,
        center: StreamCenterHandle,
        auth: AdmissionService,
        playback: Playback,
    ) -> Self {
        Self {
            session_id: format!("moq-{}", Uuid::new_v4()),
            peer_addr,
            center,
            auth,
            playback,
            obs: None,
            bound: None,
            failures: FailureCount::default(),
            rejections: FailureCount::default(),
        }
    }

    pub(super) fn ingest(&self) -> Option<&Ingest> {
        self.bound.as_ref()?.ingest.as_ref()
    }

    pub(super) fn next_ingest_expiry(&self) -> Option<Instant> {
        self.ingest().and_then(Ingest::next_expiry_deadline)
    }

    pub(super) fn expire_pending_ingest(&mut self, now: Instant) -> usize {
        match self.bound.as_mut().and_then(|b| b.ingest.as_mut()) {
            Some(ingest) => ingest.expire_pending(now),
            None => 0,
        }
    }

    pub(super) fn egress(&self) -> Option<&Egress> {
        self.bound.as_ref()?.egress.as_ref()
    }

    pub(super) fn is_egress_draining(&self) -> bool {
        self.egress().is_some_and(Egress::is_ended)
    }

    pub(super) fn mark_egress_ended(&mut self, moqt: &mut MoqtSessionEngine) {
        if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut()) {
            egress.mark_ended(moqt);
        }
    }

    pub(super) fn receivers(&mut self) -> (Option<&mut Ingest>, Option<&mut Egress>) {
        match self.bound.as_mut() {
            Some(bound) => (bound.ingest.as_mut(), bound.egress.as_mut()),
            None => (None, None),
        }
    }

    pub(super) fn dispatch_batch(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        frame: MediaFrame,
    ) -> StreamCenterResult<()> {
        if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut()) {
            egress.dispatch_batch(moqt, self.obs.as_ref(), frame)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn handle_event(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        event: MoqtSessionEvent,
    ) {
        let mut queue = Admissions::default();
        queue.dispatch(self, moqt, now, event);
        while !queue.is_idle() {
            let result = queue.next().await;
            queue.complete(self, moqt, now, result);
        }
    }

    fn reject(&mut self, moqt: &mut MoqtSessionEngine, id: RequestId, error: Rejection) {
        let status = error.code.to_code();
        let internal = error.code == RequestErrorCode::InternalError
            || matches!(
                yams_diagnostics::find_source::<AuthError>(&error),
                Some(AuthError::Unavailable { .. })
            );
        if internal {
            if let Some(count) = self.failures.record() {
                log_failure!(
                    WARN,
                    "moq.request",
                    &error,
                    reason!("moq.request_failed"),
                    "MoQ request failed",
                    session = self.session_id.as_str(),
                    request_id = id.0,
                    status = status,
                    count = count,
                    reason = error.phrase
                );
            }
        } else if let Some(count) = self.rejections.record() {
            log_failure!(
                DEBUG,
                "moq.request",
                &error,
                reason!("moq.request_rejected"),
                "MoQ request rejected",
                session = self.session_id.as_str(),
                request_id = id.0,
                status = status,
                count = count,
                reason = error.phrase
            );
        }
        moqt.reject_request(id, error.code, error.phrase);
    }

    fn notification(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        event: MoqtSessionEvent,
    ) {
        match event {
            MoqtSessionEvent::SetupCompleted { version } => {
                if let Some(obs) = &mut self.obs {
                    obs.on_setup_completed(now, version.to_string());
                }
            }
            MoqtSessionEvent::ServerSubscribeAccepted { .. } => {
                tracing::debug!(session = %self.session_id, "upstream MoQ publisher accepted server SUBSCRIBE");
            }
            MoqtSessionEvent::InboundObject {
                status: ObjectStatus::Normal,
                track,
                track_alias,
                group_id,
                object_id,
                properties,
                payload,
                ..
            } => {
                if let Some(ingest) = self.bound.as_mut().and_then(|b| b.ingest.as_mut()) {
                    if let Some(obs) = &self.obs {
                        obs.on_media_received(now, payload.len());
                    }
                    ingest.push_object(
                        moqt,
                        now,
                        track,
                        track_alias,
                        group_id,
                        object_id,
                        &properties,
                        payload,
                    );
                }
            }
            MoqtSessionEvent::SubscriberRequestedNewGroup { request_id } => {
                // An initial new-group parameter is also emitted before authorization.
                // Only forward updates for requests that have already been accepted.
                if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut())
                    && egress.is_subscribed(request_id)
                {
                    egress.request_keyframe();
                }
            }
            MoqtSessionEvent::RequestCancelled { request_id } => {
                if let Some(bound) = self.bound.as_mut() {
                    if let Some(egress) = bound.egress.as_mut() {
                        egress.cancel(request_id);
                    }
                    if let Some(ingest) = bound.ingest.as_mut() {
                        ingest.cancel_track(request_id);
                    }
                }
            }
            // Live publishers can shed an old GOP under congestion. No FIN
            // or synthetic media is delivered for the discarded suffix.
            MoqtSessionEvent::InboundDataReset { .. }
            | MoqtSessionEvent::InboundObject { .. }
            | MoqtSessionEvent::PublishRequested { .. }
            | MoqtSessionEvent::PublishNamespaceRequested { .. }
            | MoqtSessionEvent::SubscribeRequested { .. }
            | MoqtSessionEvent::FetchRequested { .. }
            | MoqtSessionEvent::FetchAccepted { .. }
            | MoqtSessionEvent::PublishNamespaceAccepted { .. }
            | MoqtSessionEvent::PublishAccepted { .. }
            | MoqtSessionEvent::RequestRejected { .. }
            | MoqtSessionEvent::InboundFetchObject { .. }
            | MoqtSessionEvent::FetchStreamFinished { .. }
            | MoqtSessionEvent::GoawayReceived { .. } => {}
        }
    }

    /// Resolve an immutable native target before handing any work to a task.
    pub(super) fn expires_at(&self) -> Option<tokio::time::Instant> {
        self.ingest()
            .and_then(|i| i.grant.expires_at)
            .into_iter()
            .chain(self.egress().and_then(|e| e.grant.expires_at))
            .min()
    }

    fn commit(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
        work: Admission,
        grant: Grant,
        resource: Prepared,
    ) -> RequestResult<()> {
        let Admission { event, fetch, .. } = work;
        let (id, _) = request(&event).unwrap();
        match event {
            MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                let ingest = self.publisher(&request.namespace, grant, resource)?;
                moqt.accept_publish_namespace(id);
                ingest.subscribe_catalog(moqt);
            }
            MoqtSessionEvent::PublishRequested { request, .. } => {
                if !self
                    .publisher(&request.track.namespace, grant, resource)?
                    .accept_track(moqt, now, request)
                {
                    return Err(Rejection::new(
                        RequestErrorCode::NotSupported,
                        "too many published tracks",
                    ));
                }
            }
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                let kind = standard_track(&request.track)?;
                let wants_keyframe = request
                    .parameters
                    .iter()
                    .any(|p| matches!(p, MessageParameter::NewGroupRequest(_)));
                let need = SourceNeed::for_subscribe(&request);
                let egress = self.subscriber(moqt, grant, resource, kind, need)?;
                egress.subscribe(moqt, request, kind);
                if wants_keyframe {
                    egress.request_keyframe();
                }
            }
            MoqtSessionEvent::FetchRequested { request, .. } => {
                let (kind, start, end) = fetch.unwrap();
                self.subscriber(moqt, grant, resource, kind, SourceNeed::Local)?
                    .fetch(moqt, &request, kind, start, end);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn publisher(
        &mut self,
        namespace: &TrackNamespace,
        grant: Grant,
        resource: Prepared,
    ) -> RequestResult<&mut Ingest> {
        let slot = match &mut self.bound {
            // A subscriber can keep draining a retired generation. A fresh publication
            // would give its old aliases and cache a second, unrelated owner.
            Some(bound) => {
                return match &mut bound.ingest {
                    Some(ingest) if !ingest.publication.is_closed() => {
                        restrict_expiry(&mut ingest.grant, &grant);
                        Ok(ingest)
                    }
                    _ => Err(Rejection::new(
                        RequestErrorCode::NotSupported,
                        "session already bound to another publication",
                    )),
                };
            }
            slot => slot,
        };
        let Prepared::Published(publication) = resource else {
            return Err(Rejection::new(
                RequestErrorCode::InternalError,
                "missing publication",
            ));
        };
        if let Some(obs) = &mut self.obs {
            obs.on_stream_bound(
                MoqSessionRole::Publish,
                &publication.key().stream_id.to_string(),
            );
        }
        let stream = slot.insert(BoundStream::new(publication.key().clone()));
        Ok(stream
            .ingest
            .insert(Ingest::new(namespace.clone(), *publication, grant)))
    }

    fn subscriber(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        grant: Grant,
        resource: Prepared,
        kind: MoqStandardTrackKind,
        need: SourceNeed,
    ) -> RequestResult<&mut Egress> {
        let check_track = |egress: &Egress| {
            if egress.supports(kind) {
                return Ok(());
            }
            let cause = MoqAdapterError::UnsupportedAudioCodec;
            let context =
                frame!("moq.select_track", track = kind.track_name()).with_reason(cause.reason());
            Err(
                Rejection::new(RequestErrorCode::NotSupported, UNSUPPORTED_AUDIO)
                    .caused_by(cause, context),
            )
        };
        let slot = match &mut self.bound {
            Some(BoundStream {
                egress: Some(egress),
                ..
            }) => {
                egress
                    .dispatch_pending(moqt, self.obs.as_ref())
                    .map_err(|err| {
                        Rejection::new(RequestErrorCode::InternalError, "pending delivery failed")
                            .center(err, "moq.dispatch_pending")
                    })?;
                check_track(egress)?;
                if need == SourceNeed::Live
                    && let Prepared::Existing(source) = resource
                {
                    egress.attach_source(source);
                }
                restrict_expiry(&mut egress.grant, &grant);
                return Ok(egress);
            }
            slot => slot,
        };
        let Prepared::Subscribed(subscription, source) = resource else {
            return Err(Rejection::new(
                RequestErrorCode::InternalError,
                "missing subscription",
            ));
        };
        let egress = Egress::new(*subscription, moqt, grant, source).map_err(|err| {
            Rejection::new(RequestErrorCode::InternalError, "initial delivery failed")
                .center(err, "moq.initial_snapshot")
        })?;
        // A refused first request must not pin the session or retain its subscription.
        check_track(&egress)?;
        let stream =
            slot.get_or_insert_with(|| BoundStream::new(egress.subscription.publication().clone()));
        if let Some(obs) = &mut self.obs {
            obs.on_stream_bound(
                MoqSessionRole::Play,
                &stream.publication.stream_id.to_string(),
            );
        }
        Ok(stream.egress.insert(egress))
    }

    fn resolve_stream(
        &self,
        namespace: &TrackNamespace,
        error: RequestErrorCode,
    ) -> RequestResult<StreamIdentifier> {
        let invalid = || Rejection::new(error, "invalid namespace");
        // Only the canonical three-field YAMS namespace can become an authorized target.
        if namespace.0.len() != 3 {
            return Err(invalid());
        }
        let (app, name) = namespace.to_yams_stream().ok_or_else(invalid)?;
        let id = StreamIdentifier::new(app.to_owned(), name.to_owned()).map_err(|error| {
            invalid().caused_by(
                error,
                frame!("moq.namespace").with_reason(reason!("moq.invalid_namespace")),
            )
        })?;
        if self
            .bound
            .as_ref()
            .is_some_and(|bound| bound.publication.stream_id != id)
        {
            let code = if self.is_egress_draining() {
                RequestErrorCode::GoingAway
            } else {
                RequestErrorCode::NotSupported
            };
            return Err(Rejection::new(
                code,
                "only one stream per MoQ session is supported",
            ));
        }
        Ok(id)
    }

    pub(super) async fn close(self) {
        if let Some(bound) = self.bound {
            if let Some(egress) = bound.egress
                && let Err(error) = egress.subscription.close().await
            {
                log_failure!(
                    DEBUG,
                    "moq.unsubscribe",
                    &error,
                    error.reason(),
                    "MoQ subscription close was not confirmed",
                    session = self.session_id.as_str()
                );
            }
            if let Some(ingest) = bound.ingest
                && let Err(error) = ingest.publication.close().await
            {
                log_failure!(
                    WARN,
                    "moq.unpublish",
                    &error,
                    error.reason(),
                    "MoQ publication close was not confirmed",
                    session = self.session_id.as_str()
                );
            }
        }
    }
}

// A shared stream can never outlive the shortest grant that contributes to it.
fn restrict_expiry(current: &mut Grant, fresh: &Grant) {
    current.expires_at = current.expires_at.into_iter().chain(fresh.expires_at).min();
}
