//! SUBSCRIBE_TRACKS is a discovery request. Only a separately authorized
//! child can register a reader, and only PUBLISH_OK transfers it to delivery.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::poll_fn,
    task::Poll,
    time::Duration,
};

use moq_adapter::{
    codec_bridge::supports_audio_codec,
    egress::{MoqStandardTrackKind as Kind, SubscriptionSettings},
};
use moq_formats::{
    primitives::{FullTrackName, RequestId, TrackAlias},
    transport::{
        error_codes::PublishDoneCode,
        messages::{RequestUpdateMessage, SubscribeTracksRequest},
        params::MessageParameter,
    },
};
use moq_proto::moqt_engine::MoqtSessionEngine;
use server_utils::auth::{AdmissionService, Grant};
use stream_center::events::{PrimaryCodecs, ResourceLifetime, SubscribeRequest};
use stream_center::stream_source::PlayProtocol;
use stream_types::{EndpointInfo, PublicationKey};
use tokio::{
    task::{AbortHandle, Id, JoinError, JoinSet},
    time::Instant,
};
use tokio_util::sync::ReusableBoxFuture;
use yams_diagnostics::log_task_exit;

use super::{
    AuthorizedInterest, Discovery, InterestKind, Observation, SessionBindings, play_intent,
    restrict_expiry,
};
use crate::session::{
    MAX_DERIVED_SUBSCRIPTIONS, MAX_NAMESPACE_REQUESTS,
    binding::{
        admission::{register_reader, subscription_target},
        close_reader,
    },
    egress::{Egress, TrackStart, needs_source},
    timeline::{Selection, Timeline},
};

// Apply a single quota across outstanding and established child streams.
// Incomplete registrations have a separate task quota and a finite deadline.
const OFFER_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct TrackInterest {
    // Retain only parameters the PUBLISH grammar permits. In particular,
    // never send the subscriber's credential back on the child request.
    request: SubscribeTracksRequest,
    pub(super) current: Observation,
    preparing: Option<AbortHandle>,
    // §9.5.2: A prefix can change away and back while this source is alive.
    // Retain sent and skipped names until the corresponding generation closes.
    seen: HashMap<PublicationKey, (ResourceLifetime, HashSet<Kind>)>,
}

impl TrackInterest {
    pub(super) fn new(mut request: SubscribeTracksRequest, scope: &AuthorizedInterest) -> Self {
        request.namespace_prefix = scope.namespace.clone();
        request.parameters.retain(|p| {
            matches!(
                p,
                MessageParameter::ObjectDeliveryTimeout(_)
                    | MessageParameter::SubgroupDeliveryTimeout(_)
                    | MessageParameter::Paused(_)
                    | MessageParameter::SubscriberPriority(_)
                    | MessageParameter::LocationFilter(_)
                    | MessageParameter::GroupOrder(_)
                    | MessageParameter::FillParameters(_)
                    | MessageParameter::IncludeProperties(_)
            )
        });
        Self {
            request,
            current: None,
            preparing: None,
            seen: HashMap::new(),
        }
    }

    pub(super) fn update(&mut self, scope: &AuthorizedInterest, update: &RequestUpdateMessage) {
        self.request.namespace_prefix = scope.namespace.clone();
        for p in &update.parameters {
            if matches!(p, MessageParameter::Paused(_)) {
                self.request
                    .parameters
                    .retain(|old| !matches!(old, MessageParameter::Paused(_)));
                self.request.parameters.push(p.clone());
            }
        }
    }

    fn stop_preparing(&mut self) {
        if let Some(task) = self.preparing.take() {
            task.abort();
        }
    }

    fn name(&self, kind: Kind) -> FullTrackName {
        FullTrackName::new(self.request.namespace_prefix.clone(), kind.track_name())
    }

    // Neither the parent's namespace grant nor a track's live grant implies
    // authorization for any historical selection.
    fn authorize(
        &self,
        auth: &AdmissionService,
        scope: &AuthorizedInterest,
        kind: Kind,
    ) -> Option<Grant> {
        let settings = SubscriptionSettings::from_parameters(&self.request.parameters);
        self.authorize_settings(auth, scope, kind, settings)
    }

    fn authorize_settings(
        &self,
        auth: &AdmissionService,
        scope: &AuthorizedInterest,
        kind: Kind,
        settings: SubscriptionSettings,
    ) -> Option<Grant> {
        let (_, operation, fill) =
            subscription_target(&self.name(kind), settings, self.request.fill_parameters()).ok()?;
        let mut grant = scope.grant.clone();
        let play = play_intent(scope.stream.clone());
        let mut meta = scope.meta.clone();
        for action in [Some(operation), fill].into_iter().flatten() {
            meta.moq.as_mut()?.operation = action;
            let fresh = auth.reauthorize_moq_play(&meta, &play, &grant).ok()?;
            if fresh.subject != grant.subject
                || fresh.attributes != grant.attributes
                || fresh.is_expired()
            {
                return None;
            }
            restrict_expiry(&mut grant, &fresh);
        }
        (!grant.is_expired()).then_some(grant)
    }

    fn mark(&mut self, kind: Kind) {
        let current = self.current.as_ref().expect("authorized publication");
        self.seen
            .entry(current.key.clone())
            .or_insert_with(|| (current.lifetime.clone(), HashSet::new()))
            .1
            .insert(kind);
    }

    fn issue(
        &self,
        moqt: &mut MoqtSessionEngine,
        kind: Kind,
        timeline: &Timeline,
    ) -> Option<TrackStart> {
        let snapshot = timeline.snapshot(kind, Selection::Status).ok()?;
        let name = self.name(kind);
        let mut parameters = self.request.parameters.clone();
        parameters.retain(|p| !matches!(p, MessageParameter::IncludeProperties(_)));
        parameters.push(MessageParameter::SubscribeTracksId(self.request.request_id));
        if let Some(largest) = snapshot.largest {
            parameters.push(MessageParameter::LargestObject(largest));
        }
        let settings = SubscriptionSettings::from_parameters(&parameters);
        let fill = settings.fill(self.request.fill_parameters());
        let properties = kind.track_properties(self.request.include_properties());
        let (id, alias) = moqt
            .send_publish(name.clone(), parameters, properties)
            .ok()?;
        Some(TrackStart {
            id,
            name,
            alias,
            kind,
            settings,
            fill,
            snapshot,
        })
    }
}

impl Drop for TrackInterest {
    fn drop(&mut self) {
        self.stop_preparing();
    }
}

fn available(codecs: PrimaryCodecs, kind: Kind) -> bool {
    let video = codecs.video.is_some();
    let audio = codecs.audio.is_some_and(supports_audio_codec);
    match kind {
        Kind::Catalog => video || audio,
        Kind::Video => video,
        Kind::Audio => audio,
    }
}

pub(in crate::session) struct PreparedOffers {
    parent: RequestId,
    publication: PublicationKey,
    children: Vec<(Kind, Grant)>,
    timeline: Option<Timeline>,
}

struct Offer {
    parent: RequestId,
    reader: Egress,
    start: TrackStart,
    deadline: Instant,
}

struct Active {
    id: RequestId,
    reader: Egress,
    wake: ReusableBoxFuture<'static, ()>,
}

impl Active {
    fn new(id: RequestId, reader: Egress) -> Self {
        let wake = ReusableBoxFuture::new(reader.timeline.notification());
        Self { id, reader, wake }
    }
}

#[derive(Default)]
pub(super) struct Offers {
    preparing: JoinSet<PreparedOffers>,
    pending: HashMap<RequestId, Offer>,
    // A ready reader moves to the back after one bounded delivery batch.
    active: VecDeque<Active>,
}

impl Offers {
    pub(super) fn is_empty(&self) -> bool {
        self.active.is_empty() && self.pending.is_empty()
    }

    fn full(&self) -> bool {
        self.active.len() + self.pending.len() >= MAX_DERIVED_SUBSCRIPTIONS
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .map(|o| o.deadline)
            .chain(self.active.iter().filter_map(|c| c.reader.grant.expires_at))
            .min()
    }

    pub(super) fn expire(&mut self, moqt: &mut MoqtSessionEngine) {
        let now = Instant::now();
        self.pending.retain(|id, offer| {
            if offer.deadline > now {
                return true;
            }
            moqt.cancel_request(*id);
            false
        });
        self.active.retain_mut(|c| {
            if !c.reader.grant.is_expired() {
                return true;
            }
            c.reader.finish(moqt, PublishDoneCode::ExpiredAuthToken);
            false
        });
    }

    pub(super) fn withdraw(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        parent: RequestId,
        keep: Option<&PublicationKey>,
    ) {
        self.pending.retain(|id, offer| {
            if offer.parent != parent || Some(offer.reader.timeline.publication()) == keep {
                return true;
            }
            moqt.cancel_request(*id);
            false
        });
    }

    pub(super) fn cancel(&mut self, id: RequestId) {
        self.pending.remove(&id);
        self.active.retain(|c| c.id != id);
    }

    pub(super) async fn shutdown(&mut self, session: &str) {
        self.preparing.abort_all();
        while let Some(result) = self.preparing.join_next().await {
            if let Err(error) = result
                && !error.is_cancelled()
            {
                log_task_exit!("moq.offer", &error);
            }
        }
        for (_, offer) in self.pending.drain() {
            close_reader(offer.reader, session).await;
        }
        for active in self.active.drain(..) {
            close_reader(active.reader, session).await;
        }
    }
}

pub(in crate::session) enum Progress {
    Prepared(Result<(Id, PreparedOffers), JoinError>),
    Deliver(RequestId),
}

impl Offers {
    pub(super) async fn next(&mut self) -> Progress {
        let active = &mut self.active;
        let ready = poll_fn(|cx| {
            for c in active.iter_mut() {
                if !c.reader.is_ended() && c.wake.poll(cx).is_ready() {
                    return Poll::Ready(c.id);
                }
            }
            Poll::Pending
        });
        tokio::select! {
            id = ready => Progress::Deliver(id),
            Some(result) = self.preparing.join_next_with_id(), if !self.preparing.is_empty() => Progress::Prepared(result),
        }
    }
}

impl Discovery {
    pub(in crate::session::binding) fn child(&self, id: RequestId) -> Option<&Egress> {
        self.offers
            .active
            .iter()
            .find(|c| c.id == id)
            .map(|c| &c.reader)
    }

    pub(in crate::session::binding) fn readers(&self) -> impl Iterator<Item = &Egress> {
        self.offers.active.iter().map(|c| &c.reader)
    }

    pub(in crate::session::binding) fn rejected(&mut self, id: RequestId) -> bool {
        self.offers.pending.remove(&id).is_some()
    }

    // A REQUEST_UPDATE or a delivery wake advances the same reader, including
    // the end-of-source case in which an already received update must finish.
    pub(in crate::session::binding) fn with_child<T>(
        &mut self,
        id: RequestId,
        run: impl FnOnce(&mut Egress) -> T,
    ) -> Option<T> {
        let index = self.offers.active.iter().position(|c| c.id == id)?;
        let mut child = self.offers.active.remove(index)?;
        let value = run(&mut child.reader);
        if child.reader.is_subscribed(id) {
            if !child.reader.is_ended() {
                child.wake.set(child.reader.timeline.notification());
            }
            self.offers.active.push_back(child);
        }
        Some(value)
    }
}

impl SessionBindings {
    // Re-check the exact publication before registration and again at commit.
    // No source acquisition is allowed. A missing publication stays passive.
    pub(super) fn watch_tracks(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        scope: &AuthorizedInterest,
        tracks: &mut TrackInterest,
        current: Observation,
    ) -> bool {
        let parent = tracks.request.request_id;
        tracks.stop_preparing();
        tracks.seen.retain(|_, (lifetime, _)| lifetime.is_active());
        tracks.current =
            current.filter(|p| p.lifetime.is_active() && !p.is_published_by(&self.session_id));
        self.discovery
            .offers
            .withdraw(moqt, parent, tracks.current.as_ref().map(|s| &s.key));
        let Some(source) = &tracks.current else {
            return true;
        };
        let Some(state) = source.tracks.current() else {
            return true;
        };
        let previous = tracks.seen.get(&source.key);
        if previous.is_none() && tracks.seen.len() >= MAX_NAMESPACE_REQUESTS {
            return false; // Never forget a still-live generation and re-offer it.
        }
        let children: Vec<_> = [Kind::Catalog, Kind::Video, Kind::Audio]
            .into_iter()
            .filter(|kind| {
                available(state.codecs, *kind)
                    && previous.is_none_or(|(_, seen)| !seen.contains(kind))
            })
            .filter_map(|kind| Some((kind, tracks.authorize(&self.auth, scope, kind)?)))
            .collect();
        if children.is_empty() {
            return true;
        }
        let offers = &mut self.discovery.offers;
        if offers.full() || offers.preparing.len() >= MAX_DERIVED_SUBSCRIPTIONS {
            for (kind, _) in children {
                if !moqt.send_publish_skipped(parent, &tracks.name(kind)) {
                    return false;
                }
                tracks.mark(kind);
            }
            return true;
        }

        let publication = source.key.clone();
        let namespace = scope.namespace.clone();
        let mut request = SubscribeRequest::same_publication(
            PlayProtocol::MoQ,
            publication.clone(),
            play_intent(scope.stream.clone()).options,
        );
        request.endpoint = EndpointInfo::new(scope.meta.session_id.clone(), scope.meta.peer_addr);
        request.attributes = scope.grant.attributes.clone();
        let center = self.center.clone();
        let playback = self.playback.clone();
        let timelines = self.timelines.clone();
        let deadline = children
            .iter()
            .filter_map(|(_, g)| g.expires_at)
            .fold(Instant::now() + OFFER_TIMEOUT, Instant::min);
        tracks.preparing = Some(offers.preparing.spawn(async move {
            let timeline = tokio::time::timeout_at(
                deadline,
                register_reader(&playback, &center, request, &timelines, &namespace),
            )
            .await
            .ok()
            .and_then(Result::ok);
            PreparedOffers {
                parent,
                publication,
                children,
                timeline,
            }
        }));
        true
    }

    pub(super) fn on_progress(&mut self, moqt: &mut MoqtSessionEngine, progress: Progress) {
        let (task, prepared) = match progress {
            Progress::Deliver(id) => {
                self.discovery.with_child(id, |reader| {
                    reader.dispatch_pending(moqt, self.obs.as_ref())
                });
                return;
            }
            Progress::Prepared(Err(error)) => {
                if !error.is_cancelled() {
                    log_task_exit!("moq.offer", &error);
                    moqt.close_session("publication preparation failed");
                }
                return;
            }
            Progress::Prepared(Ok(item)) => item,
        };
        let PreparedOffers {
            parent,
            publication,
            children,
            timeline,
        } = prepared;
        let Some(interest) = self.discovery.interests.get_mut(&parent) else {
            return;
        };
        let InterestKind::Tracks(tracks) = &mut interest.kind else {
            return;
        };
        if !tracks.preparing.as_ref().is_some_and(|p| p.id() == task) {
            return; // The active prefix, policy or generation has changed.
        }
        tracks.preparing = None;
        let scope = &mut interest.scope;
        if !moqt.peer_request_active(parent) || !scope.renew(&self.auth) {
            self.discovery.finish(moqt, parent);
            return;
        }
        let Some(source) = tracks.current.as_ref().filter(|p| {
            p.key == publication && p.lifetime.is_active() && !p.is_published_by(&self.session_id)
        }) else {
            return;
        };
        let Some(state) = source.tracks.current() else {
            return;
        };
        let offers = &mut self.discovery.offers;
        for (kind, mut grant) in children {
            if !available(state.codecs, kind) || grant.is_expired() {
                continue;
            }
            let Some(fresh) = tracks.authorize(&self.auth, scope, kind) else {
                continue;
            };
            restrict_expiry(&mut grant, &fresh);
            tracks.mark(kind);
            let published = timeline
                .as_ref()
                .filter(|t| t.publication() == &publication && !offers.full())
                .and_then(|timeline| {
                    tracks
                        .issue(moqt, kind, timeline)
                        .map(|start| (timeline, start))
                });
            let Some((timeline, start)) = published else {
                if !moqt.send_publish_skipped(parent, &tracks.name(kind)) {
                    self.discovery.finish(moqt, parent);
                    return;
                }
                continue;
            };
            timeline.claim();
            let reader = Egress::new(timeline.reader_at(&start.snapshot), grant);
            let timeout = Instant::now() + OFFER_TIMEOUT;
            let deadline = reader
                .grant
                .expires_at
                .map_or(timeout, |until| timeout.min(until));
            offers.pending.insert(
                start.id,
                Offer {
                    parent,
                    reader,
                    start,
                    deadline,
                },
            );
        }
    }

    pub(in crate::session::binding) fn accept_offer(
        &mut self,
        moqt: &mut MoqtSessionEngine,
        id: RequestId,
        track: FullTrackName,
        alias: TrackAlias,
    ) {
        let Some(Offer {
            parent,
            mut reader,
            mut start,
            deadline,
        }) = self.discovery.offers.pending.remove(&id)
        else {
            return; // A cancelled offer cannot be resurrected by a delayed OK.
        };
        let finish = |moqt: &mut MoqtSessionEngine, code| {
            moqt.abort_fill(id);
            moqt.finish_subscription(id, code);
        };
        if track != start.name || alias != start.alias || deadline <= Instant::now() {
            finish(moqt, PublishDoneCode::Expired);
            return;
        }
        let Some(interest) = self.discovery.interests.get_mut(&parent) else {
            finish(moqt, PublishDoneCode::GoingAway);
            return;
        };
        let InterestKind::Tracks(tracks) = &interest.kind else {
            unreachable!()
        };
        if !tracks.current.as_ref().is_some_and(|s| {
            s.key == *reader.timeline.publication()
                && s.lifetime.is_active()
                && s.tracks
                    .current()
                    .is_some_and(|state| available(state.codecs, start.kind))
        }) {
            finish(moqt, PublishDoneCode::TrackEnded);
            return;
        }
        if !interest.scope.renew(&self.auth) {
            finish(moqt, PublishDoneCode::Unauthorized);
            self.discovery.finish(moqt, parent);
            return;
        }
        // A parent PAUSED update affects only future PUBLISHes. The
        // acknowledgment still commits the original live and Fill selections.
        let Some(grant) =
            tracks.authorize_settings(&self.auth, &interest.scope, start.kind, start.settings)
        else {
            finish(moqt, PublishDoneCode::Unauthorized);
            return;
        };
        restrict_expiry(&mut reader.grant, &grant);
        let source = if !needs_source(start.settings.filter) {
            None
        } else if let Some(held) = self.retained_source(reader.timeline.publication()) {
            Some(held)
        } else if let Ok(source) = reader.live_source(&self.playback) {
            source
        } else {
            finish(moqt, PublishDoneCode::GoingAway);
            return;
        };
        if let Some(fill) = start.fill {
            reader
                .timeline
                .resume_fill(start.kind, fill.filter, &mut start.snapshot);
        }
        reader.start(moqt, start);
        reader.attach_source(source);
        self.discovery
            .offers
            .active
            .push_back(Active::new(id, reader));
    }
}
