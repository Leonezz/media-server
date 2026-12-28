//! Resolve, authorize and pin the first successful stream for this connection.
//! A session may publish and subscribe to the same stream, with independent tracks.

use std::{net::SocketAddr, sync::Arc, time::Instant};

use moq_adapter::{egress::MoqStandardTrackKind, errors::MoqAdapterError};
use moq_formats::{
    primitives::{RequestId, TrackNamespace},
    transport::error_codes::{PublishDoneCode, RequestErrorCode},
};
use moq_proto::moqt_engine::{MoqtSessionEngine, MoqtSessionEvent};
use server_utils::auth::{AdmissionService, AuthError, Grant};
use server_utils::playback::{Playback, SourceLease};
use stream_center::{errors::StreamCenterError, stream_center::StreamCenterHandle};
use stream_types::{PublicationKey, StreamIdentifier};
use uuid::Uuid;
use yams_diagnostics::{ContextError, ContextFrame, FailureCount, frame, log_failure, reason};

use super::{Timelines, UNSUPPORTED_AUDIO, egress::Egress, ingest::Ingest};
use crate::obs::{MoqSessionObs, MoqSessionRole};

pub(super) type RequestResult<T> = Result<T, Rejection>;

// Only the code and a reviewed static phrase cross the wire. A source, if
// present, is retained until the session owner has decided whether to log.
#[derive(Debug, thiserror::Error)]
#[error("{phrase}")]
pub(super) struct Rejection {
    pub(super) code: RequestErrorCode,
    pub(super) phrase: &'static str,
    source: Option<ContextError>,
}

impl Rejection {
    pub(super) fn new(code: RequestErrorCode, phrase: &'static str) -> Self {
        Self {
            code,
            phrase,
            source: None,
        }
    }

    #[track_caller]
    pub(super) fn caused_by(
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
    fn track(kind: MoqStandardTrackKind, code: RequestErrorCode) -> Self {
        if code == RequestErrorCode::NotSupported {
            let (cause, phrase) = match kind {
                MoqStandardTrackKind::Audio => {
                    (MoqAdapterError::UnsupportedAudioCodec, UNSUPPORTED_AUDIO)
                }
                MoqStandardTrackKind::Video => (
                    MoqAdapterError::UnsupportedVideoCodec,
                    "unsupported video codec",
                ),
                MoqStandardTrackKind::Catalog => (
                    MoqAdapterError::UnsupportedCodec("catalog"),
                    "no supported media codec",
                ),
            };
            let context =
                frame!("moq.select_track", track = kind.track_name()).with_reason(cause.reason());
            return Self::new(code, phrase).caused_by(cause, context);
        }
        Self::new(code, "track request could not be served")
    }

    fn subscription(error: StreamCenterError, stage: &'static str) -> Self {
        let code = match error {
            StreamCenterError::StreamNotFound(_)
            | StreamCenterError::PublicationChanged
            | StreamCenterError::TrackUnavailable => RequestErrorCode::DoesNotExist,
            StreamCenterError::Closed => RequestErrorCode::GoingAway,
            StreamCenterError::Busy => RequestErrorCode::ExcessiveLoad,
            _ => RequestErrorCode::InternalError,
        };
        Self::new(code, "subscription failed").center(error, stage)
    }
}

pub(super) mod admission;
mod discovery;
use admission::{Admission, Prepared, standard_track};
pub(super) use admission::{Admissions, request};
use discovery::Discovery;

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
    timelines: Timelines,
    bound: Option<BoundStream>,
    discovery: Discovery,
    // At most one publication can ever be owned by this pinned session.
    closing_publication: tokio::task::JoinSet<()>,
    failures: FailureCount,
    rejections: FailureCount,
}

impl SessionBindings {
    pub(super) fn new(
        peer_addr: SocketAddr,
        center: StreamCenterHandle,
        auth: AdmissionService,
        playback: Playback,
        timelines: Timelines,
    ) -> Self {
        Self {
            session_id: format!("moq-{}", Uuid::new_v4()),
            peer_addr,
            center,
            auth,
            playback,
            timelines,
            obs: None,
            bound: None,
            discovery: Discovery::default(),
            closing_publication: tokio::task::JoinSet::new(),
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

    pub(super) fn expire_pending_ingest(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        now: Instant,
    ) -> usize {
        match self.bound.as_mut().and_then(|b| b.ingest.as_mut()) {
            Some(ingest) => {
                ingest.expire_fills(moqt, now);
                ingest.expire_pending(now)
            }
            None => 0,
        }
    }

    pub(super) fn egress(&self) -> Option<&Egress> {
        self.bound.as_ref()?.egress.as_ref()
    }

    fn egress_for(&self, id: RequestId) -> Option<&Egress> {
        self.discovery
            .child(id)
            .or_else(|| self.egress().filter(|e| e.is_subscribed(id)))
    }

    pub(super) fn derived_readers(&self) -> impl Iterator<Item = &Egress> {
        self.discovery.readers()
    }

    // Multiple aliases over one generation represent one live interest. A
    // passive discovery or pending PUBLISH never dials or retains a source.
    fn retained_source(&self, key: &PublicationKey) -> Option<Arc<SourceLease>> {
        self.egress()
            .into_iter()
            .chain(self.derived_readers())
            .filter_map(Egress::retained_source)
            .find(|source| source.key() == key)
            .cloned()
    }

    pub(super) fn is_egress_draining(&self) -> bool {
        self.egress().is_some_and(Egress::is_ended)
    }

    pub(super) fn finish_egress(&mut self, moqt: &mut MoqtSessionEngine, code: PublishDoneCode) {
        if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut()) {
            egress.finish(moqt, code);
        }
    }

    pub(super) fn drivers(&mut self) -> (Option<&mut Ingest>, Option<&mut Egress>, &mut Discovery) {
        match self.bound.as_mut() {
            Some(bound) => (
                bound.ingest.as_mut(),
                bound.egress.as_mut(),
                &mut self.discovery,
            ),
            None => (None, None, &mut self.discovery),
        }
    }

    #[cfg(test)]
    pub(super) fn receivers(&mut self) -> (Option<&mut Ingest>, Option<&mut Egress>) {
        let (ingest, egress, _) = self.drivers();
        (ingest, egress)
    }

    pub(super) fn dispatch_pending(&mut self, moqt: &mut MoqtSessionEngine) {
        if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut()) {
            egress.dispatch_pending(moqt, self.obs.as_ref());
        }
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
        self.retire_finished_publication();
    }

    // Only called when the admission queue is idle, after draining a poll's
    // events. Another track might already be waiting for its own policy result.
    pub(super) fn retire_finished_publication(&mut self) {
        let Some(bound) = self.bound.as_mut() else {
            return;
        };
        if let Some(ingest) = bound.ingest.take_if(|ingest| ingest.finished()) {
            // Keep the generation pin and any readers. Closing the publication
            // asynchronously lets the same connection drain its final objects.
            self.closing_publication.spawn(close_publication(
                ingest.publication,
                self.session_id.clone(),
            ));
        }
    }

    fn reject(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        parent: Option<RequestId>,
        error: Rejection,
    ) {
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
        if let Some(parent) = parent {
            if moqt.discovery_update_active(parent, id) {
                moqt.reject_discovery_update(parent, id, error.code);
                self.discovery.cancel(moqt, parent);
                return;
            }
            moqt.reject_update(parent, id, error.code);
            self.discovery.cancel(moqt, parent);
            if let Some(egress) = self.bound.as_mut().and_then(|b| b.egress.as_mut()) {
                egress.cancel(parent);
            }
        } else {
            moqt.reject_request(id, error.code, error.phrase);
        }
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
            MoqtSessionEvent::PublishAccepted {
                request_id,
                track,
                track_alias,
            } => {
                self.accept_offer(moqt, request_id, track, track_alias);
            }
            MoqtSessionEvent::RequestRejected { request_id, .. }
                if self.discovery.rejected(request_id) => {}
            MoqtSessionEvent::RequestCancelled { request_id } => {
                self.discovery.cancel(moqt, request_id);
                if let Some(bound) = self.bound.as_mut() {
                    if let Some(egress) = bound.egress.as_mut() {
                        egress.cancel(request_id);
                    }
                    if let Some(ingest) = bound.ingest.as_mut() {
                        ingest.cancel(moqt, request_id);
                    }
                }
            }
            event => {
                if let Some(ingest) = self.bound.as_mut().and_then(|b| b.ingest.as_mut()) {
                    ingest.notification(moqt, now, event, self.obs.as_ref());
                }
            }
        }
    }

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
        let Admission { event, .. } = work;
        let (id, _) = request(&event).unwrap();
        match event {
            MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                self.publish(request.namespace, grant, resource, |ingest| {
                    ingest
                        .accept_namespace(moqt, id)
                        .map_err(|code| Rejection::new(code, "namespace capacity exhausted"))
                })
            }
            MoqtSessionEvent::PublishRequested { request, .. } => {
                let properties = Ingest::validate_properties(&request.track_properties)
                    .map_err(|code| Rejection::new(code, "unsupported track properties"))?;
                self.publish(request.track.namespace.clone(), grant, resource, |ingest| {
                    ingest
                        .accept_track(moqt, now, request, properties)
                        .map_err(|code| Rejection::new(code, "cannot accept published track"))
                })
            }
            MoqtSessionEvent::SubscriptionUpdated { request_id, update }
                if self.discovery.child(request_id).is_some() =>
            {
                self.discovery
                    .with_child(request_id, |reader| {
                        reader.dispatch_pending(moqt, self.obs.as_ref());
                        if reader.grant.is_expired() || grant.is_expired() {
                            return Err(Rejection::new(
                                RequestErrorCode::ExpiredAuthToken,
                                "authorization expired",
                            ));
                        }
                        if reader
                            .update(moqt, request_id, update)
                            .map_err(|code| Rejection::new(code, "invalid publication update"))?
                        {
                            restrict_expiry(&mut reader.grant, &grant);
                        }
                        Ok(())
                    })
                    .expect("active child")
            }
            event => self.play(moqt, grant, resource, event),
        }
    }

    fn publish(
        &mut self,
        namespace: TrackNamespace,
        grant: Grant,
        resource: Prepared,
        accept: impl FnOnce(&mut Ingest) -> RequestResult<()>,
    ) -> RequestResult<()> {
        if let Some(bound) = &mut self.bound {
            // A reader can still be draining a retired generation. Its aliases
            // and cached bytes cannot be rebound to a different publication.
            let ingest = bound
                .ingest
                .as_mut()
                .filter(|ingest| ingest.namespace == namespace && !ingest.publication.is_closed())
                .ok_or_else(|| {
                    Rejection::new(
                        RequestErrorCode::NotSupported,
                        "session already bound to another publication",
                    )
                })?;
            accept(ingest)?;
            restrict_expiry(&mut ingest.grant, &grant);
            return Ok(());
        }
        let Prepared::Published(publication) = resource else {
            return Err(Rejection::new(
                RequestErrorCode::InternalError,
                "missing publication",
            ));
        };
        let mut ingest = Ingest::new(namespace, *publication, grant);
        accept(&mut ingest)?;
        let mut bound = BoundStream::new(ingest.publication.key().clone());
        if let Some(obs) = &mut self.obs {
            obs.on_stream_bound(
                MoqSessionRole::Publish,
                &bound.publication.stream_id.to_string(),
            );
        }
        bound.ingest = Some(ingest);
        self.bound = Some(bound);
        Ok(())
    }

    fn play(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        grant: Grant,
        resource: Prepared,
        event: MoqtSessionEvent,
    ) -> RequestResult<()> {
        let track = match &event {
            MoqtSessionEvent::SubscribeRequested { request, .. } => &request.track,
            MoqtSessionEvent::FetchRequested { request, .. } => &request.track,
            MoqtSessionEvent::TrackStatusRequested { request, .. } => &request.track,
            MoqtSessionEvent::SubscriptionUpdated { request_id, .. } => self
                .egress()
                .and_then(|e| e.settings(*request_id))
                .map(|(name, _)| name)
                .ok_or_else(|| {
                    Rejection::new(RequestErrorCode::DoesNotExist, "subscription ended")
                })?,
            _ => unreachable!("only play requests reach the playback commit"),
        };
        let kind = standard_track(track)?;
        let namespace = track.namespace.clone();
        let (mut candidate, source) = match resource {
            Prepared::Status(description) => {
                // A read-only query never pins a session, starts a relay, or
                // invents an object timeline for a source with no MoQ readers.
                let MoqtSessionEvent::TrackStatusRequested { request, .. } = event else {
                    unreachable!()
                };
                let timeline = self.timelines.lookup(
                    description.key(),
                    namespace,
                    description.selected_layer.clone(),
                );
                let largest = if let Some(timeline) = timeline {
                    timeline
                        .snapshot(kind, super::timeline::Selection::Status)
                        .map_err(|code| Rejection::track(kind, code))?
                        .largest
                } else {
                    super::timeline::Tracks::announced(&description.snapshot)
                        .check(kind)
                        .map_err(|code| Rejection::track(kind, code))?;
                    None
                };
                moqt.accept_track_status(
                    request.request_id,
                    largest,
                    kind.track_properties(request.include_properties()),
                );
                return Ok(());
            }
            Prepared::Subscribed(timeline, source) => {
                (Some(Egress::new(timeline, grant.clone())), source)
            }
            Prepared::Existing(source) => (None, source),
            Prepared::Published(_) | Prepared::Observed(_) => unreachable!(),
        };
        let egress = match candidate.as_mut() {
            Some(egress) => egress,
            None => {
                let egress = self
                    .bound
                    .as_mut()
                    .and_then(|b| b.egress.as_mut())
                    .ok_or_else(|| {
                        Rejection::new(RequestErrorCode::DoesNotExist, "missing subscription")
                    })?;
                if egress.timeline.namespace() != &namespace {
                    return Err(Rejection::new(
                        RequestErrorCode::Unauthorized,
                        "track namespace changed",
                    ));
                }
                egress.dispatch_pending(moqt, self.obs.as_ref());
                egress
            }
        };
        if grant.is_expired() || egress.grant.is_expired() {
            return Err(Rejection::new(
                RequestErrorCode::ExpiredAuthToken,
                "authorization expired",
            ));
        }
        let accepted = match event {
            MoqtSessionEvent::SubscribeRequested { request, .. } => {
                egress.subscribe(moqt, request, kind)
            }
            MoqtSessionEvent::SubscriptionUpdated { request_id, update } => {
                egress.update(moqt, request_id, update)
            }
            MoqtSessionEvent::FetchRequested { request, .. } => egress.fetch(moqt, &request, kind),
            MoqtSessionEvent::TrackStatusRequested { request, .. } => {
                egress.status(moqt, &request, kind)
            }
            _ => unreachable!(),
        }
        .map_err(|code| Rejection::track(kind, code))?;
        if !accepted {
            return Ok(());
        }
        egress.attach_source(source);
        restrict_expiry(&mut egress.grant, &grant);
        // Refused requests leave neither a generation binding nor a source lease.
        if let Some(egress) = candidate {
            egress.timeline.claim();
            let stream = self
                .bound
                .get_or_insert_with(|| BoundStream::new(egress.timeline.publication().clone()));
            if let Some(obs) = &mut self.obs {
                obs.on_stream_bound(
                    MoqSessionRole::Play,
                    &stream.publication.stream_id.to_string(),
                );
            }
            stream.egress = Some(egress);
        }
        Ok(())
    }

    fn exact_stream(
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
        Ok(id)
    }

    fn resolve_stream(
        &self,
        namespace: &TrackNamespace,
        error: RequestErrorCode,
    ) -> RequestResult<StreamIdentifier> {
        let id = Self::exact_stream(namespace, error)?;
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

    // A terminal media request must not close unrelated discovery streams.
    // Release the finished reader, preserving the media binding's generation.
    pub(super) async fn keep_discovering(&mut self) -> bool {
        if self.discovery.is_empty() {
            return false;
        }
        if let Some(egress) = self
            .bound
            .as_mut()
            .and_then(|b| b.egress.take_if(|e| e.is_ended()))
        {
            close_reader(egress, &self.session_id).await;
        }
        true
    }

    pub(super) async fn close(mut self) {
        self.discovery.shutdown(&self.session_id).await;
        if let Some(bound) = self.bound {
            if let Some(egress) = bound.egress {
                close_reader(egress, &self.session_id).await;
            }
            if let Some(ingest) = bound.ingest {
                close_publication(ingest.publication, self.session_id).await;
            }
        }
        while let Some(result) = self.closing_publication.join_next().await {
            if let Err(error) = result {
                yams_diagnostics::log_task_exit!("moq.unpublish", &error);
            }
        }
    }
}

async fn close_reader(egress: Egress, session: &str) {
    if let Err(error) = egress.timeline.close().await {
        log_failure!(
            DEBUG,
            "moq.unsubscribe",
            &error,
            error.reason(),
            "MoQ subscription close was not confirmed",
            session = session
        );
    }
}

async fn close_publication(publication: stream_center::events::Publication, session: String) {
    if let Err(error) = publication.close().await {
        log_failure!(
            WARN,
            "moq.unpublish",
            &error,
            error.reason(),
            "MoQ publication close was not confirmed",
            session = session.as_str()
        );
    }
}

// A shared stream can never outlive the shortest grant that contributes to it.
pub(super) fn restrict_expiry(current: &mut Grant, fresh: &Grant) {
    current.expires_at = current.expires_at.into_iter().chain(fresh.expires_at).min();
}
